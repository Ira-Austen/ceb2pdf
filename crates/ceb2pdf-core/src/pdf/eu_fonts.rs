use std::collections::{BTreeMap, HashMap};

use super::parser::{
    contains_token_pair, extract_balanced_dict, extract_indirect_ref, extract_name_value,
    extract_object_stream, find_key_value, find_subslice, parse_indirect_ref_list, parse_uint,
    read_pdf_hex_string_bytes, read_pdf_literal_string_bytes, replace_int_entry,
    write_escaped_pdf_literal,
};
use super::stamps::build_stream_object_bytes;
use crate::fonts::{is_pdf_delimiter, is_pdf_whitespace};
use crate::zlib_util::{DEFAULT_MAX_STREAM_BYTES, read_zlib_bounded, zlib_compress};

pub(crate) fn decode_founder_eu_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b >= 0x80 && i + 1 < bytes.len() {
            let lo = bytes[i + 1];
            if b == 0xD4 && (0xA0..=0xFE).contains(&lo) {
                out.push(lo - 0x80);
            } else if b == 0xD2 && lo == 0xA1 {
                out.push(b' ');
            } else if b == 0xDB && lo == 0xB1 {
                out.push(b'.');
            } else {
                out.push(b);
                out.push(lo);
            }
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

pub(super) fn rewrite_founder_eu_fonts(
    objects: &mut BTreeMap<u32, (u16, Vec<u8>)>,
    page_obj_nums: &[u32],
) {
    // 1. Identify unembedded Type0 fonts whose /BaseFont starts with "EU-".
    let mut eu_fonts: HashMap<u32, &'static str> = HashMap::new();
    for (&oid, (_, obytes)) in objects.iter() {
        if !contains_token_pair(obytes, b"/Type", b"/Font")
            || !contains_token_pair(obytes, b"/Subtype", b"/Type0")
        {
            continue;
        }
        let Some(base_font) = extract_name_value(obytes, b"/BaseFont") else {
            continue;
        };
        if !base_font.starts_with("EU-") {
            continue;
        }
        // Check descendant font has no embedded FontFile/FontFile2/FontFile3.
        let has_embedded = if let Some(dpos) = find_key_value(obytes, b"/DescendantFonts") {
            let desc_id = if obytes[dpos..].starts_with(b"[") {
                find_subslice(&obytes[dpos..], b"]").and_then(|rel| {
                    parse_indirect_ref_list(&obytes[dpos + 1..dpos + rel])
                        .into_iter()
                        .next()
                })
            } else {
                extract_indirect_ref(obytes, b"/DescendantFonts")
            };
            desc_id
                .and_then(|id| objects.get(&id))
                .map(|(_, db)| {
                    if let Some(fd_id) = extract_indirect_ref(db, b"/FontDescriptor") {
                        objects
                            .get(&fd_id)
                            .is_some_and(|(_, fd)| find_subslice(fd, b"/FontFile").is_some())
                    } else {
                        false
                    }
                })
                .unwrap_or(false)
        } else {
            false
        };
        if !has_embedded {
            let replacement = if base_font.starts_with("EU-H") {
                "Helvetica"
            } else {
                "Times-Roman"
            };
            eu_fonts.insert(oid, replacement);
        }
    }

    if eu_fonts.is_empty() {
        return;
    }

    // 2. Rewrite each page's content stream(s) only for its active EU-* font resource names.
    let mut visited_streams: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for &page_id in page_obj_nums {
        let Some((_, page_bytes)) = objects.get(&page_id) else {
            continue;
        };
        let Some(font_dict) = super::page_resources(page_id, objects)
            .and_then(|resources| super::resources::resource_dict(resources, b"/Font", objects))
        else {
            continue;
        };

        let mut eu_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (name, ref_id) in parse_name_ref_pairs_pdf(font_dict) {
            if eu_fonts.contains_key(&ref_id) {
                eu_names.insert(name);
            }
        }
        if eu_names.is_empty() {
            continue;
        }

        let content_ids = if let Some(cpos) = find_key_value(page_bytes, b"/Contents") {
            if page_bytes[cpos..].starts_with(b"[") {
                find_subslice(&page_bytes[cpos..], b"]")
                    .map(|rel| parse_indirect_ref_list(&page_bytes[cpos + 1..cpos + rel]))
                    .unwrap_or_default()
            } else {
                extract_indirect_ref(page_bytes, b"/Contents")
                    .into_iter()
                    .collect()
            }
        } else {
            Vec::new()
        };

        for cid in content_ids {
            if !visited_streams.insert(cid) {
                continue;
            }
            let (dict_copy, raw_copy, is_flate) = {
                let Some((_, sbytes)) = objects.get(&cid) else {
                    continue;
                };
                let Some((dict, raw)) = extract_object_stream(sbytes, objects) else {
                    continue;
                };
                (
                    dict.to_vec(),
                    raw.to_vec(),
                    find_subslice(dict, b"/FlateDecode").is_some(),
                )
            };
            let decoded = if is_flate {
                let Ok(buf) = read_zlib_bounded(&raw_copy, DEFAULT_MAX_STREAM_BYTES) else {
                    continue;
                };
                buf
            } else {
                raw_copy
            };

            let Some(rewritten) = rewrite_eu_content_stream(&decoded, &eu_names) else {
                continue;
            };

            let final_bytes = if is_flate {
                match zlib_compress(&rewritten) {
                    Ok(z) => z,
                    Err(_) => continue,
                }
            } else {
                rewritten
            };

            // Extract dictionary part starting at "<<" and update /Length cleanly on raw bytes.
            let dict_body = extract_balanced_dict(&dict_copy).unwrap_or(dict_copy);
            let new_dict = replace_int_entry(&dict_body, b"/Length", final_bytes.len());
            if let Some((gen_num, slot)) = objects.get_mut(&cid) {
                let rebuilt = build_stream_object_bytes(cid, *gen_num, &new_dict, &final_bytes);
                *slot = rebuilt;
            }
        }
    }

    // 3. Rewrite the identified unembedded EU-* Type0 font objects to standard Type1 WinAnsi fonts.
    for (oid, target_base) in eu_fonts {
        if let Some((gen_num, slot)) = objects.get_mut(&oid) {
            let new_obj = format!(
                "{} {} obj\n<< /Type /Font /Subtype /Type1 /BaseFont /{} /Encoding /WinAnsiEncoding >>\nendobj\n",
                oid, gen_num, target_base
            );
            *slot = new_obj.into_bytes();
        }
    }
}

fn parse_name_ref_pairs_pdf(dict: &[u8]) -> Vec<(String, u32)> {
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

/// Rewrite string operands belonging to active `eu_names` fonts inside a PDF content stream.
/// Returns `Some(rewritten)` only when at least one byte actually changed.
fn rewrite_eu_content_stream(
    src: &[u8],
    eu_names: &std::collections::HashSet<String>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len());
    let mut changed = false;
    let mut active_eu = false;
    let mut eu_stack: Vec<bool> = Vec::new();
    let mut last_name: Option<String> = None;
    let mut i = 0;

    while i < src.len() {
        let b = src[i];
        if is_pdf_whitespace(b) {
            out.push(b);
            i += 1;
            continue;
        }
        match b {
            b'%' => {
                let s = i;
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
                out.extend_from_slice(&src[s..i]);
            }
            b'(' => {
                let (decoded, next) = read_pdf_literal_string_bytes(src, i);
                if active_eu {
                    let trans = decode_founder_eu_bytes(&decoded);
                    if trans != decoded {
                        changed = true;
                        write_escaped_pdf_literal(&mut out, &trans);
                    } else {
                        out.extend_from_slice(&src[i..next]);
                    }
                } else {
                    out.extend_from_slice(&src[i..next]);
                }
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                out.extend_from_slice(b"<<");
                i += 2;
            }
            b'<' => {
                let (decoded, next) = read_pdf_hex_string_bytes(src, i);
                if active_eu {
                    let trans = decode_founder_eu_bytes(&decoded);
                    if trans != decoded {
                        changed = true;
                        write_escaped_pdf_literal(&mut out, &trans);
                    } else {
                        out.extend_from_slice(&src[i..next]);
                    }
                } else {
                    out.extend_from_slice(&src[i..next]);
                }
                i = next;
            }
            b'/' => {
                let s = i;
                i += 1;
                let nstart = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                last_name = Some(String::from_utf8_lossy(&src[nstart..i]).into_owned());
                out.extend_from_slice(&src[s..i]);
            }
            b'[' | b']' | b'>' => {
                out.push(b);
                i += 1;
            }
            _ => {
                let s = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                if i == s {
                    out.push(src[i]);
                    i += 1;
                    continue;
                }
                let word = &src[s..i];
                if word == b"q" {
                    eu_stack.push(active_eu);
                } else if word == b"Q" {
                    if let Some(prev) = eu_stack.pop() {
                        active_eu = prev;
                    }
                } else if word == b"Tf" {
                    active_eu = last_name.as_deref().is_some_and(|n| eu_names.contains(n));
                }
                out.extend_from_slice(word);
            }
        }
    }

    if changed { Some(out) } else { None }
}
