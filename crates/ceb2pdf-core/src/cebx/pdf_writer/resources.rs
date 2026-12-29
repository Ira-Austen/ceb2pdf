use std::collections::HashMap;

use anyhow::{Context, Result, bail};

use super::super::clusters::{DecodedImage, decode_png_to_decoded_image, parse_jpeg_info};
use super::super::xda::resolve_cebx_path;
use super::super::xml::XmlNode;
use super::geometry::{ColorWithAlpha, parse_cebx_color};
use crate::fonts::{encode_pdf_name_bytes, map_chinese_font_alias, normalize_font_name};
use crate::stamp::decode_bmp_to_rgb;

#[derive(Debug, Clone, Default)]
pub(super) struct ResolvedDrawParam {
    pub(super) fill_color: Option<ColorWithAlpha>,
    pub(super) stroke_color: Option<ColorWithAlpha>,
    pub(super) line_width: Option<f64>,
    pub(super) line_cap: Option<u8>,
    pub(super) line_join: Option<u8>,
    pub(super) dash: Option<(Vec<f64>, f64)>,
}

#[derive(Debug, Clone)]
pub(super) struct ResEntry<'a> {
    pub(super) node: &'a XmlNode,
    pub(super) res_file: String,
    pub(super) res_base_dir: String,
}

pub(super) struct ResourceScope<'a> {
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
    pub(super) fn new(parent: Option<&'a ResourceScope<'a>>) -> Self {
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

    pub(super) fn ingest(&mut self, res_xml: &'a XmlNode, res_file: &str) {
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
                        } else if ch.name == "Font"
                            && let Some(id) = ch.attr("ID")
                        {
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
                        } else if ch.name == "Image"
                            && let Some(id) = ch.attr("ID")
                        {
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

    pub(super) fn get_cs(&self, id: &str) -> Option<&(String, u8)> {
        self.color_spaces
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_cs(id)))
    }

    pub(super) fn get_dp(&self, id: &str) -> Option<&'a XmlNode> {
        self.draw_params
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_dp(id)))
    }

    pub(super) fn get_font(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.fonts
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_font(id)))
    }

    pub(super) fn get_font_cluster(&self, id: &str) -> Option<&str> {
        self.font_clusters
            .get(id)
            .map(|s| s.as_str())
            .or_else(|| self.parent.and_then(|p| p.get_font_cluster(id)))
    }

    pub(super) fn get_image(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.images
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_image(id)))
    }

    pub(super) fn get_image_cluster(&self, id: &str) -> Option<&str> {
        self.image_clusters
            .get(id)
            .map(|s| s.as_str())
            .or_else(|| self.parent.and_then(|p| p.get_image_cluster(id)))
    }

    pub(super) fn get_path(&self, id: &str) -> Option<&'a XmlNode> {
        self.paths
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_path(id)))
    }

    pub(super) fn get_text(&self, id: &str) -> Option<&'a XmlNode> {
        self.texts
            .get(id)
            .copied()
            .or_else(|| self.parent.and_then(|p| p.get_text(id)))
    }

    pub(super) fn get_cgu(&self, id: &str) -> Option<&ResEntry<'a>> {
        self.cgus
            .get(id)
            .or_else(|| self.parent.and_then(|p| p.get_cgu(id)))
    }

    pub(super) fn resolve_draw_param(&self, id: Option<&str>, depth: usize) -> ResolvedDrawParam {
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
        if let Some(fc) = node.child("FillColor").and_then(|n| n.attr("Value"))
            && let Some(c) = parse_cebx_color(fc)
        {
            out.fill_color = Some(c);
        }
        if let Some(sc) = node.child("StrokeColor").and_then(|n| n.attr("Value"))
            && let Some(c) = parse_cebx_color(sc)
        {
            out.stroke_color = Some(c);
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

pub(super) fn decode_standalone_image(raw: &[u8], path: &str) -> Result<DecodedImage> {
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

pub(super) fn normalize_cebx_font_name(
    raw: &str,
    is_bold: bool,
    is_italic: bool,
    normalize: bool,
) -> String {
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
        } else if let Some(alias) = map_chinese_font_alias(base.as_str()) {
            base = alias.to_string();
        }
    }

    // Encode any remaining non-ASCII bytes as PDF `#XX` name hex using shared helper.
    let mut encoded =
        String::from_utf8(encode_pdf_name_bytes(base.as_bytes())).unwrap_or_else(|_| base.clone());

    if is_bold && is_italic && !encoded.contains("Bold") && !encoded.contains("Italic") {
        encoded.push_str(",BoldItalic");
    } else if is_bold && !encoded.contains("Bold") {
        encoded.push_str(",Bold");
    } else if is_italic && !encoded.contains("Italic") {
        encoded.push_str(",Italic");
    }
    encoded
}

pub(super) struct TtfMetrics {
    pub(super) units_per_em: f64,
    pub(super) bbox: [i16; 4],
    pub(super) ascent: i16,
    pub(super) descent: i16,
    pub(super) widths: Vec<u16>,
}

pub(super) fn parse_ttf_metrics(ttf: &[u8]) -> Option<TtfMetrics> {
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

/// Parse TrueType `cmap` table (Format 4 / Format 12) for standalone `<FontFile>` embedding.
pub(super) fn parse_ttf_cmap(ttf: &[u8]) -> Option<HashMap<u32, u16>> {
    if ttf.len() < 12 {
        return None;
    }
    let num_tables = u16::from_be_bytes([ttf[4], ttf[5]]) as usize;
    if 12 + num_tables * 16 > ttf.len() {
        return None;
    }
    let mut cmap = None;
    for i in 0..num_tables {
        let off = 12 + i * 16;
        if &ttf[off..off + 4] == b"cmap" {
            let toff = u32::from_be_bytes(ttf[off + 8..off + 12].try_into().unwrap()) as usize;
            let tlen = u32::from_be_bytes(ttf[off + 12..off + 16].try_into().unwrap()) as usize;
            if toff.checked_add(tlen).is_some_and(|e| e <= ttf.len()) {
                cmap = Some(&ttf[toff..toff + tlen]);
            }
            break;
        }
    }
    let cmap = cmap?;
    if cmap.len() < 4 {
        return None;
    }
    let num_sub = u16::from_be_bytes([cmap[2], cmap[3]]) as usize;
    if 4 + num_sub * 8 > cmap.len() {
        return None;
    }

    let mut fmt12_off = None;
    let mut fmt4_off = None;
    for i in 0..num_sub {
        let rec = 4 + i * 8;
        let plat = u16::from_be_bytes([cmap[rec], cmap[rec + 1]]);
        let enc = u16::from_be_bytes([cmap[rec + 2], cmap[rec + 3]]);
        let sub_off = u32::from_be_bytes(cmap[rec + 4..rec + 8].try_into().unwrap()) as usize;
        if sub_off + 2 > cmap.len() {
            continue;
        }
        let fmt = u16::from_be_bytes([cmap[sub_off], cmap[sub_off + 1]]);
        if fmt == 12 && (plat == 0 || (plat == 3 && enc == 10)) {
            fmt12_off = Some(sub_off);
        } else if fmt == 4
            && (plat == 0 || (plat == 3 && (enc == 1 || enc == 10)))
            && fmt4_off.is_none()
        {
            fmt4_off = Some(sub_off);
        }
    }

    let mut map = HashMap::new();
    if let Some(off) = fmt12_off
        && off + 16 <= cmap.len()
    {
        let sub = &cmap[off..];
        let ngroups = u32::from_be_bytes(sub[12..16].try_into().unwrap()) as usize;
        let mut p = 16usize;
        for _ in 0..ngroups {
            if p + 12 > sub.len() {
                break;
            }
            let start = u32::from_be_bytes(sub[p..p + 4].try_into().unwrap());
            let end = u32::from_be_bytes(sub[p + 4..p + 8].try_into().unwrap());
            let start_gid = u32::from_be_bytes(sub[p + 8..p + 12].try_into().unwrap());
            p += 12;
            if end < start || (end - start) > 65536 {
                continue;
            }
            for cp in start..=end {
                let gid = start_gid.saturating_add(cp - start);
                if let Ok(g) = u16::try_from(gid)
                    && g != 0
                {
                    map.insert(cp, g);
                }
            }
        }
        if !map.is_empty() {
            return Some(map);
        }
    }

    if let Some(off) = fmt4_off
        && off + 14 <= cmap.len()
    {
        let sub = &cmap[off..];
        let seg_count_x2 = u16::from_be_bytes([sub[6], sub[7]]) as usize;
        let seg_count = seg_count_x2 / 2;
        let end_off = 14usize;
        let start_off = end_off + seg_count_x2 + 2;
        let delta_off = start_off + seg_count_x2;
        let range_off = delta_off + seg_count_x2;
        if range_off + seg_count_x2 <= sub.len() {
            for s in 0..seg_count {
                let end_c = u16::from_be_bytes([sub[end_off + s * 2], sub[end_off + s * 2 + 1]]);
                let start_c =
                    u16::from_be_bytes([sub[start_off + s * 2], sub[start_off + s * 2 + 1]]);
                let delta =
                    i16::from_be_bytes([sub[delta_off + s * 2], sub[delta_off + s * 2 + 1]]) as i32;
                let id_ro = u16::from_be_bytes([sub[range_off + s * 2], sub[range_off + s * 2 + 1]])
                    as usize;
                if start_c == 0xFFFF && end_c == 0xFFFF {
                    break;
                }
                if end_c < start_c {
                    continue;
                }
                for cp in start_c..=end_c {
                    let gid = if id_ro == 0 {
                        (cp as i32 + delta) as u16
                    } else {
                        let gp = range_off + s * 2 + id_ro + (cp - start_c) as usize * 2;
                        if gp + 2 > sub.len() {
                            0
                        } else {
                            let raw_g = u16::from_be_bytes([sub[gp], sub[gp + 1]]);
                            if raw_g == 0 {
                                0
                            } else {
                                (raw_g as i32 + delta) as u16
                            }
                        }
                    };
                    if gid != 0 {
                        map.insert(cp as u32, gid);
                    }
                }
            }
        }
    }

    if map.is_empty() { None } else { Some(map) }
}
