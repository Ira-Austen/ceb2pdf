use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use super::cmap::parse_tounicode_cmap;
use super::{ImageFormat, LayoutScope, PdfFontInfo, PdfImageAsset};
use crate::fonts::{display_font_name, is_pdf_delimiter, is_pdf_whitespace};
use crate::pdf::{
    contains_token_pair, extract_balanced_dict, extract_indirect_ref, extract_name_value,
    extract_object_stream, find_key_value, find_subslice, page_resources, parse_indirect_ref_list,
    parse_uint, resource_dict,
};
use crate::stamp::encode_rgba_png;
use crate::zlib_util::{DEFAULT_MAX_STREAM_BYTES, read_zlib_bounded};

pub(super) fn parse_name_inline_dicts(dict: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < dict.len() {
        if dict[i] == b'/' {
            let start = i + 1;
            let mut end = start;
            while end < dict.len() && !is_pdf_whitespace(dict[end]) && !is_pdf_delimiter(dict[end])
            {
                end += 1;
            }
            let name = String::from_utf8_lossy(&dict[start..end]).into_owned();
            let mut p = end;
            while p < dict.len() && is_pdf_whitespace(dict[p]) {
                p += 1;
            }
            if dict[p..].starts_with(b"<<")
                && let Some(sub) = extract_balanced_dict(&dict[p..])
            {
                i = p + sub.len();
                out.push((name, sub));
                continue;
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

pub(super) fn parse_page_resources(
    page_id: u32,
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    scope: LayoutScope,
    font_cache: &mut HashMap<u32, Rc<PdfFontInfo>>,
    image_cache: &mut HashMap<u32, Rc<PdfImageAsset>>,
) -> (
    HashMap<String, Rc<PdfFontInfo>>,
    HashMap<String, Rc<PdfImageAsset>>,
) {
    let mut fonts = HashMap::new();
    let mut images = HashMap::new();

    let Some(res_slice) = page_resources(page_id, objects) else {
        return (fonts, images);
    };

    if let Some(fd) = resource_dict(res_slice, b"/Font", objects) {
        for (name, obj_id) in parse_name_ref_pairs(fd) {
            let info = if let Some(cached) = font_cache.get(&obj_id) {
                Rc::clone(cached)
            } else if let Some((_, fbytes)) = objects.get(&obj_id) {
                let parsed = Rc::new(parse_font_object(fbytes, objects));
                font_cache.insert(obj_id, Rc::clone(&parsed));
                parsed
            } else {
                continue;
            };
            fonts.insert(name, info);
        }
        for (name, inline_dict) in parse_name_inline_dicts(fd) {
            fonts
                .entry(name)
                .or_insert_with(|| Rc::new(parse_font_object(&inline_dict, objects)));
        }
    }

    // Page text uses font mappings but never embeds or re-encodes a raster image.
    if matches!(scope, LayoutScope::PageText(_)) {
        return (fonts, images);
    }

    if let Some(xd) = resource_dict(res_slice, b"/XObject", objects) {
        for (name, obj_id) in parse_name_ref_pairs(xd) {
            if name.starts_with("CebSeal") {
                continue;
            }
            if let Some(cached) = image_cache.get(&obj_id) {
                images.insert(name, Rc::clone(cached));
                continue;
            }
            if let Some((_, xbytes)) = objects.get(&obj_id)
                && let Some((dict, stream)) = extract_object_stream(xbytes, objects)
            {
                if !contains_token_pair(dict, b"/Subtype", b"/Image") {
                    continue;
                }
                let asset_opt = if find_subslice(dict, b"/DCTDecode").is_some()
                    && stream.len() >= 4
                    && stream[0] == 0xFF
                    && stream[1] == 0xD8
                {
                    Some(Rc::new(PdfImageAsset {
                        format: ImageFormat::Jpeg,
                        bytes: stream.to_vec(),
                    }))
                } else if find_subslice(dict, b"/FlateDecode").is_some() {
                    decode_flate_image_to_png(dict, stream).map(|png_bytes| {
                        Rc::new(PdfImageAsset {
                            format: ImageFormat::Png,
                            bytes: png_bytes,
                        })
                    })
                } else {
                    None
                };
                if let Some(asset) = asset_opt {
                    image_cache.insert(obj_id, Rc::clone(&asset));
                    images.insert(name, asset);
                }
            }
        }
    }

    (fonts, images)
}

pub(super) fn extract_dict_uint(dict: &[u8], key: &[u8]) -> Option<usize> {
    let pos = find_key_value(dict, key)?;
    let (v, _) = parse_uint(&dict[pos..])?;
    Some(v)
}

pub(super) fn has_inverted_gray_decode(dict: &[u8]) -> bool {
    let Some(pos) = find_key_value(dict, b"/Decode") else {
        return false;
    };
    if !dict[pos..].starts_with(b"[") {
        return false;
    }
    let Some(rel_end) = dict[pos..].iter().position(|&b| b == b']') else {
        return false;
    };
    let inner = String::from_utf8_lossy(&dict[pos + 1..pos + rel_end]);
    let nums: Vec<f64> = inner
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    nums.len() >= 2 && nums[0] > nums[1]
}

pub(super) fn decode_flate_image_to_png(dict: &[u8], stream: &[u8]) -> Option<Vec<u8>> {
    let width = extract_dict_uint(dict, b"/Width")?;
    let height = extract_dict_uint(dict, b"/Height")?;
    let bpc = extract_dict_uint(dict, b"/BitsPerComponent").unwrap_or(8);
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let cs = extract_name_value(dict, b"/ColorSpace")?;
    let invert = cs == "DeviceGray" && has_inverted_gray_decode(dict);

    let expected_raw = match (cs.as_str(), bpc) {
        ("DeviceRGB", 8) => width.checked_mul(height)?.checked_mul(3)?,
        ("DeviceGray", 8) => width.checked_mul(height)?,
        ("DeviceGray", 4) => width.div_ceil(2).checked_mul(height)?,
        ("DeviceGray", 1) => width.div_ceil(8).checked_mul(height)?,
        _ => return None,
    };
    let raw = read_zlib_bounded(stream, expected_raw).ok()?;

    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    match (cs.as_str(), bpc) {
        ("DeviceRGB", 8) => {
            let expected = width.checked_mul(height)?.checked_mul(3)?;
            if raw.len() != expected {
                return None;
            }
            for px in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        ("DeviceGray", 8) => {
            let expected = width.checked_mul(height)?;
            if raw.len() != expected {
                return None;
            }
            for &g in &raw {
                let v = if invert { 255 - g } else { g };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        ("DeviceGray", 4) => {
            let row_stride = width.div_ceil(2);
            let expected = row_stride.checked_mul(height)?;
            if raw.len() < expected {
                return None;
            }
            for r in 0..height {
                let row = &raw[r * row_stride..(r + 1) * row_stride];
                for x in 0..width {
                    let nib = if x % 2 == 0 {
                        row[x / 2] >> 4
                    } else {
                        row[x / 2] & 0x0F
                    };
                    let mut v = nib * 17;
                    if invert {
                        v = 255 - v;
                    }
                    rgba.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        ("DeviceGray", 1) => {
            let row_stride = width.div_ceil(8);
            let expected = row_stride.checked_mul(height)?;
            if raw.len() < expected {
                return None;
            }
            for r in 0..height {
                let row = &raw[r * row_stride..(r + 1) * row_stride];
                for x in 0..width {
                    let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                    let mut v = if bit != 0 { 255u8 } else { 0u8 };
                    if invert {
                        v = 255 - v;
                    }
                    rgba.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        _ => return None,
    }

    encode_rgba_png(width as u32, height as u32, &rgba).ok()
}

pub(super) fn parse_font_object(
    fbytes: &[u8],
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> PdfFontInfo {
    let raw_base = extract_name_value(fbytes, b"/BaseFont").unwrap_or_else(|| "SimSun".to_string());
    let decoded_name = display_font_name(raw_base.as_bytes());
    let clean_name = map_to_word_font_name(&decoded_name);
    let encoding = extract_name_value(fbytes, b"/Encoding").unwrap_or_default();
    let is_founder_eu = decoded_name.starts_with("EU-");
    let is_identity = matches!(encoding.as_str(), "Identity-H" | "Identity-V");
    let is_utf16be = encoding.contains("UCS2") || encoding.contains("UTF16");
    let is_explicit_bold =
        decoded_name.contains("Bold") || decoded_name.contains("粗") || decoded_name.contains("BD");

    let to_unicode = extract_indirect_ref(fbytes, b"/ToUnicode")
        .and_then(|id| objects.get(&id))
        .and_then(|(_, b)| extract_object_stream(b, objects))
        .and_then(|(dict, raw)| {
            if find_subslice(dict, b"/FlateDecode").is_some() {
                read_zlib_bounded(raw, DEFAULT_MAX_STREAM_BYTES).ok()
            } else {
                Some(raw.to_vec())
            }
        })
        .map(|cmap| parse_tounicode_cmap(&cmap))
        .unwrap_or_default();

    PdfFontInfo {
        display_name: Arc::from(clean_name),
        is_identity,
        is_utf16be,
        is_explicit_bold,
        is_founder_eu,
        to_unicode,
    }
}

/// Normalize PDF PostScript font names to standard cross-platform desktop font names,
/// stripping private subset prefixes/suffixes and falling back for auto-generated fonts.
pub(super) fn map_to_word_font_name(name: &str) -> String {
    let mut s = name.trim();

    // Strip standard 6-uppercase PDF subset prefix (e.g. "ABCDEF+SimSun" -> "SimSun").
    if s.len() > 7
        && s.as_bytes()[6] == b'+'
        && s.as_bytes()[..6].iter().all(|b| b.is_ascii_uppercase())
    {
        s = &s[7..];
    } else if let Some((prefix, _)) = s.split_once('+') {
        // Strip Founder / GDI subset suffix (e.g. "仿宋_GB2312+ZBQDNp-1", "TT3F6o00+ZBSAjh-12").
        s = prefix;
    }

    // Strip trailing style suffix after comma (e.g. ",Bold", ",Italic").
    if let Some((base, _)) = s.split_once(',') {
        s = base;
    }
    let s = s.trim();

    match s {
        "SimSun" => "宋体".to_string(),
        "NSimSun" => "新宋体".to_string(),
        "FangSong" | "FangSong_GB2312" => "仿宋_GB2312".to_string(),
        "KaiTi" | "KaiTi_GB2312" | "KTJ" => "楷体_GB2312".to_string(),
        "SimHei" => "黑体".to_string(),
        "MicrosoftYaHei" => "微软雅黑".to_string(),
        "FZXiaoBiaoSong-B05S" | "方正小标宋_GBK" => "方正小标宋简体".to_string(),
        "FZFangSong-Z02S" | "方正仿宋_GBK" => "方正仿宋简体".to_string(),
        "FZShuSong-Z01S" | "方正书宋_GBK" => "方正书宋简体".to_string(),
        "FZHei-B01S" | "方正黑体_GBK" => "方正黑体简体".to_string(),
        "FZKai-Z03S" | "方正楷体_GBK" => "方正楷体简体".to_string(),
        "FZDaBiaoSong-B06S" | "方正大标宋_GBK" => "方正大标宋简体".to_string(),
        "Times-Roman" | "TimesNewRoman" | "TimesNewRomanPSMT" | "TimesNewRomanPS-BoldMT" => {
            "Times New Roman".to_string()
        }
        other if other.starts_with("EU-") => "Times New Roman".to_string(),
        other
            if other.starts_with("TT")
                && other.len() >= 4
                && other.as_bytes()[2].is_ascii_hexdigit() =>
        {
            "Times New Roman".to_string()
        }
        other
            if other.is_empty()
                || other.starts_with("FzBookMaker")
                || other.starts_with("BookMaker")
                || other.starts_with("CIDFont") =>
        {
            "宋体".to_string()
        }
        other => other.to_string(),
    }
}

pub(super) fn parse_name_ref_pairs(dict: &[u8]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < dict.len() {
        if dict[i] == b'/' {
            let start = i + 1;
            let mut end = start;
            while end < dict.len() && !is_pdf_whitespace(dict[end]) && !is_pdf_delimiter(dict[end])
            {
                end += 1;
            }
            let name = String::from_utf8_lossy(&dict[start..end]).into_owned();
            let mut p = end;
            while p < dict.len() && is_pdf_whitespace(dict[p]) {
                p += 1;
            }
            if let Some((num, l1)) = parse_uint(&dict[p..]) {
                let mut q = p + l1;
                while q < dict.len() && is_pdf_whitespace(dict[q]) {
                    q += 1;
                }
                if let Some((_gen, l2)) = parse_uint(&dict[q..]) {
                    let mut r = q + l2;
                    while r < dict.len() && is_pdf_whitespace(dict[r]) {
                        r += 1;
                    }
                    if r < dict.len() && dict[r] == b'R' {
                        out.push((name, num as u32));
                        i = r + 1;
                        continue;
                    }
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

pub(super) fn collect_page_content_streams(
    page_bytes: &[u8],
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> Vec<Vec<u8>> {
    let mut ids = Vec::new();
    if let Some(pos) = find_key_value(page_bytes, b"/Contents") {
        if page_bytes[pos..].starts_with(b"[") {
            if let Some(rel_end) = page_bytes[pos..].iter().position(|&b| b == b']') {
                ids = parse_indirect_ref_list(&page_bytes[pos + 1..pos + rel_end]);
            }
        } else if let Some(id) = extract_indirect_ref(page_bytes, b"/Contents") {
            ids.push(id);
        }
    }

    let mut streams = Vec::new();
    for id in ids {
        let Some((_, obytes)) = objects.get(&id) else {
            continue;
        };
        let Some((dict, raw)) = extract_object_stream(obytes, objects) else {
            continue;
        };
        if find_subslice(dict, b"/FlateDecode").is_some() {
            if let Ok(buf) = read_zlib_bounded(raw, DEFAULT_MAX_STREAM_BYTES) {
                streams.push(buf);
            }
        } else {
            streams.push(raw.to_vec());
        }
    }
    streams
}
