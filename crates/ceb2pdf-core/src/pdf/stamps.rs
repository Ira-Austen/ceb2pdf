use super::parser::{
    PdfObjectMap, find_dict_entry_span, find_key_value, find_subslice, parse_uint,
    remove_dict_entry,
};
use super::resources::{page_resources, resource_dict};
use crate::fonts::is_pdf_whitespace;

pub(super) fn build_stream_object(obj_num: u32, dict: &str, stream_data: &[u8]) -> Vec<u8> {
    build_stream_object_bytes(obj_num, 0, dict.as_bytes(), stream_data)
}

pub(super) fn build_stream_object_bytes(
    obj_num: u32,
    gen_num: u16,
    dict: &[u8],
    stream_data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(dict.len() + stream_data.len() + 48);
    out.extend_from_slice(format!("{obj_num} {gen_num} obj\n").as_bytes());
    out.extend_from_slice(dict);
    out.extend_from_slice(b"\nstream\n");
    out.extend_from_slice(stream_data);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out
}

fn with_entry(dict: &[u8], key: &[u8], value: &[u8]) -> Vec<u8> {
    let (start, end) = find_dict_entry_span(dict, key).unwrap_or_else(|| {
        let pos = find_subslice(dict, b"<<").map_or(0, |i| i + 2);
        (pos, pos)
    });
    [&dict[..start], b" ", key, b" ", value, &dict[end..]].concat()
}

/// Clone the effective dictionaries onto this page. Both may be inherited or
/// referenced by other pages which must keep their original resource names.
pub(super) fn add_seal_resources<'a>(
    objects: &mut PdfObjectMap,
    page_id: u32,
    seals: impl IntoIterator<Item = (&'a mut String, u32)>,
) {
    let Some((_, page)) = objects.get(&page_id) else {
        return;
    };
    let resources = page_resources(page_id, objects).unwrap_or(b"<< >>");
    let mut xobjects = resource_dict(resources, b"/XObject", objects)
        .unwrap_or(b"<< >>")
        .to_vec();
    for (name, image_id) in seals {
        let mut key = format!("/{name}");
        while find_key_value(&xobjects, key.as_bytes()).is_some() {
            name.push('_');
            key.push('_');
        }
        xobjects = with_entry(
            &xobjects,
            key.as_bytes(),
            format!("{image_id} 0 R").as_bytes(),
        );
    }
    let resources = with_entry(resources, b"/XObject", &xobjects);
    let updated = with_entry(page, b"/Resources", &resources);
    objects.get_mut(&page_id).unwrap().1 = updated;
}

pub(super) fn wrap_page_contents(page_bytes: &[u8], prefix_id: u32, suffix_id: u32) -> Vec<u8> {
    if let Some(val_pos) = find_key_value(page_bytes, b"/Contents") {
        if page_bytes[val_pos..].starts_with(b"[") {
            if let Some(rel_end) = page_bytes[val_pos..].iter().position(|&b| b == b']') {
                let inner = &page_bytes[val_pos + 1..val_pos + rel_end];
                let mut out = Vec::with_capacity(page_bytes.len() + 32);
                out.extend_from_slice(&page_bytes[..val_pos + 1]);
                out.extend_from_slice(format!("{prefix_id} 0 R ").as_bytes());
                out.extend_from_slice(inner);
                out.extend_from_slice(format!(" {suffix_id} 0 R").as_bytes());
                out.extend_from_slice(&page_bytes[val_pos + rel_end..]);
                return out;
            }
        } else if let Some((orig_num, l1)) = parse_uint(&page_bytes[val_pos..]) {
            let mut p = val_pos + l1;
            while p < page_bytes.len() && is_pdf_whitespace(page_bytes[p]) {
                p += 1;
            }
            if let Some((orig_gen, l2)) = parse_uint(&page_bytes[p..]) {
                p += l2;
                while p < page_bytes.len() && is_pdf_whitespace(page_bytes[p]) {
                    p += 1;
                }
                if p < page_bytes.len() && page_bytes[p] == b'R' {
                    let span_end = p + 1;
                    let replacement =
                        format!("[{prefix_id} 0 R {orig_num} {orig_gen} R {suffix_id} 0 R]");
                    let mut out = Vec::with_capacity(page_bytes.len() + replacement.len());
                    out.extend_from_slice(&page_bytes[..val_pos]);
                    out.extend_from_slice(replacement.as_bytes());
                    out.extend_from_slice(&page_bytes[span_end..]);
                    return out;
                }
            }
        }
    }
    // No existing /Contents: keep q/Q balanced by injecting both streams.
    if let Some(pos) = find_subslice(page_bytes, b"<<") {
        let insert_at = pos + 2;
        let snippet = format!(" /Contents [{prefix_id} 0 R {suffix_id} 0 R]");
        let mut out = Vec::with_capacity(page_bytes.len() + snippet.len());
        out.extend_from_slice(&page_bytes[..insert_at]);
        out.extend_from_slice(snippet.as_bytes());
        out.extend_from_slice(&page_bytes[insert_at..]);
        return out;
    }
    page_bytes.to_vec()
}

pub(super) fn inject_outlines_into_catalog(cat_bytes: &[u8], outlines_id: u32) -> Vec<u8> {
    let cleaned = remove_dict_entry(cat_bytes, b"/Outlines");
    let cleaned = remove_dict_entry(&cleaned, b"/PageMode");
    if let Some(pos) = find_subslice(&cleaned, b"<<") {
        let insert_at = pos + 2;
        let snippet = format!(" /Outlines {outlines_id} 0 R /PageMode /UseOutlines");
        let mut out = Vec::with_capacity(cleaned.len() + snippet.len());
        out.extend_from_slice(&cleaned[..insert_at]);
        out.extend_from_slice(snippet.as_bytes());
        out.extend_from_slice(&cleaned[insert_at..]);
        return out;
    }
    cleaned
}
