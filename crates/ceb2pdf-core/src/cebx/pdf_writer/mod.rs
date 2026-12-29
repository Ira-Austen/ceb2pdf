mod emit;
mod geometry;
mod resources;

pub(crate) use emit::build_pdf_from_cebx;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as FmtWrite;

use super::clusters::{DecodedImage, EfcFont, IfcImage, decode_ifc_pixels, parse_efc, parse_ifc};
use super::parse_box;
use super::xda::{CebxArchive, resolve_cebx_path};
use super::xml::XmlNode;
#[cfg(test)]
use geometry::parse_cebx_color;
use geometry::{
    ColorWithAlpha, Matrix, PdfColor, emit_color_op, emit_path_geometry, is_false_str, is_true,
};
use resources::{
    ResolvedDrawParam, ResourceScope, decode_standalone_image, normalize_cebx_font_name,
    parse_ttf_cmap,
};

pub(super) struct RegisteredFont {
    pub(super) pdf_name: String,
    pub(super) base_font: String,
    pub(super) is_bold: bool,
    pub(super) is_italic: bool,
    pub(super) embedded: Option<EmbeddedFontState>,
    pub(super) used_chars: BTreeSet<char>,
}

pub(super) struct EmbeddedFontState {
    pub(super) ttf_data: Vec<u8>,
    pub(super) unicode_to_gid: HashMap<u32, u16>,
    pub(super) used_gids: BTreeMap<u16, char>,
}

pub(super) struct RegisteredImage {
    pub(super) pdf_name: String,
    pub(super) decoded: DecodedImage,
}

pub(super) struct PdfBuilder<'a> {
    pub(super) archive: &'a CebxArchive,
    pub(super) unit_scale: f64,
    pub(super) normalize_fonts: bool,
    pub(super) fonts: Vec<RegisteredFont>,
    pub(super) font_key_to_idx: HashMap<String, usize>,
    pub(super) images: Vec<RegisteredImage>,
    pub(super) image_key_to_idx: HashMap<String, usize>,
    pub(super) ext_gstates: Vec<(Option<u8>, Option<u8>)>, // (fill_alpha_255, stroke_alpha_255)
    pub(super) gs_map: HashMap<(Option<u8>, Option<u8>), String>,
    pub(super) ifc_cache: HashMap<String, HashMap<u32, IfcImage>>,
    pub(super) efc_cache: HashMap<String, HashMap<u32, EfcFont>>,
}

struct PageEmitBuf<'b> {
    page_h_pt: f64,
    out: &'b mut String,
    used_fonts: &'b mut BTreeSet<usize>,
    used_images: &'b mut BTreeSet<usize>,
    used_gs: &'b mut BTreeSet<String>,
}

impl<'a> PdfBuilder<'a> {
    pub(super) fn new(archive: &'a CebxArchive, unit_scale: f64, normalize_fonts: bool) -> Self {
        Self {
            archive,
            unit_scale,
            normalize_fonts,
            fonts: Vec::new(),
            font_key_to_idx: HashMap::new(),
            images: Vec::new(),
            image_key_to_idx: HashMap::new(),
            ext_gstates: Vec::new(),
            gs_map: HashMap::new(),
            ifc_cache: HashMap::new(),
            efc_cache: HashMap::new(),
        }
    }

    pub(super) fn get_or_register_gs(
        &mut self,
        fill_a: Option<f64>,
        stroke_a: Option<f64>,
    ) -> Option<String> {
        let fq = fill_a
            .filter(|&a| a < 0.996)
            .map(|a| (a.clamp(0.0, 1.0) * 255.0).round() as u8);
        let sq = stroke_a
            .filter(|&a| a < 0.996)
            .map(|a| (a.clamp(0.0, 1.0) * 255.0).round() as u8);
        if fq.is_none() && sq.is_none() {
            return None;
        }
        let key = (fq, sq);
        if let Some(name) = self.gs_map.get(&key) {
            return Some(name.clone());
        }
        let idx = self.ext_gstates.len() + 1;
        let name = format!("GS{}", idx);
        self.ext_gstates.push(key);
        self.gs_map.insert(key, name.clone());
        Some(name)
    }

    pub(super) fn load_efc_cluster(&mut self, path: &str) -> Option<&HashMap<u32, EfcFont>> {
        if !self.efc_cache.contains_key(path) {
            let bytes = self.archive.get(path)?;
            let parsed = parse_efc(bytes).ok()?;
            self.efc_cache.insert(path.to_string(), parsed);
        }
        self.efc_cache.get(path)
    }

    pub(super) fn load_ifc_cluster(&mut self, path: &str) -> Option<&HashMap<u32, IfcImage>> {
        if !self.ifc_cache.contains_key(path) {
            let bytes = self.archive.get(path)?;
            let parsed = parse_ifc(bytes).ok()?;
            self.ifc_cache.insert(path.to_string(), parsed);
        }
        self.ifc_cache.get(path)
    }

    fn ensure_font(&mut self, font_id: &str, scope: &ResourceScope<'_>) -> usize {
        let Some(entry) = scope.get_font(font_id) else {
            return self.ensure_fallback_font();
        };
        let key = format!("{}:{}", entry.res_file, font_id);
        if let Some(&idx) = self.font_key_to_idx.get(&key) {
            return idx;
        }

        let node = entry.node;
        let raw_name = node.attr("FontName").unwrap_or("SimSun");
        let weight = node
            .attr("Weight")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(400);
        let italic = node
            .attr("Italic")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0)
            != 0;
        let is_bold = weight >= 600
            || raw_name.to_ascii_lowercase().contains("bold")
            || raw_name.contains('粗');
        let is_italic = italic || raw_name.to_ascii_lowercase().contains("italic");

        let embedded = if let Some(emb) = node.child("EmbeddedFont") {
            if let Some(ffe) = emb.child("FontFileEx") {
                let cluster_id = ffe.attr("BaseRef").unwrap_or("");
                let idx_1based = ffe
                    .attr("Index")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                if let Some(cpath) = scope.get_font_cluster(cluster_id) {
                    let cpath_owned = cpath.to_string();
                    self.load_efc_cluster(&cpath_owned)
                        .and_then(|m| m.get(&idx_1based))
                        .map(|ef| EmbeddedFontState {
                            ttf_data: ef.ttf_data.clone(),
                            unicode_to_gid: ef.unicode_to_gid.clone(),
                            used_gids: BTreeMap::new(),
                        })
                } else {
                    None
                }
            } else if let Some(ff) = emb.child("FontFile") {
                let fpath =
                    resolve_cebx_path(&format!("{}/_x", entry.res_base_dir), ff.text.trim());
                self.archive.get(&fpath).and_then(|b| {
                    let cmap = parse_ttf_cmap(b)?;
                    Some(EmbeddedFontState {
                        ttf_data: b.to_vec(),
                        unicode_to_gid: cmap,
                        used_gids: BTreeMap::new(),
                    })
                })
            } else {
                None
            }
        } else {
            None
        };

        let base_font =
            normalize_cebx_font_name(raw_name, is_bold, is_italic, self.normalize_fonts);
        let idx = self.fonts.len();
        let pdf_name = format!("F{}", idx + 1);
        self.fonts.push(RegisteredFont {
            pdf_name,
            base_font,
            is_bold,
            is_italic,
            embedded,
            used_chars: BTreeSet::new(),
        });
        self.font_key_to_idx.insert(key, idx);
        idx
    }

    pub(super) fn ensure_fallback_font(&mut self) -> usize {
        if let Some(&idx) = self.font_key_to_idx.get("__fallback__") {
            return idx;
        }
        let idx = self.fonts.len();
        self.fonts.push(RegisteredFont {
            pdf_name: format!("F{}", idx + 1),
            base_font: "SimSun".to_string(),
            is_bold: false,
            is_italic: false,
            embedded: None,
            used_chars: BTreeSet::new(),
        });
        self.font_key_to_idx.insert("__fallback__".to_string(), idx);
        idx
    }

    fn ensure_image(
        &mut self,
        img_id: &str,
        scope: &ResourceScope<'_>,
    ) -> Option<(usize, u32, u32)> {
        let entry = scope.get_image(img_id)?;
        let key = format!("{}:{}", entry.res_file, img_id);
        if let Some(&idx) = self.image_key_to_idx.get(&key) {
            let im = &self.images[idx].decoded;
            return Some((idx, im.width(), im.height()));
        }

        let data_node = entry.node.child("Data")?;
        let decoded = if let Some(img_file) = data_node.child("ImageFile") {
            let rel = img_file.text.trim();
            let path = if rel.starts_with('/') {
                resolve_cebx_path("/", rel)
            } else {
                resolve_cebx_path(&format!("{}/_x", entry.res_base_dir), rel)
            };
            let raw = self.archive.get(&path)?;
            decode_standalone_image(raw, &path).ok()?
        } else {
            let ife = data_node.child("ImageFileEx")?;
            let cluster_id = ife.attr("BaseRef")?;
            let index = ife.attr("Index")?.parse::<u32>().ok()?;
            let (cs_type, bpc) = ife
                .attr("ColorSpace")
                .and_then(|id| scope.get_cs(id))
                .cloned()
                .unwrap_or_else(|| ("RGB".to_string(), 8));
            let cpath = scope.get_image_cluster(cluster_id)?.to_string();
            let cluster = self.load_ifc_cluster(&cpath)?;
            let ifc_img = cluster.get(&index)?;
            decode_ifc_pixels(ifc_img, &cs_type, bpc).ok()?
        };

        let w = decoded.width();
        let h = decoded.height();
        let idx = self.images.len();
        let pdf_name = format!("Im{}", idx + 1);
        self.images.push(RegisteredImage { pdf_name, decoded });
        self.image_key_to_idx.insert(key, idx);
        Some((idx, w, h))
    }

    fn render_content_node(
        &mut self,
        content_node: &XmlNode,
        scope: &ResourceScope<'_>,
        parent_ctm: &Matrix,
        buf: &mut PageEmitBuf<'_>,
        depth: usize,
    ) {
        if depth > 12 {
            return;
        }
        for ch in &content_node.children {
            match ch.name.as_str() {
                "Layer" => {
                    let layer_dp = ch.attr("DrawParam");
                    for lch in &ch.children {
                        self.render_content_child(lch, scope, parent_ctm, layer_dp, buf, depth + 1);
                    }
                }
                _ => {
                    self.render_content_child(ch, scope, parent_ctm, None, buf, depth + 1);
                }
            }
        }
    }

    fn render_content_child(
        &mut self,
        node: &XmlNode,
        scope: &ResourceScope<'_>,
        parent_ctm: &Matrix,
        inherited_dp: Option<&str>,
        buf: &mut PageEmitBuf<'_>,
        depth: usize,
    ) {
        match node.name.as_str() {
            "PageBlock" => {
                for ch in &node.children {
                    self.render_content_child(ch, scope, parent_ctm, inherited_dp, buf, depth + 1);
                }
            }
            "PageObject" => {
                let Some(base_ref) = node.attr("BaseRef") else {
                    return;
                };
                let local_ctm = Matrix::parse(node.attr("CTM"));
                let ctm = local_ctm.then(parent_ctm);
                let dp_id = node.attr("DrawParam").or(inherited_dp);
                let dp = scope.resolve_draw_param(dp_id, 0);
                let boundary = node.attr("Boundary").and_then(parse_box);

                let has_clips = node.child("Clips").is_some();
                if has_clips {
                    buf.out.push_str("q\n");
                    if let Some(clips) = node.child("Clips") {
                        for area in clips.children_named("Area") {
                            if let Some(clip_ref) = area.attr("PageObject")
                                && let Some(clip_path) = scope.get_path(clip_ref)
                            {
                                let area_ctm = Matrix::parse(area.attr("CTM")).then(parent_ctm);
                                let cmds = emit_path_geometry(
                                    clip_path,
                                    &area_ctm,
                                    self.unit_scale,
                                    buf.page_h_pt,
                                );
                                if !cmds.is_empty() {
                                    let rule = clip_path.attr("Rule").unwrap_or("NonZero");
                                    let clip_op = if rule.eq_ignore_ascii_case("Even-Odd") {
                                        "W* n\n"
                                    } else {
                                        "W n\n"
                                    };
                                    buf.out.push_str(&cmds);
                                    buf.out.push_str(clip_op);
                                }
                            }
                        }
                    }
                }

                if let Some(text_node) = scope.get_text(base_ref) {
                    self.emit_text(
                        text_node,
                        scope,
                        &dp,
                        &ctm,
                        buf.page_h_pt,
                        buf.out,
                        buf.used_fonts,
                        buf.used_gs,
                    );
                } else if let Some(path_node) = scope.get_path(base_ref) {
                    self.emit_path(path_node, &dp, &ctm, buf.page_h_pt, buf.out, buf.used_gs);
                } else if let Some(img_entry) = scope.get_image(base_ref) {
                    let img_node = img_entry.node;
                    if !is_true(img_node.attr("Invisible")) {
                        let unit_w = img_node
                            .attr("UnitWidth")
                            .and_then(|s| s.parse::<f64>().ok())
                            .or_else(|| boundary.map(|b| b[2]));
                        let unit_h = img_node
                            .attr("UnitHeight")
                            .and_then(|s| s.parse::<f64>().ok())
                            .or_else(|| boundary.map(|b| b[3]));
                        let alpha = img_node
                            .attr("Alpha")
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(1.0);
                        if alpha > 0.004
                            && let Some((img_idx, pw, ph)) = self.ensure_image(base_ref, scope)
                        {
                            buf.used_images.insert(img_idx);
                            let uw = unit_w.unwrap_or(pw as f64);
                            let uh = unit_h.unwrap_or(ph as f64);
                            let s = self.unit_scale;
                            // Transform image unit square [0..1]x[0..1] (bottom-up) -> CEBX top-down -> PDF
                            let a = ctm.a * uw * s;
                            let b = -ctm.b * uw * s;
                            let c = -ctm.c * uh * s;
                            let d = ctm.d * uh * s;
                            let e = (ctm.c * uh + ctm.e) * s;
                            let f = buf.page_h_pt - (ctm.d * uh + ctm.f) * s;
                            let im_name = self.images[img_idx].pdf_name.clone();
                            buf.out.push_str("q\n");
                            if let Some(gs) = self.get_or_register_gs(Some(alpha), None) {
                                let _ = writeln!(buf.out, "/{} gs", gs);
                                buf.used_gs.insert(gs);
                            }
                            let _ = writeln!(
                                buf.out,
                                "{:.4} {:.4} {:.4} {:.4} {:.4} {:.4} cm /{} Do\nQ",
                                a, b, c, d, e, f, im_name
                            );
                        }
                    }
                } else if let Some(cgu_entry) = scope.get_cgu(base_ref) {
                    let cgu_node = cgu_entry.node;
                    if let Some(cgu_content) = cgu_node.child("Content") {
                        self.render_content_node(cgu_content, scope, &ctm, buf, depth + 1);
                    }
                }

                if has_clips {
                    buf.out.push_str("Q\n");
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &mut self,
        node: &XmlNode,
        scope: &ResourceScope<'_>,
        dp: &ResolvedDrawParam,
        ctm: &Matrix,
        page_h_pt: f64,
        out: &mut String,
        used_fonts: &mut BTreeSet<usize>,
        used_gs: &mut BTreeSet<String>,
    ) {
        if is_true(node.attr("Invisible")) {
            return;
        }
        let font_id = node.attr("Font").unwrap_or("");
        let font_idx = self.ensure_font(font_id, scope);
        used_fonts.insert(font_idx);

        let size_pt = node
            .attr("Size")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(10.5);
        let hscale = node
            .attr("HScale")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);
        let obj_alpha = node
            .attr("Alpha")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);
        let do_fill = node.attr("Fill").map(|v| !is_false_str(v)).unwrap_or(true);
        let do_stroke = is_true(node.attr("Stroke"));

        let fill_color = dp.fill_color.unwrap_or(ColorWithAlpha {
            color: PdfColor::Gray(0.0),
            alpha: 1.0,
        });
        let stroke_color = dp.stroke_color.unwrap_or(ColorWithAlpha {
            color: PdfColor::Gray(0.0),
            alpha: 1.0,
        });
        let fill_a = fill_color.alpha * obj_alpha;
        let stroke_a = stroke_color.alpha * obj_alpha;

        let effective_fill = do_fill && fill_a > 0.004;
        let effective_stroke = do_stroke && stroke_a > 0.004;
        if !effective_fill && !effective_stroke {
            return;
        }

        let pdf_font_name = self.fonts[font_idx].pdf_name.clone();

        out.push_str("q\n");
        if let Some(gs) = self.get_or_register_gs(
            if effective_fill { Some(fill_a) } else { None },
            if effective_stroke {
                Some(stroke_a)
            } else {
                None
            },
        ) {
            let _ = writeln!(out, "/{} gs", gs);
            used_gs.insert(gs);
        }
        if effective_fill {
            emit_color_op(out, fill_color.color, false);
        }
        if effective_stroke {
            emit_color_op(out, stroke_color.color, true);
            if let Some(lw) = dp.line_width {
                let _ = writeln!(
                    out,
                    "{:.3} w",
                    (lw * self.unit_scale * ctm.scale_approx()).max(0.1)
                );
            }
        }

        let tr = match (effective_fill, effective_stroke) {
            (true, false) => 0,
            (false, true) => 1,
            (true, true) => 2,
            (false, false) => 3,
        };

        out.push_str("BT\n");
        if tr != 0 {
            let _ = writeln!(out, "{} Tr", tr);
        }
        let _ = writeln!(out, "/{} {:.3} Tf", pdf_font_name, size_pt);

        let mut cur_x = 0.0f64;
        let mut cur_y = 0.0f64;
        let s = self.unit_scale;

        for tc in node.children_named("TextCode") {
            if let Some(xv) = tc.attr("x").and_then(|v| v.parse::<f64>().ok()) {
                cur_x = xv;
            }
            if let Some(yv) = tc.attr("y").and_then(|v| v.parse::<f64>().ok()) {
                cur_y = yv;
            }
            if tc.text.is_empty() {
                continue;
            }

            let hex = {
                let rf = &mut self.fonts[font_idx];
                if let Some(ref mut emb) = rf.embedded {
                    let mut h = String::with_capacity(tc.text.len() * 4);
                    for ch in tc.text.chars() {
                        let gid = emb.unicode_to_gid.get(&(ch as u32)).copied().unwrap_or(0);
                        emb.used_gids.entry(gid).or_insert(ch);
                        rf.used_chars.insert(ch);
                        let _ = write!(&mut h, "{:04X}", gid);
                    }
                    h
                } else {
                    let mut h = String::with_capacity(tc.text.len() * 4);
                    for ch in tc.text.chars() {
                        rf.used_chars.insert(ch);
                    }
                    for unit in tc.text.encode_utf16() {
                        let _ = write!(&mut h, "{:04X}", unit);
                    }
                    h
                }
            };

            let (gx, gy) = ctm.apply(cur_x, cur_y);
            let px = gx * s;
            let py = page_h_pt - gy * s;
            // Scale local X basis row (a, b) by hscale before flipping Y.
            let a = ctm.a * hscale;
            let b = -ctm.b * hscale;
            let c = -ctm.c;
            let d = ctm.d;
            let _ = writeln!(
                out,
                "{:.4} {:.4} {:.4} {:.4} {:.3} {:.3} Tm <{}> Tj",
                a, b, c, d, px, py, hex
            );
        }

        out.push_str("ET\nQ\n");
    }

    fn emit_path(
        &mut self,
        node: &XmlNode,
        dp: &ResolvedDrawParam,
        ctm: &Matrix,
        page_h_pt: f64,
        out: &mut String,
        used_gs: &mut BTreeSet<String>,
    ) {
        if is_true(node.attr("Invisible")) {
            return;
        }
        let do_fill = is_true(node.attr("Fill"));
        let do_stroke = node
            .attr("Stroke")
            .map(|v| !is_false_str(v))
            .unwrap_or(true);
        let obj_alpha = node
            .attr("Alpha")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.0);

        let fill_color = dp.fill_color.unwrap_or(ColorWithAlpha {
            color: PdfColor::Gray(0.0),
            alpha: 1.0,
        });
        let stroke_color = dp.stroke_color.unwrap_or(ColorWithAlpha {
            color: PdfColor::Gray(0.0),
            alpha: 1.0,
        });
        let fill_a = fill_color.alpha * obj_alpha;
        let stroke_a = stroke_color.alpha * obj_alpha;

        let effective_fill = do_fill && fill_a > 0.004;
        let effective_stroke = do_stroke && stroke_a > 0.004;
        if !effective_fill && !effective_stroke {
            return;
        }

        let geom = emit_path_geometry(node, ctm, self.unit_scale, page_h_pt);
        if geom.is_empty() {
            return;
        }

        let even_odd = node
            .attr("Rule")
            .is_some_and(|r| r.eq_ignore_ascii_case("Even-Odd"));

        out.push_str("q\n");
        if let Some(gs) = self.get_or_register_gs(
            if effective_fill { Some(fill_a) } else { None },
            if effective_stroke {
                Some(stroke_a)
            } else {
                None
            },
        ) {
            let _ = writeln!(out, "/{} gs", gs);
            used_gs.insert(gs);
        }
        if effective_fill {
            emit_color_op(out, fill_color.color, false);
        }
        if effective_stroke {
            emit_color_op(out, stroke_color.color, true);
            let lw = dp.line_width.unwrap_or(1.0) * self.unit_scale * ctm.scale_approx();
            let _ = writeln!(out, "{:.3} w", lw.max(0.1));
            if let Some(cap) = dp.line_cap {
                let _ = writeln!(out, "{} J", cap.min(2));
            }
            if let Some(join) = dp.line_join {
                let _ = writeln!(out, "{} j", join.min(2));
            }
            if let Some((ref dashes, phase)) = dp.dash {
                let scaled: Vec<String> = dashes
                    .iter()
                    .map(|d| format!("{:.3}", d * self.unit_scale))
                    .collect();
                let _ = writeln!(
                    out,
                    "[{}] {:.3} d",
                    scaled.join(" "),
                    phase * self.unit_scale
                );
            }
        }
        out.push_str(&geom);
        let paint_op = match (effective_fill, effective_stroke, even_odd) {
            (true, true, true) => "B*",
            (true, true, false) => "B",
            (true, false, true) => "f*",
            (true, false, false) => "f",
            (false, true, _) => "S",
            (false, false, _) => "n",
        };
        let _ = writeln!(out, "{}\nQ", paint_op);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    pub(super) fn color_and_ctm_parsing() {
        let c = parse_cebx_color("[AR #0 #FF #FF #FF]").unwrap();
        assert_eq!(c.alpha, 0.0);
        let c2 = parse_cebx_color("[R #FF #80 #00]").unwrap();
        assert_eq!(c2.alpha, 1.0);
        match c2.color {
            PdfColor::Rgb(r, g, b) => {
                assert!((r - 1.0).abs() < 1e-3);
                assert!((g - 128.0 / 255.0).abs() < 1e-3);
                assert!(b.abs() < 1e-3);
            }
            _ => panic!("expected rgb"),
        }
        let m1 = Matrix::parse(Some("[1 0 0 1 -321 -637]"));
        let m2 = Matrix::parse(Some("[1 0 0 1 321 637]"));
        let id = m1.then(&m2);
        assert!((id.e).abs() < 1e-6 && (id.f).abs() < 1e-6);
    }

    #[test]
    pub(super) fn path_geometry_supports_abbreviated_commands() {
        let node = XmlNode {
            name: "Path".to_string(),
            attrs: vec![],
            text: String::new(),
            children: vec![XmlNode {
                name: "AbbreviatedData".to_string(),
                attrs: vec![],
                text: "S 0 0 L 100 0 Q 100 50 50 50 A 10 10 0 0 1 40 50 C".to_string(),
                children: vec![],
            }],
        };
        let geom = emit_path_geometry(&node, &Matrix::identity(), 1.0, 100.0);
        assert!(geom.contains("0.000 100.000 m"));
        assert!(geom.contains("100.000 100.000 l"));
        assert!(geom.contains(" c\n"));
        assert!(geom.contains("h\n"));
    }
}
