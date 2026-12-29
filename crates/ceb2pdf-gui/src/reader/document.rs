//! In-memory CEB / CEBX document loader and CPU page rasterizer using `hayro`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use ceb2pdf_core::layout::extract_page_plain_text;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::{CebInfo, PasswordError, inspect_and_convert_to_pdf_bytes};
use hayro::hayro_interpret::TransformExt;
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::{AlphaColor, Srgb};
use hayro::vello_cpu::{PixmapMut, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};
use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::font_resolver::shared_interpreter_settings;

/// Worker-local reusable rendering buffers (`vello_cpu::Resources`).
/// (`hayro::RenderCache<'a>` borrows `&'a Pdf`, so it stays scoped to each render call.)
#[derive(Default)]
pub struct RenderScratch {
    resources: Resources,
}

/// Maximum pixel dimension along either axis for full-page rendering so
/// Slint's CPU software renderer stays responsive and avoids OOM on tall/narrow pages.
pub const MAX_PAGE_RENDER_DIM_PX: f32 = 2400.0;
/// Maximum total pixel budget per rendered page (~28 MiB RGBA8).
pub const MAX_PAGE_RENDER_PIXELS: f32 = 2200.0 * 3200.0;

/// Sanitize PDF `/MediaBox` / `render_dimensions()` outputs against NaN, Infinity, or <= 0.
pub fn sanitize_page_size_pt(w: f32, h: f32) -> (f32, f32) {
    let sw = if w.is_finite() && w > 0.0 {
        w.clamp(1.0, 20_000.0)
    } else {
        595.0
    };
    let sh = if h.is_finite() && h > 0.0 {
        h.clamp(1.0, 20_000.0)
    } else {
        842.0
    };
    (sw, sh)
}

/// Compute a safe render scale capped by both axes and total pixel budget.
pub fn clamped_render_scale(rot_w: f32, rot_h: f32, requested_scale: f32) -> f32 {
    let (rw, rh) = sanitize_page_size_pt(rot_w, rot_h);
    let req = if requested_scale.is_finite() {
        requested_scale.clamp(0.08, 6.0)
    } else {
        1.0
    };
    let dim_cap = MAX_PAGE_RENDER_DIM_PX / rw.max(rh);
    let area_cap = (MAX_PAGE_RENDER_PIXELS / (rw * rh)).sqrt();
    req.min(dim_cap).min(area_cap).max(0.001)
}

/// Premultiplied RGBA8 shared by the renderer, cache and Slint image model.
pub type RenderedPixmap = SharedPixelBuffer<Rgba8Pixel>;

pub enum OpenOutcome {
    Loaded(Arc<LoadedDocument>),
    PasswordRequired { error_hint: Option<String> },
    UnsupportedDrm,
}

pub struct LoadedDocument {
    pub source_path: PathBuf,
    pub info: CebInfo,
    pub pdf_bytes: Arc<Vec<u8>>,
    pub pdf: Pdf,
    /// Base display size `(width_pt, height_pt)` of each page (respecting PDF `/Rotate`).
    pub page_sizes_pt: Vec<(f32, f32)>,
    pub was_password_protected: bool,
}

impl std::fmt::Debug for LoadedDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedDocument")
            .field("source_path", &self.source_path)
            .field("pages", &self.page_sizes_pt.len())
            .field("stamps", &self.info.stamps.len())
            .finish()
    }
}

impl LoadedDocument {
    pub fn page_count(&self) -> usize {
        self.page_sizes_pt.len()
    }

    /// Return the page display dimensions `(width_pt, height_pt)` after applying extra CW rotation.
    pub fn page_size_rotated(&self, page_idx: usize, extra_rotation_deg: u16) -> (f32, f32) {
        let (w, h) = self
            .page_sizes_pt
            .get(page_idx)
            .copied()
            .unwrap_or((595.0, 842.0));
        if (extra_rotation_deg % 180) == 90 {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// Use the same rounded pixel dimensions for prefetch budgeting and rasterization.
    pub fn render_size(
        &self,
        page_idx: usize,
        rotation: u16,
        requested_scale: f32,
    ) -> (u16, u16, f32) {
        let (w, h) = self.page_size_rotated(page_idx, rotation);
        let scale = clamped_render_scale(w, h, requested_scale);
        let pixels = |pt: f32| (pt * scale).round().max(1.0) as u16;
        (pixels(w), pixels(h), scale)
    }

    /// Extract plain text from a single page without cross-page paragraph merging.
    /// Keep PDF object indexing and single-page layout on a background thread.
    pub fn page_plain_text(&self, page_idx: usize) -> String {
        extract_page_plain_text(&self.pdf_bytes, page_idx).unwrap_or_default()
    }

    /// Render a single page into a premultiplied RGBA8 bitmap with optional extra CW rotation.
    #[cfg(test)]
    pub fn render_page(
        &self,
        page_idx: usize,
        requested_scale: f32,
        extra_rotation_deg: u16,
        bg_rgba: [u8; 4],
    ) -> Result<RenderedPixmap> {
        let mut scratch = RenderScratch::default();
        self.render_page_with_scratch(
            0,
            page_idx,
            requested_scale,
            extra_rotation_deg,
            bg_rgba,
            &mut scratch,
        )
    }

    /// Render a single page reusing worker-local `Resources`, `RenderCache`, and global `InterpreterSettings`.
    pub fn render_page_with_scratch(
        &self,
        _doc_id: i32,
        page_idx: usize,
        requested_scale: f32,
        extra_rotation_deg: u16,
        bg_rgba: [u8; 4],
        scratch: &mut RenderScratch,
    ) -> Result<RenderedPixmap> {
        let pages = self.pdf.pages();
        let page = pages.get(page_idx).with_context(|| {
            format!(
                "Page index {} out of bounds (total {})",
                page_idx,
                pages.len()
            )
        })?;

        let rot = extra_rotation_deg % 360;
        let (out_w, out_h, clamped_scale) = self.render_size(page_idx, rot, requested_scale);

        // Extra clockwise screen-space rotation around the output viewport.
        let extra_rot_affine = match rot {
            90 => Affine::new([0.0, 1.0, -1.0, 0.0, out_w as f64, 0.0]),
            180 => Affine::new([-1.0, 0.0, 0.0, -1.0, out_w as f64, out_h as f64]),
            270 => Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, out_h as f64]),
            _ => Affine::IDENTITY,
        };

        let transform = extra_rot_affine
            * Affine::scale_non_uniform(clamped_scale as f64, clamped_scale as f64)
            * page.initial_transform(true).to_kurbo();

        let cache = RenderCache::new();
        let interpreter_settings = shared_interpreter_settings();
        let render_settings = RenderSettings::default();
        let mut ctx = RenderContext::new(out_w, out_h);

        render_into(
            page,
            &cache,
            interpreter_settings,
            &render_settings,
            &mut ctx,
            transform,
        );
        ctx.flush();

        let mut pixels = RenderedPixmap::new(out_w.into(), out_h.into());
        let target = PixmapMut::new(out_w, out_h, pixels.make_mut_bytes())
            .context("Unexpected RGBA buffer size")?;
        let bg_color =
            AlphaColor::<Srgb>::from_rgba8(bg_rgba[0], bg_rgba[1], bg_rgba[2], bg_rgba[3]);
        ctx.render_with(
            target,
            &mut scratch.resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(bg_color),
                ..Default::default()
            },
        );

        Ok(pixels)
    }
}

/// Inspect and transcode a `.ceb` / `.cebx` file in a single parse pass in memory.
pub fn open_document(path: &Path, pdf_opts: &PdfOptions) -> Result<OpenOutcome> {
    let raw = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let (info, converted) = match inspect_and_convert_to_pdf_bytes(&raw, pdf_opts) {
        Ok(res) => res,
        Err(err) => {
            if let Some(pwd_err) = err.downcast_ref::<PasswordError>() {
                let hint = match pwd_err {
                    PasswordError::Required(_) => None,
                    PasswordError::Incorrect(msg) => Some(msg.clone()),
                };
                return Ok(OpenOutcome::PasswordRequired { error_hint: hint });
            }
            return Err(err);
        }
    };

    if info.is_drm {
        return Ok(OpenOutcome::UnsupportedDrm);
    }

    let (pdf_vec, _) = converted.context("Failed to produce PDF bytes for preview")?;
    let was_password_protected = info.is_password_protected();

    let pdf_bytes = Arc::new(pdf_vec);
    let pdf = Pdf::new(Arc::clone(&pdf_bytes))
        .map_err(|e| anyhow::anyhow!("hayro failed to parse transcoded PDF: {:?}", e))?;

    let page_sizes_pt: Vec<(f32, f32)> = pdf
        .pages()
        .iter()
        .map(|p| {
            let (w, h) = p.render_dimensions();
            sanitize_page_size_pt(w, h)
        })
        .collect();

    if page_sizes_pt.is_empty() {
        bail!("文档不包含可预览页面");
    }

    Ok(OpenOutcome::Loaded(Arc::new(LoadedDocument {
        source_path: path.to_path_buf(),
        info,
        pdf_bytes,
        pdf,
        page_sizes_pt,
        was_password_protected,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ceb2pdf_core::stamp::encode_rgba_png;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn build_stored_zip_cebx(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let name_b = name.trim_start_matches('/').as_bytes();
            let crc = crc32(data);
            let len = data.len() as u32;
            let offset = out.len() as u32;
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = store
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);
            // Central directory header
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes()); // ver made
            cd.extend_from_slice(&20u16.to_le_bytes()); // ver needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&0u16.to_le_bytes()); // method
            cd.extend_from_slice(&0u16.to_le_bytes()); // time
            cd.extend_from_slice(&0u16.to_le_bytes()); // date
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
            cd.extend_from_slice(&0u32.to_le_bytes()); // ext attr
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_b);
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn poc_out_dir() -> PathBuf {
        let dir = std::env::temp_dir().join("ceb2pdf_poc_render");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn count_non_white(pm: &RenderedPixmap) -> usize {
        pm.as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] < 245 || px[1] < 245 || px[2] < 245)
            .count()
    }

    fn count_red_pixels(pm: &RenderedPixmap, rect_norm: (f32, f32, f32, f32)) -> usize {
        let (x0, y0, x1, y1) = rect_norm;
        let sx = (x0 * pm.width() as f32).floor() as u32;
        let sy = (y0 * pm.height() as f32).floor() as u32;
        let ex = (x1 * pm.width() as f32).ceil().min(pm.width() as f32) as u32;
        let ey = (y1 * pm.height() as f32).ceil().min(pm.height() as f32) as u32;
        let mut count = 0usize;
        for y in sy..ey {
            for x in sx..ex {
                let idx = ((y * pm.width() + x) * 4) as usize;
                let r = pm.as_bytes()[idx];
                let g = pm.as_bytes()[idx + 1];
                let b = pm.as_bytes()[idx + 2];
                if r > 150 && g < 110 && b < 110 {
                    count += 1;
                }
            }
        }
        count
    }

    fn save_poc_png(name: &str, pm: &RenderedPixmap) {
        let png = encode_rgba_png(pm.width(), pm.height(), pm.as_bytes()).unwrap();
        let path = poc_out_dir().join(name);
        fs::write(&path, png).unwrap();
        println!("saved {} ({}x{})", path.display(), pm.width(), pm.height());
    }

    #[test]
    fn sanitize_page_size_and_scale_cap_tall_and_invalid_boxes() {
        assert_eq!(
            sanitize_page_size_pt(f32::NAN, f32::INFINITY),
            (595.0, 842.0)
        );
        assert_eq!(sanitize_page_size_pt(-10.0, 0.0), (595.0, 842.0));
        assert_eq!(sanitize_page_size_pt(50000.0, 400.0), (20_000.0, 400.0));

        // Tall narrow page must not produce 65535px height.
        let s = clamped_render_scale(100.0, 30_000.0, 6.0);
        let out_h = (20_000.0 * s).round();
        assert!(out_h <= MAX_PAGE_RENDER_DIM_PX + 1.0, "out_h={out_h}");
        assert!(clamped_render_scale(f32::INFINITY, 100.0, f32::NAN).is_finite());
    }

    #[test]
    fn poc_render_real_ceb_and_synthetic_cebx() {
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = CleanupDir(poc_out_dir());

        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data");

        let public_samples = [
            ("01_tax_dutyfree.ceb", 0, None),
            ("03_edu_canteen.ceb", 1, Some((0.0, 0.0, 1.0, 1.0))),
            ("04_health_county.ceb", 0, None),
            ("05_env_livestock.ceb", 0, None),
            ("06_stat_forms.ceb", 0, None),
            (
                "苏州市人民政府令137号（苏州市生活垃圾分类促进办法）.ceb",
                0,
                Some((0.45, 0.50, 0.90, 0.85)),
            ),
        ];

        for (file, page_idx, seal_check) in public_samples {
            let path = data_dir.join(file);
            if !path.exists() {
                continue;
            }
            let outcome = open_document(&path, &PdfOptions::default()).unwrap();
            let doc = match outcome {
                OpenOutcome::Loaded(d) => d,
                _ => panic!("expected {file} to load without password"),
            };
            let pm = doc
                .render_page(page_idx, 1.5, 0, [255, 255, 255, 255])
                .unwrap();
            let ink = count_non_white(&pm);
            assert!(
                ink > 1000,
                "{file} p.{} rendered nearly blank (ink={ink})",
                page_idx + 1
            );
            if let Some(rect) = seal_check {
                let reds = count_red_pixels(&pm, rect);
                println!("{file} p.{} ink={ink} red_seal_pixels={reds}", page_idx + 1);
                assert!(
                    reds > 200,
                    "{file} p.{} missing expected red seal pixels (got {reds})",
                    page_idx + 1
                );
            } else {
                println!("{file} p.{} ink={ink}", page_idx + 1);
            }
            let out_name = format!(
                "{}_p{}.png",
                file.trim_end_matches(".ceb")
                    .replace('（', "_")
                    .replace('）', ""),
                page_idx + 1
            );
            save_poc_png(&out_name, &pm);
        }

        // Password-protected samples
        let pwd_samples = [
            "pwd_security_ceb_123456.ceb",
            "pwd_standard_aes_128_123456.ceb",
            "pwd_standard_aes_256_123456.ceb",
            "pwd_standard_rc4_128_123456.ceb",
        ];
        for file in pwd_samples {
            let path = data_dir.join(file);
            if !path.exists() {
                continue;
            }
            let no_pw = open_document(&path, &PdfOptions::default()).unwrap();
            assert!(
                matches!(no_pw, OpenOutcome::PasswordRequired { .. }),
                "{file} should require password"
            );
            let opts = PdfOptions {
                password: Some("123456".to_string()),
                ..PdfOptions::default()
            };
            let loaded = match open_document(&path, &opts).unwrap() {
                OpenOutcome::Loaded(d) => d,
                _ => panic!("{file} should unlock with 123456"),
            };
            let pm = loaded.render_page(0, 1.5, 0, [255, 255, 255, 255]).unwrap();
            let ink = count_non_white(&pm);
            assert!(ink > 500, "{file} unlocked page rendered blank (ink={ink})");
            println!("{file} unlocked ink={ink}");
            save_poc_png(&format!("{}.png", file.trim_end_matches(".ceb")), &pm);
        }

        // Synthetic CEBX sample
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<__main Version="1.1" PhysicalModel="XDA" SubsetType="CEBX_Full">
  <DocBody><DocInfo><Title>测试 CEBX</Title></DocInfo><DocRoot>Doc_1/Document.xml</DocRoot></DocBody>
</__main>"#;
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Document>
  <CommonData><PageArea><PhysicalBox>0 0 2100 2970</PhysicalBox></PageArea><PublicRes>PublicRes.xml</PublicRes></CommonData>
  <Pages><PageSet Count="1"><Page ID="1" BaseLoc="Page_1/Content.xml"/></PageSet></Pages>
</Document>"#;
        let pub_res = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res BaseLoc="Res"><Fonts><Font ID="1" FontName="宋体"/></Fonts></Res>"#;
        let page1_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page><PageRes>PageRes_1.xml</PageRes><Content><Layer><PageBlock ID="10">
  <PageObject ID="11" BaseRef="20" DrawParam="30"/>
</PageBlock></Layer></Content></Page>"#;
        let page1_res = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res BaseLoc="Res">
  <DrawParams><DrawParam ID="30"><FillColor Value="[R #0 #0 #0]"/></DrawParam></DrawParams>
  <Texts><Text ID="20" Font="1" Size="24"><TextCode x="300" y="500">中文 CEBX 预览测试</TextCode></Text></Texts>
</Res>"#;
        let cebx_bytes = build_stored_zip_cebx(&[
            ("/__main.xml", main_xml.as_bytes()),
            ("/Doc_1/Document.xml", doc_xml.as_bytes()),
            ("/Doc_1/PublicRes.xml", pub_res.as_bytes()),
            ("/Doc_1/Page_1/Content.xml", page1_xml.as_bytes()),
            ("/Doc_1/Page_1/PageRes_1.xml", page1_res.as_bytes()),
        ]);
        let cebx_path = poc_out_dir().join("synthetic_test.cebx");
        fs::write(&cebx_path, cebx_bytes).unwrap();
        let cebx_doc = match open_document(&cebx_path, &PdfOptions::default()).unwrap() {
            OpenOutcome::Loaded(d) => d,
            _ => panic!("synthetic cebx should load"),
        };
        let cebx_pm = cebx_doc
            .render_page(0, 1.5, 0, [255, 255, 255, 255])
            .unwrap();
        let ink = count_non_white(&cebx_pm);
        assert!(ink > 500, "synthetic cebx rendered blank (ink={ink})");
        save_poc_png("synthetic_cebx_p1.png", &cebx_pm);
    }
}
