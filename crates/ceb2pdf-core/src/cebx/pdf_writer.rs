use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::f64::consts::PI;
use std::fmt::Write as FmtWrite;
use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::fonts::normalize_font_name;
use crate::pdf::{PdfOptions, PdfStats};
use crate::stamp::decode_bmp_to_rgb;
use crate::toc::{build_pdf_outlines, build_toc_tree, pdf_utf16be_hex_string};

use super::clusters::{
    DecodedImage, EfcFont, IfcImage, decode_ifc_pixels, decode_png_to_decoded_image, parse_efc,
    parse_ifc, parse_jpeg_info,
};
use super::xda::{CebxArchive, resolve_cebx_path};
use super::xml::{XmlNode, parse_cebx_xml};
use super::{CebxLoadedDoc, parse_box};

/// 2D affine matrix `[a, b, c, d, e, f]` using row-vector convention:
/// `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Debug, Clone, Copy)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    fn parse(s: Option<&str>) -> Self {
        let Some(raw) = s else {
            return Self::identity();
        };
        let cleaned = raw.trim().trim_start_matches('[').trim_end_matches(']');
        let nums: Vec<f64> = cleaned
            .split_whitespace()
            .filter_map(|t| t.parse::<f64>().ok())
            .collect();
        if nums.len() >= 6 {
            Self {
                a: nums[0],
                b: nums[1],
                c: nums[2],
                d: nums[3],
                e: nums[4],
                f: nums[5],
            }
        } else {
            Self::identity()
        }
    }

    /// `self * parent` (apply `self` first, then `parent`).
    fn then(&self, parent: &Matrix) -> Matrix {
        Matrix {
            a: self.a * parent.a + self.b * parent.c,
            b: self.a * parent.b + self.b * parent.d,
            c: self.c * parent.a + self.d * parent.c,
            d: self.c * parent.b + self.d * parent.d,
            e: self.e * parent.a + self.f * parent.c + parent.e,
            f: self.e * parent.b + self.f * parent.d + parent.f,
        }
    }

    fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    fn scale_approx(&self) -> f64 {
        let sx = (self.a * self.a + self.b * self.b).sqrt();
        let sy = (self.c * self.c + self.d * self.d).sqrt();
        0.5 * (sx + sy)
    }
}

#[derive(Debug, Clone, Copy)]
enum PdfColor {
    Gray(f64),
    Rgb(f64, f64, f64),
    Cmyk(f64, f64, f64, f64),
}

#[derive(Debug, Clone, Copy)]
struct ColorWithAlpha {
    color: PdfColor,
    alpha: f64,
}

fn parse_color_component(tok: &str) -> Option<f64> {
    let t = tok.trim();
    if let Some(hex) = t.strip_prefix('#') {
        let v = u32::from_str_radix(hex, 16).ok()?;
        let denom = if hex.len() <= 2 { 255.0 } else { 65535.0 };
        Some((v as f64 / denom).clamp(0.0, 1.0))
    } else if t.contains('.') {
        t.parse::<f64>().ok().map(|v| {
            if v > 1.0 {
                (v / 255.0).clamp(0.0, 1.0)
            } else {
                v.clamp(0.0, 1.0)
            }
        })
    } else {
        t.parse::<f64>().ok().map(|v| (v / 255.0).clamp(0.0, 1.0))
    }
}

fn parse_cebx_color(val: &str) -> Option<ColorWithAlpha> {
    let cleaned = val.trim().trim_start_matches('[').trim_end_matches(']');
    let toks: Vec<&str> = cleaned.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }
    let tag = toks[0].to_ascii_uppercase();
    let vals: Vec<f64> = toks[1..].iter().filter_map(|t| parse_color_component(t)).collect();
    match tag.as_str() {
        "R" | "RGB" if vals.len() >= 3 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[0], vals[1], vals[2]),
            alpha: 1.0,
        }),
        "AR" | "ARGB" if vals.len() >= 4 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[1], vals[2], vals[3]),
            alpha: vals[0],
        }),
        "G" | "GRAY" if !vals.is_empty() => Some(ColorWithAlpha {
            color: PdfColor::Gray(vals[0]),
            alpha: 1.0,
        }),
        "AG" | "AGRAY" if vals.len() >= 2 => Some(ColorWithAlpha {
            color: PdfColor::Gray(vals[1]),
            alpha: vals[0],
        }),
        "C" | "CMYK" if vals.len() >= 4 => Some(ColorWithAlpha {
            color: PdfColor::Cmyk(vals[0], vals[1], vals[2], vals[3]),
            alpha: 1.0,
        }),
        "AC" | "ACMYK" if vals.len() >= 5 => Some(ColorWithAlpha {
            color: PdfColor::Cmyk(vals[1], vals[2], vals[3], vals[4]),
            alpha: vals[0],
        }),
        _ if vals.len() == 3 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[0], vals[1], vals[2]),
            alpha: 1.0,
        }),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct ResolvedDrawParam {
    fill_color: Option<ColorWithAlpha>,
    stroke_color: Option<ColorWithAlpha>,
    line_width: Option<f64>,
    line_cap: Option<u8>,
    line_join: Option<u8>,
    dash: Option<(Vec<f64>, f64)>,
}

#[derive(Debug, Clone)]
struct ResEntry<'a> {
    node: &'a XmlNode,
    res_file: String,
    res_base_dir: String,
}

struct ResourceScope<'a> {
    parent: Option<&'a ResourceScope<'a>>,
    color_spaces: HashMap<String, (String, u8)>, // id -> (Type, BitsPerComponent)
    draw_params: HashMap<String, &'a XmlNode>,
    fonts: HashMap<String, ResEntry<'a>>,
    font_clusters: HashMap<String, String>, // id -> resolved path
    images: HashMap<String, ResEntry<'a>>,
    image_clusters: HashMap<String, String>, // id -> resolved path
    paths: HashMap<String, &'a XmlNode>,
    texts: HashMap<String, &'a XmlNode>,
    cgus: HashMap<String, ResEntry<'a>>,
}

impl<'a> ResourceScope<'a> {
    fn new(parent: Option<&'a ResourceScope<'a>>) -> Self {
        Self {
            parent,
            color_spaces: HashMap::new(),
            draw_params: HashMap::new(),
            fonts: HashMap::new(),
            font_clusters: HashMap::new(),
            images: HashMap::new(),
            image_clusters: HashMap::new(),
            paths: HashMap::new(),
            texts: HashMap::new(),
            cgus: HashMap::new(),
        }
    }

    fn ingest(&mut self, res_xml: &'a XmlNode, res_file: &str) {
        let base_loc = res_xml.attr("BaseLoc").unwrap_or("Res");
        let res_base_dir = resolve_cebx_path(res_file, base_loc);

        for section in &res_xml.children {
            match section.name.as_str() {
                "ColorSpaces" => {
                    for cs in section.children_named("ColorSpace") {
                        if let Some(id) = cs.attr("ID") {
                            let ty = cs.attr("Type").unwrap_or("RGB").to_string();
                            let bpc = cs
                                .attr("BitsPerComponent")
                                .and_then(|s| s.parse::<u8>().ok())
                                .unwrap_or(8);
                            self.color_spaces.insert(id.to_string(), (ty, bpc));
                        }
                    }
                }
                "DrawParams" => {
                    for dp in section.children_named("DrawParam") {
                        if let Some(id) = dp.attr("ID") {
                            self.draw_params.insert(id.to_string(), dp);
                        }
                    }
                }
                "Fonts" => {
                    for ch in &section.children {
                        if ch.name == "EmbeddedFontCluster" {
                            if let (Some(id), Some(loc)) = (ch.attr("ID"), ch.attr("BaseLoc")) {
                                let p = resolve_cebx_path(&format!("{}/_x", res_base_dir), loc);
                                self.font_clusters.insert(id.to_string(), p);
                            }
                        } else if ch.name == "Font" {
                            if let Some(id) = ch.attr("ID") {
                                self.fonts.insert(
                                    id.to_string(),
                                    ResEntry {
                                        node: ch,
                                        res_file: res_file.to_string(),
                                        res_base_dir: res_base_dir.clone(),
                                    },
                                );
                            }
                        }
                    }
                }
                "Images" => {
                    for ch in &section.children {
                        if ch.name == "ImageFileCluster" {
                            if let (Some(id), Some(loc)) = (ch.attr("ID"), ch.attr("BaseLoc")) {
                                let p = if loc.starts_with('/') {
                                    resolve_cebx_path("/", loc)
                                } else {
                                    resolve_cebx_path(&format!("{}/_x", res_base_dir), loc)
                                };
                                self.image_clusters.insert(id.to_string(), p);
                            }
                        } else if ch.name == "Image" {
                            if let Some(id) = ch.attr("ID") {
                                self.images.insert(
                                    id.to_string(),
                                    ResEntry {
                                        node: ch,
                                        res_file: res_file.to_string(),
                                        res_base_dir: res_base_dir.clone(),
                                    },
                                );
                            }
                        }
                    }
                }
                "Paths" => {
                    for p in section.children_named("Path") {
                        if let Some(id) = p.attr("ID") {
                            self.paths.insert(id.to_string(), p);
                        }
                    }
                }
                "Texts" => {
                    for t in section.children_named("Text") {
                        if let Some(id) = t.attr("ID") {
                            self.texts.insert(id.to_string(), t);
                        }
                    }
                }
                "CompositeGraphicUnits" => {
                    for c in section.children_named("CompositeGraphicUnit") {
                        if let Some(id) = c.attr("ID") {
                            self.cgus.insert(
                                id.to_string(),
                                ResEntry {
                                    node: c,
                                    res_file: res_file.to_string(),
                                    res_base_dir: res_base_dir.clone(),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn get_cs(&self, id: &str) -> Option<&(String, u8)> {
        self.color_spaces
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_cs(id)))
    }

    fn get_dp(&self, id: &str) -> Option<&'a XmlNode> {
        self.draw_params
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_dp(id)))
    }

    fn get_font(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.fonts
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_font(id)))
    }

    fn get_font_cluster(&self, id: &str) -> Option<&str> {
        self.font_clusters
            .get(id)
            .map(|s| s.as_str())
            .or_else(|| self.parent.and_then(|p| p.get_font_cluster(id)))
    }

    fn get_image(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.images
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_image(id)))
    }

    fn get_image_cluster(&self, id: &str) -> Option<&str> {
        self.image_clusters
            .get(id)
            .map(|s| s.as_str())
            .or_else(|| self.parent.and_then(|p| p.get_image_cluster(id)))
    }

    fn get_path(&self, id: &str) -> Option<&'a XmlNode> {
        self.paths
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_path(id)))
    }

    fn get_text(&self, id: &str) -> Option<&'a XmlNode> {
        self.texts
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_text(id)))
    }

    fn get_cgu(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.cgus
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_cgu(id)))
    }

    fn resolve_draw_param(&self, id: Option<&str>, depth: usize) -> ResolvedDrawParam {
        let Some(id) = id else {
            return ResolvedDrawParam::default();
        };
        if depth > 8 {
            return ResolvedDrawParam::default();
        }
        let Some(node) = self.get_dp(id) else {
            return ResolvedDrawParam::default();
        };
        let mut out = self.resolve_draw_param(node.attr("Relative"), depth + 1);
        if let Some(fc) = node.child("FillColor").and_then(|n| n.attr("Value")) {
            if let Some(c) = parse_cebx_color(fc) {
                out.fill_color = Some(c);
            }
        }
        if let Some(sc) = node.child("StrokeColor").and_then(|n| n.attr("Value")) {
            if let Some(c) = parse_cebx_color(sc) {
                out.stroke_color = Some(c);
            }
        }
        if let Some(w) = node
            .child("Width")
            .and_then(|n| n.text.trim().parse::<f64>().ok())
        {
            out.line_width = Some(w);
        }
        if let Some(c) = node
            .child("Cap")
            .and_then(|n| n.text.trim().parse::<u8>().ok())
        {
            out.line_cap = Some(c);
        }
        if let Some(j) = node
            .child("Join")
            .and_then(|n| n.text.trim().parse::<u8>().ok())
        {
            out.line_join = Some(j);
        }
        if let Some(d) = node.child("Dash") {
            let nums: Vec<f64> = d
                .text
                .split_whitespace()
                .filter_map(|s| s.parse::<f64>().ok())
                .collect();
            if !nums.is_empty() {
                out.dash = Some((nums, 0.0));
            }
        }
        out
    }
}

struct RegisteredFont {
    pdf_name: String,
    base_font: String,
    is_bold: bool,
    is_italic: bool,
    embedded: Option<EmbeddedFontState>,
    used_chars: BTreeSet<char>,
}

struct EmbeddedFontState {
    ttf_data: Vec<u8>,
    unicode_to_gid: HashMap<u32, u16>,
    used_gids: BTreeMap<u16, char>,
}

struct RegisteredImage {
    pdf_name: String,
    decoded: DecodedImage,
}

struct PdfBuilder<'a> {
    archive: &'a CebxArchive,
    unit_scale: f64,
    normalize_fonts: bool,
    fonts: Vec<RegisteredFont>,
    font_key_to_idx: HashMap<String, usize>,
    images: Vec<RegisteredImage>,
    image_key_to_idx: HashMap<String, usize>,
    ext_gstates: Vec<(Option<u8>, Option<u8>)>, // (fill_alpha_255, stroke_alpha_255)
    gs_map: HashMap<(Option<u8>, Option<u8>), String>,
    ifc_cache: HashMap<String, HashMap<u32, IfcImage>>,
    efc_cache: HashMap<String, HashMap<u32, EfcFont>>,
}

impl<'a> PdfBuilder<'a> {
    fn new(archive: &'a CebxArchive, unit_scale: f64, normalize_fonts: bool) -> Self {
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

    fn get_or_register_gs(&mut self, fill_a: Option<f64>, stroke_a: Option<f64>) -> Option<String> {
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

    fn load_efc_cluster(&mut self, path: &str) -> Option<&HashMap<u32, EfcFont>> {
        if !self.efc_cache.contains_key(path) {
            let bytes = self.archive.get(path)?;
            let parsed = parse_efc(bytes).ok()?;
            self.efc_cache.insert(path.to_string(), parsed);
        }
        self.efc_cache.get(path)
    }

    fn load_ifc_cluster(&mut self, path: &str) -> Option<&HashMap<u32, IfcImage>> {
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
                let fpath = resolve_cebx_path(&format!("{}/_x", entry.res_base_dir), ff.text.trim());
                self.archive.get(&fpath).map(|b| EmbeddedFontState {
                    ttf_data: b.to_vec(),
                    unicode_to_gid: HashMap::new(),
                    used_gids: BTreeMap::new(),
                })
            } else {
                None
            }
        } else {
            None
        };

        let base_font = normalize_cebx_font_name(raw_name, is_bold, is_italic, self.normalize_fonts);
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

    fn ensure_fallback_font(&mut self) -> usize {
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

    fn ensure_image(&mut self, img_id: &str, scope: &ResourceScope<'_>) -> Option<(usize, u32, u32)> {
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
        } else if let Some(ife) = data_node.child("ImageFileEx") {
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
        } else {
            return None;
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
        page_h_pt: f64,
        parent_ctm: &Matrix,
        out: &mut String,
        used_fonts: &mut BTreeSet<usize>,
        used_images: &mut BTreeSet<usize>,
        used_gs: &mut BTreeSet<String>,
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
                        self.render_content_child(
                            lch,
                            scope,
                            page_h_pt,
                            parent_ctm,
                            layer_dp,
                            out,
                            used_fonts,
                            used_images,
                            used_gs,
                            depth + 1,
                        );
                    }
                }
                _ => {
                    self.render_content_child(
                        ch,
                        scope,
                        page_h_pt,
                        parent_ctm,
                        None,
                        out,
                        used_fonts,
                        used_images,
                        used_gs,
                        depth + 1,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_content_child(
        &mut self,
        node: &XmlNode,
        scope: &ResourceScope<'_>,
        page_h_pt: f64,
        parent_ctm: &Matrix,
        inherited_dp: Option<&str>,
        out: &mut String,
        used_fonts: &mut BTreeSet<usize>,
        used_images: &mut BTreeSet<usize>,
        used_gs: &mut BTreeSet<String>,
        depth: usize,
    ) {
        match node.name.as_str() {
            "PageBlock" => {
                for ch in &node.children {
                    self.render_content_child(
                        ch,
                        scope,
                        page_h_pt,
                        parent_ctm,
                        inherited_dp,
                        out,
                        used_fonts,
                        used_images,
                        used_gs,
                        depth + 1,
                    );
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
                    out.push_str("q\n");
                    if let Some(clips) = node.child("Clips") {
                        for area in clips.children_named("Area") {
                            if let Some(clip_ref) = area.attr("PageObject") {
                                if let Some(clip_path) = scope.get_path(clip_ref) {
                                    let area_ctm = Matrix::parse(area.attr("CTM")).then(parent_ctm);
                                    let cmds = emit_path_geometry(
                                        clip_path,
                                        &area_ctm,
                                        self.unit_scale,
                                        page_h_pt,
                                    );
                                    if !cmds.is_empty() {
                                        let rule = clip_path.attr("Rule").unwrap_or("NonZero");
                                        let clip_op = if rule.eq_ignore_ascii_case("Even-Odd") {
                                            "W* n\n"
                                        } else {
                                            "W n\n"
                                        };
                                        out.push_str(&cmds);
                                        out.push_str(clip_op);
                                    }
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
                        page_h_pt,
                        out,
                        used_fonts,
                        used_gs,
                    );
                } else if let Some(path_node) = scope.get_path(base_ref) {
                    self.emit_path(path_node, &dp, &ctm, page_h_pt, out, used_gs);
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
                        if alpha > 0.004 {
                            if let Some((img_idx, pw, ph)) = self.ensure_image(base_ref, scope) {
                                used_images.insert(img_idx);
                                let uw = unit_w.unwrap_or(pw as f64);
                                let uh = unit_h.unwrap_or(ph as f64);
                                let s = self.unit_scale;
                                // Transform image unit square [0..1]x[0..1] (bottom-up) -> CEBX top-down -> PDF
                                let a = ctm.a * uw * s;
                                let b = -ctm.b * uw * s;
                                let c = -ctm.c * uh * s;
                                let d = ctm.d * uh * s;
                                let e = (ctm.c * uh + ctm.e) * s;
                                let f = page_h_pt - (ctm.d * uh + ctm.f) * s;
                                let im_name = self.images[img_idx].pdf_name.clone();
                                out.push_str("q\n");
                                if let Some(gs) = self.get_or_register_gs(Some(alpha), None) {
                                    let _ = writeln!(out, "/{} gs", gs);
                                    used_gs.insert(gs);
                                }
                                let _ = writeln!(
                                    out,
                                    "{:.4} {:.4} {:.4} {:.4} {:.4} {:.4} cm /{} Do\nQ",
                                    a, b, c, d, e, f, im_name
                                );
                            }
                        }
                    }
                } else if let Some(cgu_entry) = scope.get_cgu(base_ref) {
                    let cgu_node = cgu_entry.node;
                    if let Some(cgu_content) = cgu_node.child("Content") {
                        self.render_content_node(
                            cgu_content,
                            scope,
                            page_h_pt,
                            &ctm,
                            out,
                            used_fonts,
                            used_images,
                            used_gs,
                            depth + 1,
                        );
                    }
                }

                if has_clips {
                    out.push_str("Q\n");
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
        let is_embedded = self.fonts[font_idx].embedded.is_some();

        out.push_str("q\n");
        if let Some(gs) = self.get_or_register_gs(
            if effective_fill { Some(fill_a) } else { None },
            if effective_stroke { Some(stroke_a) } else { None },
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
                let _ = writeln!(out, "{:.3} w", (lw * self.unit_scale * ctm.scale_approx()).max(0.1));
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
            let _ = is_embedded;

            let (gx, gy) = ctm.apply(cur_x, cur_y);
            let px = gx * s;
            let py = page_h_pt - gy * s;
            let a = ctm.a * hscale;
            let b = -ctm.b;
            let c = -ctm.c * hscale;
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
        let do_stroke = node.attr("Stroke").map(|v| !is_false_str(v)).unwrap_or(true);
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
            if effective_stroke { Some(stroke_a) } else { None },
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

fn is_true(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("true") | Some("1")
    )
}

fn is_false_str(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0")
}

fn emit_color_op(out: &mut String, color: PdfColor, stroke: bool) {
    match (color, stroke) {
        (PdfColor::Gray(g), false) => {
            let _ = writeln!(out, "{:.4} g", g);
        }
        (PdfColor::Gray(g), true) => {
            let _ = writeln!(out, "{:.4} G", g);
        }
        (PdfColor::Rgb(r, g, b), false) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} rg", r, g, b);
        }
        (PdfColor::Rgb(r, g, b), true) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} RG", r, g, b);
        }
        (PdfColor::Cmyk(c, m, y, k), false) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} {:.4} k", c, m, y, k);
        }
        (PdfColor::Cmyk(c, m, y, k), true) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} {:.4} K", c, m, y, k);
        }
    }
}

fn emit_path_geometry(path_node: &XmlNode, ctm: &Matrix, scale: f64, page_h_pt: f64) -> String {
    let mut out = String::new();
    let to_pdf = |x: f64, y: f64| -> (f64, f64) {
        let (gx, gy) = ctm.apply(x, y);
        (gx * scale, page_h_pt - gy * scale)
    };

    if let Some(abbr) = path_node.child("AbbreviatedData") {
        let toks: Vec<&str> = abbr.text.split_whitespace().collect();
        let mut i = 0usize;
        let mut cur_x = 0.0f64;
        let mut cur_y = 0.0f64;
        while i < toks.len() {
            let cmd = toks[i];
            i += 1;
            match cmd {
                "S" | "M" => {
                    if i + 2 <= toks.len() {
                        if let (Ok(x), Ok(y)) = (toks[i].parse::<f64>(), toks[i + 1].parse::<f64>())
                        {
                            let (px, py) = to_pdf(x, y);
                            let _ = writeln!(out, "{:.3} {:.3} m", px, py);
                            cur_x = x;
                            cur_y = y;
                        }
                        i += 2;
                    }
                }
                "L" => {
                    if i + 2 <= toks.len() {
                        if let (Ok(x), Ok(y)) = (toks[i].parse::<f64>(), toks[i + 1].parse::<f64>())
                        {
                            let (px, py) = to_pdf(x, y);
                            let _ = writeln!(out, "{:.3} {:.3} l", px, py);
                            cur_x = x;
                            cur_y = y;
                        }
                        i += 2;
                    }
                }
                "B" => {
                    if i + 6 <= toks.len() {
                        if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2), Ok(x3), Ok(y3)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<f64>(),
                            toks[i + 4].parse::<f64>(),
                            toks[i + 5].parse::<f64>(),
                        ) {
                            let (p1x, p1y) = to_pdf(x1, y1);
                            let (p2x, p2y) = to_pdf(x2, y2);
                            let (p3x, p3y) = to_pdf(x3, y3);
                            let _ = writeln!(
                                out,
                                "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                p1x, p1y, p2x, p2y, p3x, p3y
                            );
                            cur_x = x3;
                            cur_y = y3;
                        }
                        i += 6;
                    }
                }
                "Q" => {
                    if i + 4 <= toks.len() {
                        if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<f64>(),
                        ) {
                            // Elevate quadratic Bezier to cubic
                            let c1x = cur_x + (2.0 / 3.0) * (x1 - cur_x);
                            let c1y = cur_y + (2.0 / 3.0) * (y1 - cur_y);
                            let c2x = x2 + (2.0 / 3.0) * (x1 - x2);
                            let c2y = y2 + (2.0 / 3.0) * (y1 - y2);
                            let (p1x, p1y) = to_pdf(c1x, c1y);
                            let (p2x, p2y) = to_pdf(c2x, c2y);
                            let (p3x, p3y) = to_pdf(x2, y2);
                            let _ = writeln!(
                                out,
                                "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                p1x, p1y, p2x, p2y, p3x, p3y
                            );
                            cur_x = x2;
                            cur_y = y2;
                        }
                        i += 4;
                    }
                }
                "A" => {
                    // A rx ry rotation largeArc sweep x y
                    if i + 7 <= toks.len() {
                        if let (Ok(rx), Ok(ry), Ok(rot), Ok(large), Ok(sweep), Ok(ex), Ok(ey)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<i32>(),
                            toks[i + 4].parse::<i32>(),
                            toks[i + 5].parse::<f64>(),
                            toks[i + 6].parse::<f64>(),
                        ) {
                            for seg in arc_to_cubics(
                                cur_x,
                                cur_y,
                                rx,
                                ry,
                                rot,
                                large != 0,
                                sweep != 0,
                                ex,
                                ey,
                            ) {
                                let (p1x, p1y) = to_pdf(seg[0], seg[1]);
                                let (p2x, p2y) = to_pdf(seg[2], seg[3]);
                                let (p3x, p3y) = to_pdf(seg[4], seg[5]);
                                let _ = writeln!(
                                    out,
                                    "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                    p1x, p1y, p2x, p2y, p3x, p3y
                                );
                            }
                            cur_x = ex;
                            cur_y = ey;
                        }
                        i += 7;
                    }
                }
                "C" => {
                    out.push_str("h\n");
                }
                _ => {}
            }
        }
        return out;
    }

    // Structured XML path elements
    let mut cur_x = 0.0f64;
    let mut cur_y = 0.0f64;
    for ch in &path_node.children {
        match ch.name.as_str() {
            "Start" => {
                if let Some((x, y)) = parse_point(&ch.text) {
                    let (px, py) = to_pdf(x, y);
                    let _ = writeln!(out, "{:.3} {:.3} m", px, py);
                    cur_x = x;
                    cur_y = y;
                }
            }
            "Line" => {
                if let Some((x, y)) = parse_point(&ch.text) {
                    let (px, py) = to_pdf(x, y);
                    let _ = writeln!(out, "{:.3} {:.3} l", px, py);
                    cur_x = x;
                    cur_y = y;
                }
            }
            "QuadraticBezier" => {
                if let (Some((x1, y1)), Some((x2, y2))) = (
                    ch.attr("Point1").and_then(parse_point),
                    ch.attr("Point2").and_then(parse_point),
                ) {
                    let c1x = cur_x + (2.0 / 3.0) * (x1 - cur_x);
                    let c1y = cur_y + (2.0 / 3.0) * (y1 - cur_y);
                    let c2x = x2 + (2.0 / 3.0) * (x1 - x2);
                    let c2y = y2 + (2.0 / 3.0) * (y1 - y2);
                    let (p1x, p1y) = to_pdf(c1x, c1y);
                    let (p2x, p2y) = to_pdf(c2x, c2y);
                    let (p3x, p3y) = to_pdf(x2, y2);
                    let _ = writeln!(
                        out,
                        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                        p1x, p1y, p2x, p2y, p3x, p3y
                    );
                    cur_x = x2;
                    cur_y = y2;
                }
            }
            "CubicBezier" => {
                if let Some((x3, y3)) = ch.attr("Point3").and_then(parse_point) {
                    let (x1, y1) = ch.attr("Point1").and_then(parse_point).unwrap_or((cur_x, cur_y));
                    let (x2, y2) = ch.attr("Point2").and_then(parse_point).unwrap_or((x3, y3));
                    let (p1x, p1y) = to_pdf(x1, y1);
                    let (p2x, p2y) = to_pdf(x2, y2);
                    let (p3x, p3y) = to_pdf(x3, y3);
                    let _ = writeln!(
                        out,
                        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                        p1x, p1y, p2x, p2y, p3x, p3y
                    );
                    cur_x = x3;
                    cur_y = y3;
                }
            }
            "Arc" => {
                if let (Some((ex, ey)), Some((rx, ry))) = (
                    ch.attr("EndPoint").and_then(parse_point),
                    ch.attr("EllipseSize").and_then(parse_point),
                ) {
                    let rot = ch
                        .attr("RotationAngle")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let large = is_true(ch.attr("LargeArc"));
                    let sweep = is_true(ch.attr("SweepDirection"));
                    for seg in arc_to_cubics(cur_x, cur_y, rx, ry, rot, large, sweep, ex, ey) {
                        let (p1x, p1y) = to_pdf(seg[0], seg[1]);
                        let (p2x, p2y) = to_pdf(seg[2], seg[3]);
                        let (p3x, p3y) = to_pdf(seg[4], seg[5]);
                        let _ = writeln!(
                            out,
                            "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                            p1x, p1y, p2x, p2y, p3x, p3y
                        );
                    }
                    cur_x = ex;
                    cur_y = ey;
                }
            }
            "Close" => {
                out.push_str("h\n");
            }
            _ => {}
        }
    }
    out
}

fn parse_point(s: &str) -> Option<(f64, f64)> {
    let mut it = s.split_whitespace().filter_map(|t| t.parse::<f64>().ok());
    Some((it.next()?, it.next()?))
}

#[allow(clippy::too_many_arguments)]
fn arc_to_cubics(
    x1: f64,
    y1: f64,
    rx_in: f64,
    ry_in: f64,
    phi_deg: f64,
    large_arc: bool,
    sweep: bool,
    x2: f64,
    y2: f64,
) -> Vec<[f64; 6]> {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-6 || ry < 1e-6 || ((x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6) {
        return vec![[x1, y1, x2, y2, x2, y2]];
    }
    let phi = phi_deg * PI / 180.0;
    let cos_p = phi.cos();
    let sin_p = phi.sin();
    let dx = (x1 - x2) * 0.5;
    let dy = (y1 - y2) * 0.5;
    let x1p = cos_p * dx + sin_p * dy;
    let y1p = -sin_p * dx + cos_p * dy;

    let lam = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-12);
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign * (num / den).sqrt();
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);

    let cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5;

    let theta1 = ((y1p - cyp) / ry).atan2((x1p - cxp) / rx);
    let theta2 = ((-y1p - cyp) / ry).atan2((-x1p - cxp) / rx);
    let mut dtheta = theta2 - theta1;
    if sweep && dtheta < 0.0 {
        dtheta += 2.0 * PI;
    } else if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * PI;
    }

    let segs = (dtheta.abs() / (PI * 0.5)).ceil().max(1.0) as usize;
    let step = dtheta / segs as f64;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();
    let mut out = Vec::with_capacity(segs);

    let mut t = theta1;
    for _ in 0..segs {
        let t_next = t + step;
        let (st, ct) = t.sin_cos();
        let (sn, cn) = t_next.sin_cos();
        let p0x = rx * ct;
        let p0y = ry * st;
        let p3x = rx * cn;
        let p3y = ry * sn;
        let p1x = p0x - alpha * rx * st;
        let p1y = p0y + alpha * ry * ct;
        let p2x = p3x + alpha * rx * sn;
        let p2y = p3y - alpha * ry * cn;

        let map = |px: f64, py: f64| -> (f64, f64) {
            (cx + cos_p * px - sin_p * py, cy + sin_p * px + cos_p * py)
        };
        let (c1x, c1y) = map(p1x, p1y);
        let (c2x, c2y) = map(p2x, p2y);
        let (ex, ey) = map(p3x, p3y);
        out.push([c1x, c1y, c2x, c2y, ex, ey]);
        t = t_next;
    }
    out
}

fn decode_standalone_image(raw: &[u8], path: &str) -> Result<DecodedImage> {
    if raw.starts_with(&[0xFF, 0xD8]) {
        let (w, h, comps) = parse_jpeg_info(raw).context("Invalid JPEG SOF header")?;
        return Ok(DecodedImage::Jpeg {
            width: w,
            height: h,
            components: comps,
            data: raw.to_vec(),
        });
    }
    if raw.starts_with(b"BM") {
        let (w, h, rgb) = decode_bmp_to_rgb(raw)?;
        return Ok(DecodedImage::Rgb8 {
            width: w,
            height: h,
            data: rgb,
        });
    }
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return decode_png_to_decoded_image(raw);
    }
    bail!("Unsupported CEBX image format for {}", path)
}

fn normalize_cebx_font_name(raw: &str, is_bold: bool, is_italic: bool, normalize: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "SimSun".to_string();
    }
    // Common Latin fonts with style suffix
    let lower = trimmed.to_ascii_lowercase();
    if lower == "times new roman bold" {
        return "TimesNewRomanPS-BoldMT".to_string();
    }
    if lower == "times new roman italic" {
        return "TimesNewRomanPS-ItalicMT".to_string();
    }
    if lower == "times new roman bold italic" {
        return "TimesNewRomanPS-BoldItalicMT".to_string();
    }
    if lower == "times new roman" {
        return "TimesNewRomanPSMT".to_string();
    }
    if lower == "arial bold" {
        return "Arial-BoldMT".to_string();
    }
    if lower == "arial" {
        return "ArialMT".to_string();
    }

    let mut base = trimmed
        .strip_suffix(" Bold Italic")
        .or_else(|| trimmed.strip_suffix(" Bold"))
        .or_else(|| trimmed.strip_suffix(" Italic"))
        .unwrap_or(trimmed)
        .replace(' ', "");

    if normalize {
        if let Some(norm) = normalize_font_name(base.as_bytes()) {
            base = String::from_utf8_lossy(&norm).into_owned();
        } else {
            // Also try direct UTF-8 alias via normalize_font_name if ASCII-free
            let clean = match base.as_str() {
                "宋体" => Some("SimSun"),
                "黑体" => Some("SimHei"),
                "仿宋" | "仿宋_GB2312" => Some("FangSong"),
                "楷体" | "楷体_GB2312" => Some("KaiTi"),
                "微软雅黑" => Some("MicrosoftYaHei"),
                _ => None,
            };
            if let Some(c) = clean {
                base = c.to_string();
            }
        }
    }

    // Encode any remaining non-ASCII bytes as PDF `#XX` name hex
    let mut encoded = String::with_capacity(base.len() * 2);
    for b in base.bytes() {
        if (0x21..=0x7E).contains(&b)
            && !matches!(
                b,
                b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%' | b'#'
            )
        {
            encoded.push(b as char);
        } else {
            let _ = write!(&mut encoded, "#{:02X}", b);
        }
    }

    if is_bold && is_italic && !encoded.contains("Bold") && !encoded.contains("Italic") {
        encoded.push_str(",BoldItalic");
    } else if is_bold && !encoded.contains("Bold") {
        encoded.push_str(",Bold");
    } else if is_italic && !encoded.contains("Italic") {
        encoded.push_str(",Italic");
    }
    encoded
}

struct TtfMetrics {
    units_per_em: f64,
    bbox: [i16; 4],
    ascent: i16,
    descent: i16,
    widths: Vec<u16>,
}

fn parse_ttf_metrics(ttf: &[u8]) -> Option<TtfMetrics> {
    if ttf.len() < 12 {
        return None;
    }
    let num_tables = u16::from_be_bytes([ttf[4], ttf[5]]) as usize;
    if 12 + num_tables * 16 > ttf.len() {
        return None;
    }
    let mut tables = HashMap::new();
    for i in 0..num_tables {
        let off = 12 + i * 16;
        let tag = &ttf[off..off + 4];
        let toff = u32::from_be_bytes(ttf[off + 8..off + 12].try_into().unwrap()) as usize;
        let tlen = u32::from_be_bytes(ttf[off + 12..off + 16].try_into().unwrap()) as usize;
        if toff + tlen <= ttf.len() {
            tables.insert(tag, &ttf[toff..toff + tlen]);
        }
    }

    let head = tables.get(b"head".as_slice())?;
    if head.len() < 44 {
        return None;
    }
    let units_per_em = u16::from_be_bytes([head[18], head[19]]).max(1) as f64;
    let x_min = i16::from_be_bytes([head[36], head[37]]);
    let y_min = i16::from_be_bytes([head[38], head[39]]);
    let x_max = i16::from_be_bytes([head[40], head[41]]);
    let y_max = i16::from_be_bytes([head[42], head[43]]);

    let hhea = tables.get(b"hhea".as_slice())?;
    if hhea.len() < 36 {
        return None;
    }
    let ascent = i16::from_be_bytes([hhea[4], hhea[5]]);
    let descent = i16::from_be_bytes([hhea[6], hhea[7]]);
    let num_hmtx = u16::from_be_bytes([hhea[34], hhea[35]]) as usize;

    let mut widths = Vec::new();
    if let Some(hmtx) = tables.get(b"hmtx".as_slice()) {
        for i in 0..num_hmtx {
            if i * 4 + 2 <= hmtx.len() {
                widths.push(u16::from_be_bytes([hmtx[i * 4], hmtx[i * 4 + 1]]));
            }
        }
    }

    Some(TtfMetrics {
        units_per_em,
        bbox: [x_min, y_min, x_max, y_max],
        ascent,
        descent,
        widths,
    })
}

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

fn build_tounicode_cmap_from_pairs(pairs: &[(u16, char)]) -> String {
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <0000> <FFFF>\n\
         endcodespacerange\n",
    );
    for chunk in pairs.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(cid, ch) in chunk {
            let mut dst_hex = String::new();
            for u in ch.encode_utf16(&mut [0u16; 2]).iter() {
                let _ = write!(&mut dst_hex, "{:04X}", u);
            }
            let _ = writeln!(cmap, "<{:04X}> <{}>", cid, dst_hex);
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str(
        "endcmap\n\
         CMapName currentdict /CMap defineresource pop\n\
         end\n\
         end\n",
    );
    cmap
}

struct PdfObjWriter {
    objects: Vec<Option<Vec<u8>>>,
}

impl PdfObjWriter {
    fn new() -> Self {
        Self {
            objects: vec![None], // index 0 unused (object 0 is free)
        }
    }

    fn alloc(&mut self) -> u32 {
        let id = self.objects.len() as u32;
        self.objects.push(None);
        id
    }

    fn set(&mut self, id: u32, body: Vec<u8>) {
        self.objects[id as usize] = Some(body);
    }

    fn push(&mut self, body: Vec<u8>) -> u32 {
        let id = self.alloc();
        self.set(id, body);
        id
    }

    fn push_stream(&mut self, dict: &str, data: &[u8]) -> u32 {
        let mut buf = Vec::with_capacity(dict.len() + data.len() + 64);
        buf.extend_from_slice(format!("<< {} /Length {} >>\nstream\n", dict, data.len()).as_bytes());
        buf.extend_from_slice(data);
        buf.extend_from_slice(b"\nendstream");
        self.push(buf)
    }

    fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n");
        let mut offsets = vec![0usize; self.objects.len()];
        for (id, body_opt) in self.objects.iter().enumerate().skip(1) {
            offsets[id] = out.len();
            let body = body_opt.as_deref().unwrap_or(b"null");
            out.extend_from_slice(format!("{} 0 obj\n", id).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", self.objects.len()).as_bytes());
        for off in &offsets[1..] {
            out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        let trailer = format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{}\n%%EOF\n",
            self.objects.len(),
            xref_pos
        );
        out.extend_from_slice(trailer.as_bytes());
        out
    }
}

pub(crate) fn build_pdf_from_cebx(doc: &CebxLoadedDoc, opts: &PdfOptions) -> Result<(Vec<u8>, PdfStats)> {
    // Load document-level PublicRes files
    let mut public_res_xmls: Vec<(String, XmlNode)> = Vec::new();
    let mut templates: HashMap<String, XmlNode> = HashMap::new();
    if let Some(common) = doc.doc_xml.child("CommonData") {
        for pr in common.children_named("PublicRes") {
            let path = resolve_cebx_path(&doc.doc_root_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&path) {
                if let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas) {
                    public_res_xmls.push((path, xml));
                }
            }
        }
        for tp in common.children_named("TemplatePage") {
            if let (Some(id), Some(loc)) = (tp.attr("ID"), tp.attr("BaseLoc")) {
                let path = resolve_cebx_path(&doc.doc_root_path, loc);
                if let Some(bytes) = doc.archive.get(&path) {
                    if let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas) {
                        templates.insert(id.to_string(), xml);
                    }
                }
            }
        }
    }

    let mut public_scope = ResourceScope::new(None);
    for (p, xml) in &public_res_xmls {
        public_scope.ingest(xml, p);
    }

    let mut builder = PdfBuilder::new(&doc.archive, doc.unit_scale, opts.normalize_fonts);

    struct RenderedPage {
        w_pt: f64,
        h_pt: f64,
        stream: String,
        used_fonts: BTreeSet<usize>,
        used_images: BTreeSet<usize>,
        used_gs: BTreeSet<String>,
    }

    let mut rendered_pages = Vec::with_capacity(doc.page_paths.len());
    for (tpl_id_opt, page_path) in &doc.page_paths {
        let Some(page_bytes) = doc.archive.get(page_path) else {
            continue;
        };
        let page_xml = parse_cebx_xml(page_bytes, &doc.schemas)
            .with_context(|| format!("Failed to parse CEBX page {}", page_path))?;

        let box4 = page_xml
            .child("Area")
            .and_then(|a| a.child("PhysicalBox"))
            .and_then(|pb| parse_box(&pb.text))
            .unwrap_or(doc.default_box);
        let w_pt = box4[2] * doc.unit_scale;
        let h_pt = box4[3] * doc.unit_scale;

        let mut page_res_xmls: Vec<(String, XmlNode)> = Vec::new();
        for pr in page_xml.children_named("PageRes") {
            let path = resolve_cebx_path(page_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&path) {
                if let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas) {
                    page_res_xmls.push((path, xml));
                }
            }
        }

        let mut page_scope = ResourceScope::new(Some(&public_scope));
        for (p, xml) in &page_res_xmls {
            page_scope.ingest(xml, p);
        }

        let mut content = String::new();
        let mut used_fonts = BTreeSet::new();
        let mut used_images = BTreeSet::new();
        let mut used_gs = BTreeSet::new();

        // Optional template background
        let effective_tpl = page_xml
            .attr("Template")
            .or(tpl_id_opt.as_deref());
        if let Some(tid) = effective_tpl {
            if let Some(tpl_xml) = templates.get(tid) {
                if let Some(tc) = tpl_xml.child("Content") {
                    builder.render_content_node(
                        tc,
                        &page_scope,
                        h_pt,
                        &Matrix::identity(),
                        &mut content,
                        &mut used_fonts,
                        &mut used_images,
                        &mut used_gs,
                        0,
                    );
                }
            }
        }

        if let Some(pc) = page_xml.child("Content") {
            builder.render_content_node(
                pc,
                &page_scope,
                h_pt,
                &Matrix::identity(),
                &mut content,
                &mut used_fonts,
                &mut used_images,
                &mut used_gs,
                0,
            );
        }

        rendered_pages.push(RenderedPage {
            w_pt,
            h_pt,
            stream: content,
            used_fonts,
            used_images,
            used_gs,
        });
    }

    // Reserve fixed header objects: 1=Catalog, 2=Pages, 3=Info
    let mut writer = PdfObjWriter::new();
    let catalog_id = writer.alloc(); // 1
    let pages_id = writer.alloc(); // 2
    let info_id = writer.alloc(); // 3
    debug_assert_eq!(catalog_id, 1);
    debug_assert_eq!(pages_id, 2);
    debug_assert_eq!(info_id, 3);

    let mut flate_verified = 0usize;
    let mut jpeg_verified = 0usize;
    let mut stream_count = 0usize;

    // Emit Info dict
    let mut info_parts = Vec::new();
    if let Some(ref t) = doc.title {
        info_parts.push(format!("/Title {}", pdf_utf16be_hex_string(t)));
    }
    if let Some(ref a) = doc.author {
        info_parts.push(format!("/Author {}", pdf_utf16be_hex_string(a)));
    }
    let producer = doc.creator.as_deref().unwrap_or("ceb2pdf");
    info_parts.push(format!("/Producer {}", pdf_utf16be_hex_string(producer)));
    writer.set(
        info_id,
        format!("<< {} >>", info_parts.join(" ")).into_bytes(),
    );

    // Emit ExtGState objects
    let mut gs_obj_ids: HashMap<String, u32> = HashMap::new();
    for (idx, &(fq, sq)) in builder.ext_gstates.iter().enumerate() {
        let mut dict = String::from("<< /Type /ExtGState");
        if let Some(a) = fq {
            let _ = write!(&mut dict, " /ca {:.4}", a as f64 / 255.0);
        }
        if let Some(a) = sq {
            let _ = write!(&mut dict, " /CA {:.4}", a as f64 / 255.0);
        }
        dict.push_str(" >>");
        let id = writer.push(dict.into_bytes());
        gs_obj_ids.insert(format!("GS{}", idx + 1), id);
    }

    // Emit Image XObjects
    let mut img_obj_ids = Vec::with_capacity(builder.images.len());
    for img in &builder.images {
        let id = match &img.decoded {
            DecodedImage::Jpeg {
                width,
                height,
                components,
                data,
            } => {
                let cs = match components {
                    1 => "/DeviceGray",
                    4 => "/DeviceCMYK",
                    _ => "/DeviceRGB",
                };
                if opts.verify_streams {
                    if !data.starts_with(&[0xFF, 0xD8]) {
                        bail!("JPEG stream verification failed for {}", img.pdf_name);
                    }
                    jpeg_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {} /BitsPerComponent 8 /Filter /DCTDecode",
                        width, height, cs
                    ),
                    data,
                )
            }
            DecodedImage::Rgb8 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Gray8 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Gray1 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Rgba8 {
                width,
                height,
                rgb,
                alpha,
            } => {
                let za = zlib_compress(alpha)?;
                let zr = zlib_compress(rgb)?;
                if opts.verify_streams {
                    verify_flate(&za)?;
                    verify_flate(&zr)?;
                    flate_verified += 2;
                }
                stream_count += 2;
                let smask_id = writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &za,
                );
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask {} 0 R /Filter /FlateDecode",
                        width, height, smask_id
                    ),
                    &zr,
                )
            }
        };
        img_obj_ids.push(id);
    }

    // Emit Font objects
    let mut font_obj_ids = Vec::with_capacity(builder.fonts.len());
    let mut font_display_names = Vec::with_capacity(builder.fonts.len());
    for font in &builder.fonts {
        font_display_names.push(font.base_font.clone());
        let flags = 4u32 | if font.is_italic { 64 } else { 0 };
        let stem_v = if font.is_bold { 120 } else { 80 };

        let type0_id = if let Some(ref emb) = font.embedded {
            let z_ttf = zlib_compress(&emb.ttf_data)?;
            if opts.verify_streams {
                verify_flate(&z_ttf)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let ff2_id = writer.push_stream(
                &format!("/Length1 {} /Filter /FlateDecode", emb.ttf_data.len()),
                &z_ttf,
            );
            let metrics = parse_ttf_metrics(&emb.ttf_data);
            let (bbox_str, asc, desc, upem) = match metrics {
                Some(ref m) => {
                    let k = 1000.0 / m.units_per_em;
                    (
                        format!(
                            "[{} {} {} {}]",
                            (m.bbox[0] as f64 * k).round() as i32,
                            (m.bbox[1] as f64 * k).round() as i32,
                            (m.bbox[2] as f64 * k).round() as i32,
                            (m.bbox[3] as f64 * k).round() as i32
                        ),
                        (m.ascent as f64 * k).round() as i32,
                        (m.descent as f64 * k).round() as i32,
                        m.units_per_em,
                    )
                }
                None => ("[-200 -200 1200 900]".to_string(), 859, -141, 1000.0),
            };
            let fd_id = writer.push(
                format!(
                    "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox {} /ItalicAngle {} /Ascent {} /Descent {} /CapHeight {} /StemV {} /FontFile2 {} 0 R >>",
                    font.base_font,
                    flags,
                    bbox_str,
                    if font.is_italic { -12 } else { 0 },
                    asc,
                    desc,
                    asc,
                    stem_v,
                    ff2_id
                )
                .into_bytes(),
            );

            let mut w_entries = String::new();
            if let Some(ref m) = metrics {
                if !m.widths.is_empty() {
                    let k = 1000.0 / upem;
                    for &gid in emb.used_gids.keys() {
                        let raw_w = m
                            .widths
                            .get(gid as usize)
                            .or_else(|| m.widths.last())
                            .copied()
                            .unwrap_or(1000);
                        let _ = write!(&mut w_entries, "{} [{}] ", gid, (raw_w as f64 * k).round() as i32);
                    }
                }
            }
            let w_clause = if w_entries.is_empty() {
                String::new()
            } else {
                format!(" /W [ {}]", w_entries)
            };
            let cid_id = writer.push(
                format!(
                    "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /CIDToGIDMap /Identity /DW 1000{} >>",
                    font.base_font, fd_id, w_clause
                )
                .into_bytes(),
            );

            let pairs: Vec<(u16, char)> = emb.used_gids.iter().map(|(&g, &c)| (g, c)).collect();
            let cmap = build_tounicode_cmap_from_pairs(&pairs);
            let z_cmap = zlib_compress(cmap.as_bytes())?;
            if opts.verify_streams {
                verify_flate(&z_cmap)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let tu_id = writer.push_stream("/Filter /FlateDecode", &z_cmap);

            writer.push(
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>",
                    font.base_font, cid_id, tu_id
                )
                .into_bytes(),
            )
        } else {
            let fd_id = writer.push(
                format!(
                    "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox [-200 -220 1200 950] /ItalicAngle {} /Ascent 859 /Descent -141 /CapHeight 800 /StemV {} >>",
                    font.base_font,
                    flags,
                    if font.is_italic { -12 } else { 0 },
                    stem_v
                )
                .into_bytes(),
            );
            let cid_id = writer.push(
                format!(
                    "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 4 >> /FontDescriptor {} 0 R /DW 1000 /W [ 32 126 500 ] >>",
                    font.base_font, fd_id
                )
                .into_bytes(),
            );
            let mut pairs = Vec::new();
            for &ch in &font.used_chars {
                let mut buf = [0u16; 2];
                let enc = ch.encode_utf16(&mut buf);
                if enc.len() == 1 {
                    pairs.push((enc[0], ch));
                }
            }
            let cmap = build_tounicode_cmap_from_pairs(&pairs);
            let z_cmap = zlib_compress(cmap.as_bytes())?;
            if opts.verify_streams {
                verify_flate(&z_cmap)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let tu_id = writer.push_stream("/Filter /FlateDecode", &z_cmap);

            writer.push(
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /UniGB-UTF16-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>",
                    font.base_font, cid_id, tu_id
                )
                .into_bytes(),
            )
        };
        font_obj_ids.push(type0_id);
    }

    // Emit Page objects + Contents streams
    let mut page_obj_ids = Vec::with_capacity(rendered_pages.len());
    let mut page_heights = Vec::with_capacity(rendered_pages.len());
    for rp in &rendered_pages {
        let z_content = zlib_compress(rp.stream.as_bytes())?;
        if opts.verify_streams {
            verify_flate(&z_content)?;
            flate_verified += 1;
        }
        stream_count += 1;
        let content_id = writer.push_stream("/Filter /FlateDecode", &z_content);

        let mut res_parts = Vec::new();
        if !rp.used_fonts.is_empty() {
            let mut d = String::from("/Font <<");
            for &fi in &rp.used_fonts {
                let _ = write!(&mut d, " /{} {} 0 R", builder.fonts[fi].pdf_name, font_obj_ids[fi]);
            }
            d.push_str(" >>");
            res_parts.push(d);
        }
        if !rp.used_images.is_empty() {
            let mut d = String::from("/XObject <<");
            for &ii in &rp.used_images {
                let _ = write!(&mut d, " /{} {} 0 R", builder.images[ii].pdf_name, img_obj_ids[ii]);
            }
            d.push_str(" >>");
            res_parts.push(d);
        }
        if !rp.used_gs.is_empty() {
            let mut d = String::from("/ExtGState <<");
            for gs_name in &rp.used_gs {
                if let Some(&gid) = gs_obj_ids.get(gs_name) {
                    let _ = write!(&mut d, " /{} {} 0 R", gs_name, gid);
                }
            }
            d.push_str(" >>");
            res_parts.push(d);
        }

        let page_id = writer.push(
            format!(
                "<< /Type /Page /Parent {} 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources << {} >> /Contents {} 0 R >>",
                pages_id,
                rp.w_pt,
                rp.h_pt,
                res_parts.join(" "),
                content_id
            )
            .into_bytes(),
        );
        page_obj_ids.push(page_id);
        page_heights.push(rp.h_pt);
    }

    let kids: Vec<String> = page_obj_ids.iter().map(|id| format!("{} 0 R", id)).collect();
    writer.set(
        pages_id,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            page_obj_ids.len()
        )
        .into_bytes(),
    );

    // Optional TOC /Outlines
    let mut toc_embedded = 0usize;
    let outlines_ref = if opts.embed_toc && !doc.toc_entries.is_empty() {
        let tree = build_toc_tree(&doc.toc_entries);
        let mut next_id = writer.objects.len() as u32;
        if let Some((root_id, objs)) =
            build_pdf_outlines(&tree, &page_obj_ids, &page_heights, &mut next_id)
        {
            while (writer.objects.len() as u32) < next_id {
                writer.alloc();
            }
            for (oid, raw_obj) in objs {
                // build_pdf_outlines includes `"N 0 obj\n...\nendobj\n"`, extract body inside.
                let text = String::from_utf8_lossy(&raw_obj);
                if let (Some(st), Some(en)) = (text.find("<<"), text.rfind(">>")) {
                    writer.set(oid, text[st..en + 2].as_bytes().to_vec());
                }
            }
            toc_embedded = doc.toc_entries.len();
            format!(" /Outlines {} 0 R /PageMode /UseOutlines", root_id)
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    writer.set(
        catalog_id,
        format!("<< /Type /Catalog /Pages {} 0 R{} >>", pages_id, outlines_ref).into_bytes(),
    );

    let pdf_bytes = writer.serialize();
    let stats = PdfStats {
        pdf_version: format!("%PDF-1.5 (CEBX {})", doc.archive.physical_model),
        encrypt_filter: None,
        object_count: writer.objects.len().saturating_sub(1),
        stream_count,
        page_count: page_obj_ids.len(),
        flate_verified,
        jpeg_verified,
        stamps_embedded: 0,
        stamp_placements: Vec::new(),
        toc_entries_embedded: toc_embedded,
        fonts: font_display_names,
    };
    Ok((pdf_bytes, stats))
}

fn verify_flate(z: &[u8]) -> Result<()> {
    let mut dec = ZlibDecoder::new(z);
    let mut buf = Vec::new();
    dec.read_to_end(&mut buf)
        .context("FlateDecode stream verification failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_and_ctm_parsing() {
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
    fn path_geometry_supports_abbreviated_commands() {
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
