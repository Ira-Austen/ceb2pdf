use super::PdfFontInfo;
use encoding_rs::GBK;

fn decode_with_map(mut bytes: &[u8], font: &PdfFontInfo) -> String {
    let map = &font.to_unicode;
    let fixed = font.is_utf16be || font.is_identity;
    let mut out = String::with_capacity(bytes.len());
    while let Some((&first, rest)) = bytes.split_first() {
        if let Some(&second) = rest.first()
            && map.code_width(first, second, fixed) == 2
        {
            if let Some(s) = map.get_two(first, second) {
                out.push_str(s);
            } else if !fixed && !first.is_ascii() {
                out.push_str(&GBK.decode(&bytes[..2]).0);
            } else {
                let cp = u16::from_be_bytes([first, second]) as u32;
                if cp >= 0x20
                    && let Some(ch) = char::from_u32(cp)
                {
                    out.push(ch);
                }
            }
            bytes = &rest[1..];
        } else {
            if let Some(s) = map.get_one(first) {
                out.push_str(s);
            } else if first.is_ascii() {
                out.push(first as char);
            }
            bytes = rest;
        }
    }
    out
}

pub(super) fn decode_pdf_text_bytes(bytes: &[u8], font: Option<&PdfFontInfo>) -> String {
    if let Some(font) = font {
        if !font.to_unicode.is_empty() {
            return decode_with_map(bytes, font);
        }
        if font.is_founder_eu {
            let decoded = crate::pdf::decode_founder_eu_bytes(bytes);
            return GBK.decode(&decoded).0.into_owned();
        }
        if font.is_utf16be {
            let units: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }
    GBK.decode(bytes).0.into_owned()
}
