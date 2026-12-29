use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};

use super::{ParsedClassicXref, PdfStats, XrefEntry};
use crate::fonts::{display_font_name, is_pdf_delimiter, is_pdf_whitespace};
use crate::zlib_util::{DEFAULT_MAX_VERIFY_BYTES, verify_flate_bounded};

pub(crate) fn collect_ordered_pages(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    root_obj_num: Option<u32>,
) -> Vec<u32> {
    let catalog_id = root_obj_num.or_else(|| {
        objects
            .iter()
            .find(|(_, (_, b))| contains_token_pair(b, b"/Type", b"/Catalog"))
            .map(|(&id, _)| id)
    });
    if let Some(cid) = catalog_id
        && let Some((_, cat_bytes)) = objects.get(&cid)
        && let Some(pages_id) = extract_indirect_ref(cat_bytes, b"/Pages")
    {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        collect_pages_recursive(objects, pages_id, &mut result, &mut visited);
        if !result.is_empty() {
            return result;
        }
    }
    // Fallback: all objects with /Type /Page in object-number order
    objects
        .iter()
        .filter(|(_, (_, b))| is_page_object(b))
        .map(|(&id, _)| id)
        .collect()
}

fn collect_pages_recursive(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    node_id: u32,
    out: &mut Vec<u32>,
    visited: &mut Vec<u32>,
) {
    if visited.contains(&node_id) {
        return;
    }
    visited.push(node_id);
    let Some((_, bytes)) = objects.get(&node_id) else {
        return;
    };
    if is_page_object(bytes) {
        out.push(node_id);
        return;
    }
    if let Some(kids_pos) = find_key_value(bytes, b"/Kids")
        && bytes[kids_pos..].starts_with(b"[")
        && let Some(rel_end) = bytes[kids_pos..].iter().position(|&b| b == b']')
    {
        let arr = &bytes[kids_pos + 1..kids_pos + rel_end];
        for kid_id in parse_indirect_ref_list(arr) {
            collect_pages_recursive(objects, kid_id, out, visited);
        }
    }
}

pub(crate) fn parse_indirect_ref_list(slice: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < slice.len() {
        while i < slice.len() && is_pdf_whitespace(slice[i]) {
            i += 1;
        }
        if let Some((num, l1)) = parse_uint(&slice[i..]) {
            let mut p = i + l1;
            while p < slice.len() && is_pdf_whitespace(slice[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&slice[p..]) {
                p += l2;
                while p < slice.len() && is_pdf_whitespace(slice[p]) {
                    p += 1;
                }
                if p < slice.len() && slice[p] == b'R' {
                    out.push(num as u32);
                    i = p + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

pub(crate) fn extract_media_box(bytes: &[u8]) -> Option<[f64; 4]> {
    let pos = find_key_value(bytes, b"/MediaBox")?;
    if !bytes[pos..].starts_with(b"[") {
        return None;
    }
    let rel_end = bytes[pos..].iter().position(|&b| b == b']')?;
    let inside = std::str::from_utf8(&bytes[pos + 1..pos + rel_end]).ok()?;
    let nums: Vec<f64> = inside
        .split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    if nums.len() >= 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

/// Resolve a page's `/MediaBox`, walking up the `/Parent` chain (up to 8 hops) when inherited.
pub(crate) fn resolve_page_media_box(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    page_id: u32,
) -> [f64; 4] {
    let mut cur_id = Some(page_id);
    for _ in 0..8 {
        let Some(id) = cur_id else {
            break;
        };
        let Some((_, bytes)) = objects.get(&id) else {
            break;
        };
        if let Some(mb) = extract_media_box(bytes) {
            return mb;
        }
        cur_id = extract_indirect_ref(bytes, b"/Parent");
    }
    [0.0, 0.0, 595.0, 842.0]
}

pub(crate) type PdfObjectMap = BTreeMap<u32, (u16, Vec<u8>)>;

/// Helper used by `layout.rs` to parse a clean (already decrypted) PDF into an object map + ordered pages.
pub(crate) fn parse_decrypted_pdf_objects(pdf: &[u8]) -> Result<(PdfObjectMap, Vec<u32>)> {
    let classic = parse_classic_xref_chain(pdf)?;
    let (entries, root_obj) = match classic {
        Some(c) => {
            let r = extract_indirect_ref(&c.trailer_dict, b"/Root");
            (c.entries, r)
        }
        None => (scan_indirect_objects(pdf), None),
    };
    let ordered = build_object_ranges(pdf, &entries);
    let mut map = BTreeMap::new();
    for &(obj_num, start, end) in &ordered {
        let gen_num = entries[&obj_num].generation;
        map.insert(
            obj_num,
            (gen_num, trim_to_endobj(&pdf[start..end]).to_vec()),
        );
    }
    let pages = collect_ordered_pages(&map, root_obj);
    Ok((map, pages))
}

/// Extract the raw bytes of a stream from an already-decrypted indirect object slice.
pub(crate) fn extract_object_stream<'a>(
    obj: &'a [u8],
    all_objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> Option<(&'a [u8], &'a [u8])> {
    let kw = find_stream_keyword(obj)?;
    let dict = &obj[..kw];
    let data_start = skip_stream_eol(obj, kw + 6);

    let len = if let Some(pos) = find_key_value(dict, b"/Length") {
        let rest = &dict[pos..];
        if let Some((n1, l1)) = parse_uint(rest) {
            let mut p = l1;
            while p < rest.len() && is_pdf_whitespace(rest[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&rest[p..]) {
                let mut p2 = p + l2;
                while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
                    p2 += 1;
                }
                if p2 < rest.len() && rest[p2] == b'R' {
                    all_objects.get(&(n1 as u32)).and_then(|(_, lo)| {
                        let okw = find_subslice(lo, b"obj")?;
                        let mut q = okw + 3;
                        while q < lo.len() && is_pdf_whitespace(lo[q]) {
                            q += 1;
                        }
                        parse_uint(&lo[q..]).map(|(v, _)| v)
                    })
                } else {
                    Some(n1)
                }
            } else {
                Some(n1)
            }
        } else {
            None
        }
    } else {
        None
    };

    let stream_len = match len {
        Some(l) if data_start + l <= obj.len() => l,
        _ => {
            let rel_end = find_subslice(&obj[data_start..], b"endstream")?;
            let mut l = rel_end;
            if l >= 2 && &obj[data_start + l - 2..data_start + l] == b"\r\n" {
                l -= 2;
            } else if l >= 1
                && (obj[data_start + l - 1] == b'\n' || obj[data_start + l - 1] == b'\r')
            {
                l -= 1;
            }
            l
        }
    };
    Some((dict, &obj[data_start..data_start + stream_len]))
}

pub(super) fn verify_single_stream(
    obj_num: u32,
    dict: &[u8],
    data: &[u8],
    stats: &mut PdfStats,
) -> Result<()> {
    if find_subslice(dict, b"/FlateDecode").is_some()
        && find_subslice(dict, b"/DCTDecode").is_none()
        && find_subslice(dict, b"/ASCII85Decode").is_none()
        && find_subslice(dict, b"/ASCIIHexDecode").is_none()
    {
        verify_flate_bounded(data, DEFAULT_MAX_VERIFY_BYTES).with_context(|| {
            format!(
                "Stream verification failed: object {} invalid zlib data",
                obj_num
            )
        })?;
        stats.flate_verified += 1;
    } else if find_subslice(dict, b"/DCTDecode").is_some() {
        if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
            bail!(
                "Stream verification failed: object {} invalid JPEG header ({:02x?})",
                obj_num,
                &data[..data.len().min(8)]
            );
        }
        stats.jpeg_verified += 1;
    }
    Ok(())
}

pub(super) fn parse_classic_xref_chain(pdf: &[u8]) -> Result<Option<ParsedClassicXref>> {
    let sx_offset = match find_last_startxref(pdf) {
        Some(off) => off,
        None => return Ok(None),
    };
    if sx_offset >= pdf.len() {
        return Ok(None);
    }

    let mut p = sx_offset;
    while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
        p += 1;
    }
    if !pdf[p..].starts_with(b"xref") {
        return Ok(None);
    }

    let mut entries: BTreeMap<u32, XrefEntry> = BTreeMap::new();
    let mut seen_objs: HashSet<u32> = HashSet::new();
    let mut newest_trailer: Option<Vec<u8>> = None;
    let mut visited = Vec::new();
    let mut cur_off = Some(sx_offset);

    while let Some(off) = cur_off {
        if visited.contains(&off) || off >= pdf.len() {
            break;
        }
        visited.push(off);

        let mut pos = off;
        while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
            pos += 1;
        }
        if !pdf[pos..].starts_with(b"xref") {
            break;
        }
        pos += 4;

        loop {
            while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                pos += 1;
            }
            if pos >= pdf.len() || pdf[pos..].starts_with(b"trailer") {
                break;
            }
            let (first_obj, next_pos) = match parse_uint(&pdf[pos..]) {
                Some(v) => v,
                None => break,
            };
            pos += next_pos;
            while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                pos += 1;
            }
            let (count, next_pos2) = match parse_uint(&pdf[pos..]) {
                Some(v) => v,
                None => break,
            };
            pos += next_pos2;

            for i in 0..count {
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                let (obj_off, l1) = match parse_uint(&pdf[pos..]) {
                    Some(v) => v,
                    None => break,
                };
                pos += l1;
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                let (gen_num, l2) = match parse_uint(&pdf[pos..]) {
                    Some(v) => v,
                    None => break,
                };
                pos += l2;
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                if pos >= pdf.len() {
                    break;
                }
                let kind = pdf[pos];
                pos += 1;
                let obj_num = (first_obj + i) as u32;
                // Record both `n` and `f` entries from newest revision so deleted objects
                // from older `/Prev` revisions are never resurrected.
                if seen_objs.insert(obj_num) && kind == b'n' && obj_off > 0 && obj_off < pdf.len() {
                    entries.insert(
                        obj_num,
                        XrefEntry {
                            offset: obj_off,
                            generation: gen_num as u16,
                        },
                    );
                }
            }
        }

        cur_off = None;
        if let Some(tr_rel) = find_subslice(&pdf[pos..], b"trailer") {
            let tr_pos = pos + tr_rel + 7;
            if let Some(dict) = extract_balanced_dict(&pdf[tr_pos..]) {
                if let Some(prev) = extract_int_value(&dict, b"/Prev") {
                    cur_off = Some(prev);
                }
                if newest_trailer.is_none() {
                    newest_trailer = Some(dict);
                }
            }
        }
    }

    match newest_trailer {
        Some(trailer_dict) if !entries.is_empty() => Ok(Some(ParsedClassicXref {
            entries,
            trailer_dict,
        })),
        _ => Ok(None),
    }
}

pub(super) fn find_last_startxref(pdf: &[u8]) -> Option<usize> {
    let search_start = pdf.len().saturating_sub(2048);
    let tail = &pdf[search_start..];
    let mut last = None;
    let mut pos = 0;
    while let Some(rel) = find_subslice(&tail[pos..], b"startxref") {
        last = Some(pos + rel + 9);
        pos += rel + 9;
    }
    let idx = last?;
    let mut p = idx;
    while p < tail.len() && is_pdf_whitespace(tail[p]) {
        p += 1;
    }
    parse_uint(&tail[p..]).map(|(v, _)| v)
}

pub(super) fn scan_indirect_objects(pdf: &[u8]) -> BTreeMap<u32, XrefEntry> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < pdf.len() {
        let at_boundary = i == 0 || is_pdf_whitespace(pdf[i - 1]);
        if at_boundary
            && pdf[i].is_ascii_digit()
            && let Some((num, l1)) = parse_uint(&pdf[i..])
        {
            let mut p = i + l1;
            if p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                    p += 1;
                }
                if let Some((gen_num, l2)) = parse_uint(&pdf[p..]) {
                    p += l2;
                    if p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                        while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                            p += 1;
                        }
                        if pdf[p..].starts_with(b"obj")
                            && (p + 3 >= pdf.len()
                                || is_pdf_whitespace(pdf[p + 3])
                                || is_pdf_delimiter(pdf[p + 3]))
                        {
                            map.insert(
                                num as u32,
                                XrefEntry {
                                    offset: i,
                                    generation: gen_num as u16,
                                },
                            );
                            i = p + 3;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    map
}

pub(super) fn build_object_ranges(
    pdf: &[u8],
    entries: &BTreeMap<u32, XrefEntry>,
) -> Vec<(u32, usize, usize)> {
    let mut sorted: Vec<(u32, usize)> = entries.iter().map(|(&n, e)| (n, e.offset)).collect();
    sorted.sort_by_key(|&(_, off)| off);

    let mut ranges = Vec::with_capacity(sorted.len());
    for i in 0..sorted.len() {
        let (num, start) = sorted[i];
        let end = if i + 1 < sorted.len() {
            sorted[i + 1].1
        } else {
            pdf.len()
        };
        if start < end {
            ranges.push((num, start, end));
        }
    }
    ranges
}

pub(super) fn trim_to_endobj(slice: &[u8]) -> &[u8] {
    // If the object contains a stream, search for `endobj` starting after `endstream`
    // so binary stream bytes containing `endobj` never truncate the object.
    let search_from = if let Some(stream_pos) = find_stream_keyword(slice) {
        let after_stream = skip_stream_eol(slice, stream_pos + 6);
        if let Some(rel_end) = find_subslice(&slice[after_stream..], b"endstream") {
            after_stream + rel_end + 9
        } else {
            after_stream
        }
    } else {
        0
    };
    if let Some(rel) = find_subslice(&slice[search_from..], b"endobj") {
        let mut end = search_from + rel + 6;
        while end < slice.len() && (slice[end] == b'\r' || slice[end] == b'\n') {
            end += 1;
        }
        &slice[..end]
    } else {
        slice
    }
}

pub(crate) fn find_stream_keyword(obj: &[u8]) -> Option<usize> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&obj[search..], b"stream") {
        let pos = search + rel;
        let before_ok = pos == 0 || is_pdf_whitespace(obj[pos - 1]) || obj[pos - 1] == b'>';
        let after = pos + 6;
        let after_ok = after < obj.len() && (obj[after] == b'\r' || obj[after] == b'\n');
        let not_endstream = pos < 3 || &obj[pos - 3..pos] != b"end";
        if before_ok && after_ok && not_endstream {
            return Some(pos);
        }
        search = pos + 6;
    }
    None
}

pub(super) fn skip_stream_eol(obj: &[u8], pos: usize) -> usize {
    if pos + 1 < obj.len() && obj[pos] == b'\r' && obj[pos + 1] == b'\n' {
        pos + 2
    } else if pos < obj.len() && (obj[pos] == b'\n' || obj[pos] == b'\r') {
        pos + 1
    } else {
        pos
    }
}

pub(super) fn resolve_stream_length(
    pdf: &[u8],
    dict: &[u8],
    obj: &[u8],
    data_start: usize,
    entries: &BTreeMap<u32, XrefEntry>,
) -> Result<usize> {
    if let Some(pos) = find_key_value(dict, b"/Length") {
        let rest = &dict[pos..];
        if let Some((n1, l1)) = parse_uint(rest) {
            let mut p = l1;
            while p < rest.len() && is_pdf_whitespace(rest[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&rest[p..]) {
                let mut p2 = p + l2;
                while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
                    p2 += 1;
                }
                if p2 < rest.len() && rest[p2] == b'R' {
                    if let Some(ent) = entries.get(&(n1 as u32)) {
                        let lo = ent.offset;
                        let le = (lo + 128).min(pdf.len());
                        let len_obj = &pdf[lo..le];
                        if let Some(obj_kw) = find_subslice(len_obj, b"obj") {
                            let mut q = obj_kw + 3;
                            while q < len_obj.len() && is_pdf_whitespace(len_obj[q]) {
                                q += 1;
                            }
                            if let Some((val, _)) = parse_uint(&len_obj[q..]) {
                                return Ok(val);
                            }
                        }
                    }
                    // Indirect reference could not be resolved; fall through to `endstream` search
                    // instead of mistakenly returning the object number `n1` as the byte length.
                } else {
                    return Ok(n1);
                }
            } else {
                return Ok(n1);
            }
        }
    }

    let rel_end = find_subslice(&obj[data_start..], b"endstream")
        .context("Failed to resolve /Length or find endstream")?;
    let mut len = rel_end;
    if len >= 2 && &obj[data_start + len - 2..data_start + len] == b"\r\n" {
        len -= 2;
    } else if len >= 1 && (obj[data_start + len - 1] == b'\n' || obj[data_start + len - 1] == b'\r')
    {
        len -= 1;
    }
    Ok(len)
}

pub(super) fn detect_encrypt_filter(
    pdf: &[u8],
    trailer_dict: &[u8],
    entries: &BTreeMap<u32, XrefEntry>,
) -> Option<String> {
    let val_pos = find_key_value(trailer_dict, b"/Encrypt")?;
    let rest = &trailer_dict[val_pos..];
    if rest.starts_with(b"<<") {
        let dict = extract_balanced_dict(rest)?;
        return Some(
            extract_name_value(&dict, b"/Filter").unwrap_or_else(|| "Unknown".to_string()),
        );
    }
    if let Some((obj_num, _)) = parse_uint(rest) {
        if let Some(ent) = entries.get(&(obj_num as u32)) {
            let end = (ent.offset + 1024).min(pdf.len());
            let slice = trim_to_endobj(&pdf[ent.offset..end]);
            return Some(
                extract_name_value(slice, b"/Filter").unwrap_or_else(|| "Unknown".to_string()),
            );
        }
        return Some("Unknown".to_string());
    }
    None
}

pub(super) fn detect_encrypt_filter_global(pdf: &[u8]) -> Option<String> {
    if find_subslice(pdf, b"/Filter /SECURITY_CEB").is_some()
        || find_subslice(pdf, b"/Filter/SECURITY_CEB").is_some()
    {
        return Some("SECURITY_CEB".to_string());
    }
    if find_subslice(pdf, b"/Filter /Standard").is_some()
        || find_subslice(pdf, b"/Filter/Standard").is_some()
    {
        return Some("Standard".to_string());
    }
    if find_subslice(pdf, b"/EBX_FOUNDER").is_some() {
        return Some("EBX_FOUNDER".to_string());
    }
    if find_subslice(pdf, b"/Encrypt").is_some() {
        return Some("Unknown".to_string());
    }
    None
}

pub(crate) fn extract_indirect_ref(buf: &[u8], key: &[u8]) -> Option<u32> {
    let val_pos = find_key_value(buf, key)?;
    let rest = &buf[val_pos..];
    let (obj_num, l1) = parse_uint(rest)?;
    let mut p = l1;
    while p < rest.len() && is_pdf_whitespace(rest[p]) {
        p += 1;
    }
    let (_gen, l2) = parse_uint(&rest[p..])?;
    let mut p2 = p + l2;
    while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
        p2 += 1;
    }
    if p2 < rest.len() && rest[p2] == b'R' {
        Some(obj_num as u32)
    } else {
        None
    }
}

pub(super) fn clean_trailer_dict(trailer_dict: &[u8], new_size: u32) -> Vec<u8> {
    let mut out = trailer_dict.to_vec();
    out = remove_dict_entry(&out, b"/Encrypt");
    out = remove_dict_entry(&out, b"/Prev");
    out = remove_dict_entry(&out, b"/XRefStm");
    out = replace_int_entry(&out, b"/Size", new_size as usize);
    out
}

pub(super) fn blank_encrypt_in_place(dict: &mut [u8]) {
    if let Some((start, end)) = find_dict_entry_span(dict, b"/Encrypt") {
        for b in &mut dict[start..end] {
            *b = b' ';
        }
    }
}

pub(super) fn remove_dict_entry(dict: &[u8], key: &[u8]) -> Vec<u8> {
    if let Some((start, end)) = find_dict_entry_span(dict, key) {
        let mut out = Vec::with_capacity(dict.len());
        out.extend_from_slice(&dict[..start]);
        out.extend_from_slice(&dict[end..]);
        out
    } else {
        dict.to_vec()
    }
}

pub(super) fn replace_int_entry(dict: &[u8], key: &[u8], new_val: usize) -> Vec<u8> {
    if let Some((start, end)) = find_dict_entry_span(dict, key) {
        let mut out = Vec::with_capacity(dict.len() + 16);
        out.extend_from_slice(&dict[..start]);
        out.extend_from_slice(key);
        out.push(b' ');
        out.extend_from_slice(new_val.to_string().as_bytes());
        out.extend_from_slice(&dict[end..]);
        out
    } else {
        dict.to_vec()
    }
}

pub(super) fn find_dict_entry_span(dict: &[u8], key: &[u8]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&dict[search..], key) {
        let kstart = search + rel;
        let kend = kstart + key.len();
        if kend < dict.len() && !is_pdf_whitespace(dict[kend]) && !is_pdf_delimiter(dict[kend]) {
            search = kend;
            continue;
        }
        let mut p = kend;
        while p < dict.len() && is_pdf_whitespace(dict[p]) {
            p += 1;
        }
        if p >= dict.len() {
            return Some((kstart, p));
        }
        let val_end = if dict[p..].starts_with(b"<<") {
            p + balanced_dict(&dict[p..])?.len()
        } else if let Some((_, l1)) = parse_uint(&dict[p..]) {
            let mut q = p + l1;
            let save = q;
            while q < dict.len() && is_pdf_whitespace(dict[q]) {
                q += 1;
            }
            if let Some((_, l2)) = parse_uint(&dict[q..]) {
                let mut q2 = q + l2;
                while q2 < dict.len() && is_pdf_whitespace(dict[q2]) {
                    q2 += 1;
                }
                if q2 < dict.len() && dict[q2] == b'R' {
                    q2 + 1
                } else {
                    save
                }
            } else {
                save
            }
        } else {
            let mut q = p;
            while q < dict.len() && !is_pdf_whitespace(dict[q]) && !is_pdf_delimiter(dict[q]) {
                q += 1;
            }
            q
        };
        return Some((kstart, val_end));
    }
    None
}

pub(super) fn is_page_object(obj: &[u8]) -> bool {
    contains_token_pair(obj, b"/Type", b"/Page")
}

pub(crate) fn contains_token_pair(buf: &[u8], key: &[u8], val: &[u8]) -> bool {
    if let Some(pos) = find_key_value(buf, key)
        && buf[pos..].starts_with(val)
    {
        let end = pos + val.len();
        return end >= buf.len() || is_pdf_whitespace(buf[end]) || is_pdf_delimiter(buf[end]);
    }
    false
}

pub(super) fn collect_font_names(obj: &[u8], out: &mut Vec<String>) {
    if let Some(pos) = find_key_value(obj, b"/BaseFont")
        && pos < obj.len()
        && obj[pos] == b'/'
    {
        let start = pos + 1;
        let mut end = start;
        while end < obj.len() && !is_pdf_whitespace(obj[end]) && !is_pdf_delimiter(obj[end]) {
            end += 1;
        }
        if end > start {
            out.push(display_font_name(&obj[start..end]));
        }
    }
}

pub(crate) fn find_key_value(buf: &[u8], key: &[u8]) -> Option<usize> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&buf[search..], key) {
        let pos = search + rel + key.len();
        if pos < buf.len() && !is_pdf_whitespace(buf[pos]) && !is_pdf_delimiter(buf[pos]) {
            search = pos;
            continue;
        }
        let mut p = pos;
        while p < buf.len() && is_pdf_whitespace(buf[p]) {
            p += 1;
        }
        return Some(p);
    }
    None
}

pub(super) fn extract_int_value(buf: &[u8], key: &[u8]) -> Option<usize> {
    let pos = find_key_value(buf, key)?;
    parse_uint(&buf[pos..]).map(|(v, _)| v)
}

pub(crate) fn extract_name_value(buf: &[u8], key: &[u8]) -> Option<String> {
    let pos = find_key_value(buf, key)?;
    if pos >= buf.len() || buf[pos] != b'/' {
        return None;
    }
    let start = pos + 1;
    let mut end = start;
    while end < buf.len() && !is_pdf_whitespace(buf[end]) && !is_pdf_delimiter(buf[end]) {
        end += 1;
    }
    Some(String::from_utf8_lossy(&buf[start..end]).into_owned())
}

pub(crate) fn extract_balanced_dict(buf: &[u8]) -> Option<Vec<u8>> {
    balanced_dict(buf).map(<[u8]>::to_vec)
}

pub(super) fn balanced_dict(buf: &[u8]) -> Option<&[u8]> {
    let start = find_subslice(buf, b"<<")?;
    let mut depth = 0usize;
    let mut i = start;
    while i < buf.len() {
        let b = buf[i];
        // Skip literal strings `(...)` so binary `/O`/`/U` bytes containing `<<`/`>>` never confuse depth.
        if b == b'(' {
            let mut pdepth = 1usize;
            i += 1;
            while i < buf.len() && pdepth > 0 {
                match buf[i] {
                    b'\\' => i = (i + 2).min(buf.len()),
                    b'(' => {
                        pdepth += 1;
                        i += 1;
                    }
                    b')' => {
                        pdepth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        if b == b'%' {
            while i < buf.len() && buf[i] != b'\n' && buf[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if i + 1 < buf.len() && b == b'<' && buf[i + 1] == b'<' {
            depth += 1;
            i += 2;
        } else if i + 1 < buf.len() && b == b'>' && buf[i + 1] == b'>' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(&buf[start..i]);
            }
        } else {
            i += 1;
        }
    }
    None
}

pub(crate) fn parse_uint(buf: &[u8]) -> Option<(usize, usize)> {
    let mut val = 0usize;
    let mut len = 0usize;
    while len < buf.len() && buf[len].is_ascii_digit() {
        val = val
            .checked_mul(10)?
            .checked_add((buf[len] - b'0') as usize)?;
        len += 1;
    }
    if len == 0 { None } else { Some((val, len)) }
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode Founder private `EU-*` 2-byte Latin/digit font codes into ASCII bytes.
/// Verified against real CEB 3.00 documents (`EU-BZ`):
/// - `0xD4 0xA0..=0xFE` -> `lo - 0x80` (`0xD4B0..=0xD4B9` -> `'0'..='9'`, `0xD4AD` -> `'-'`)
pub(super) fn read_pdf_literal_string_bytes(src: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < src.len() && depth > 0 {
        let b = src[i];
        if b == b'\\' && i + 1 < src.len() {
            i += 1;
            match src[i] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'(' => out.push(b'('),
                b')' => out.push(b')'),
                b'\\' => out.push(b'\\'),
                b'\r' => {
                    if i + 1 < src.len() && src[i + 1] == b'\n' {
                        i += 1;
                    }
                }
                b'\n' => {}
                d if (b'0'..=b'7').contains(&d) => {
                    let mut val = (d - b'0') as u32;
                    for _ in 0..2 {
                        if i + 1 < src.len() && (b'0'..=b'7').contains(&src[i + 1]) {
                            i += 1;
                            val = val * 8 + (src[i] - b'0') as u32;
                        } else {
                            break;
                        }
                    }
                    out.push((val & 0xFF) as u8);
                }
                other => out.push(other),
            }
            i += 1;
        } else if b == b'(' {
            depth += 1;
            out.push(b);
            i += 1;
        } else if b == b')' {
            depth -= 1;
            if depth > 0 {
                out.push(b);
            }
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    (out, i)
}

pub(super) fn read_pdf_hex_string_bytes(src: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut hex = Vec::new();
    let mut i = start + 1;
    while i < src.len() && src[i] != b'>' {
        if src[i].is_ascii_hexdigit() {
            hex.push(src[i]);
        }
        i += 1;
    }
    if i < src.len() && src[i] == b'>' {
        i += 1;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    };
    let mut out = Vec::with_capacity(hex.len().div_ceil(2));
    let mut j = 0;
    while j < hex.len() {
        let hi = nibble(hex[j]);
        let lo = if j + 1 < hex.len() {
            nibble(hex[j + 1])
        } else {
            0
        };
        out.push((hi << 4) | lo);
        j += 2;
    }
    (out, i)
}

pub(super) fn write_pdf_hex_string(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(b'<');
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0F) as usize]);
    }
    out.push(b'>');
}

pub(super) fn write_escaped_pdf_literal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'(');
    for &b in bytes {
        match b {
            b'(' => out.extend_from_slice(b"\\("),
            b')' => out.extend_from_slice(b"\\)"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\n' => out.extend_from_slice(b"\\n"),
            other => out.push(other),
        }
    }
    out.push(b')');
}
