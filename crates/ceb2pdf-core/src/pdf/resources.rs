use super::parser::{PdfObjectMap, balanced_dict, extract_indirect_ref, find_key_value};

pub(crate) fn resource_dict<'a>(
    owner: &'a [u8],
    key: &[u8],
    objects: &'a PdfObjectMap,
) -> Option<&'a [u8]> {
    let value = &owner[find_key_value(owner, key)?..];
    if value.starts_with(b"<<") {
        balanced_dict(value)
    } else {
        let id = extract_indirect_ref(owner, key)?;
        balanced_dict(&objects.get(&id)?.1)
    }
}

/// Inherited resources are replaced as a whole by the first explicit dictionary.
pub(crate) fn page_resources(mut page_id: u32, objects: &PdfObjectMap) -> Option<&[u8]> {
    for _ in 0..32 {
        let (_, bytes) = objects.get(&page_id)?;
        if let Some(resources) = resource_dict(bytes, b"/Resources", objects) {
            return Some(resources);
        }
        page_id = extract_indirect_ref(bytes, b"/Parent")?;
    }
    None
}
