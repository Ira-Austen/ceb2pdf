use encoding_rs::GBK;

/// Map common Chinese GBK font names used in Founder CEB files to standard cross-platform PostScript names.
pub(crate) fn map_chinese_font_alias(name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    match trimmed {
        "宋体" | "SimSun" => Some("SimSun"),
        "新宋体" | "NSimSun" => Some("NSimSun"),
        "仿宋" | "仿宋_GB2312" | "FangSong" | "FangSong_GB2312" => Some("FangSong"),
        "楷体" | "楷体_GB2312" | "KaiTi" | "KaiTi_GB2312" => Some("KaiTi"),
        "黑体" | "SimHei" => Some("SimHei"),
        "微软雅黑" => Some("MicrosoftYaHei"),
        "华文宋体" => Some("STSong"),
        "华文仿宋" => Some("STFangsong"),
        "华文楷体" => Some("STKaiti"),
        "华文黑体" => Some("STHeiti"),
        "华文中宋" => Some("STZhongsong"),
        "华文细黑" => Some("STXihei"),
        "隶书" => Some("LiSu"),
        "幼圆" => Some("YouYuan"),
        "方正小标宋简体" | "方正小标宋_GBK" => Some("FZXiaoBiaoSong-B05S"),
        "方正仿宋简体" | "方正仿宋_GBK" => Some("FZFangSong-Z02S"),
        "方正楷体简体" | "方正楷体_GBK" => Some("FZKai-Z03S"),
        "方正黑体简体" | "方正黑体_GBK" => Some("FZHei-B01S"),
        "方正书宋简体" | "方正书宋_GBK" => Some("FZShuSong-Z01S"),
        "方正大标宋简体" | "方正大标宋_GBK" => Some("FZDaBiaoSong-B06S"),
        "方正魏碑简体" | "方正魏碑_GBK" => Some("FZWeiBei-S03S"),
        "方正姚体简体" | "方正姚体_GBK" => Some("FZYaoTi-M06S"),
        _ => None,
    }
}

/// Decode `#XX` PDF name hex escapes into raw bytes.
fn decode_pdf_name_bytes(name_no_slash: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name_no_slash.len());
    let mut i = 0;
    while i < name_no_slash.len() {
        if name_no_slash[i] == b'#'
            && i + 2 < name_no_slash.len()
            && let (Some(hi), Some(lo)) =
                (hex_val(name_no_slash[i + 1]), hex_val(name_no_slash[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(name_no_slash[i]);
        i += 1;
    }
    out
}

/// Encode bytes as a valid PDF name token (without leading `/`).
pub(crate) fn encode_pdf_name_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        if (0x21..=0x7E).contains(&b) && !is_pdf_delimiter(b) && b != b'#' {
            out.push(b);
        } else {
            out.push(b'#');
            let hex = b"0123456789ABCDEF";
            out.push(hex[(b >> 4) as usize]);
            out.push(hex[(b & 0x0F) as usize]);
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

pub fn is_pdf_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

fn split_subset_prefix(decoded: &[u8]) -> (&[u8], &[u8]) {
    if decoded.len() > 7
        && decoded[6] == b'+'
        && decoded[..6].iter().all(|b| b.is_ascii_uppercase())
    {
        (&decoded[..7], &decoded[7..])
    } else {
        (&[][..], decoded)
    }
}

/// Normalize a single PDF font name (without leading `/`).
/// Handles optional subset prefix (`ABCDEF+...`), Founder/GDI `+suffix`, GBK hex names,
/// and standard CJK/ASCII aliases.
pub fn normalize_font_name(raw_name: &[u8]) -> Option<Vec<u8>> {
    let decoded = if raw_name.contains(&b'#') {
        decode_pdf_name_bytes(raw_name)
    } else {
        raw_name.to_vec()
    };

    let (prefix, rest) = split_subset_prefix(&decoded);

    // If it's already valid UTF-8, still check alias map; otherwise decode as GBK.
    let (text, was_gbk) = match std::str::from_utf8(rest) {
        Ok(s) => (s.to_string(), false),
        Err(_) => (GBK.decode(rest).0.into_owned(), true),
    };

    // Strip optional Founder/GDI `+suffix` (e.g. "仿宋_GB2312+ZBQDNp-1") when checking aliases.
    let base_with_style = text.split_once('+').map_or(text.as_str(), |(b, _)| b);
    let (base, style_suffix) = match base_with_style.split_once(',') {
        Some((b, s)) => (b, Some(s)),
        None => (base_with_style, None),
    };

    if let Some(alias) = map_chinese_font_alias(base) {
        let mut out = Vec::new();
        out.extend_from_slice(prefix);
        out.extend_from_slice(alias.as_bytes());
        if let Some(suf) = style_suffix {
            out.push(b',');
            out.extend_from_slice(suf.as_bytes());
        }
        // Only emit if the normalized name actually differs from the input bytes.
        let encoded = encode_pdf_name_bytes(&out);
        if encoded.as_slice() != raw_name {
            return Some(encoded);
        }
        return None;
    }

    if was_gbk {
        let mut out = Vec::new();
        out.extend_from_slice(prefix);
        out.extend_from_slice(text.as_bytes());
        return Some(encode_pdf_name_bytes(&out));
    }

    None
}

fn contains_font_key(buf: &[u8]) -> bool {
    buf.windows(9)
        .any(|w| w == b"/BaseFont" || w == b"/FontName")
}

/// Normalize `/BaseFont /...` and `/FontName /...` tokens inside a non-stream PDF object slice.
/// Skips PDF literal strings `(...)` and `%` comments so string values are never modified.
pub fn normalize_font_names_in_object(obj_bytes: &[u8]) -> Vec<u8> {
    if !contains_font_key(obj_bytes) {
        return obj_bytes.to_vec();
    }

    let mut out = Vec::with_capacity(obj_bytes.len());
    let mut i = 0;
    while i < obj_bytes.len() {
        let b = obj_bytes[i];
        // Skip PDF comments (`%` until EOL)
        if b == b'%' {
            let start = i;
            while i < obj_bytes.len() && obj_bytes[i] != b'\n' && obj_bytes[i] != b'\r' {
                i += 1;
            }
            out.extend_from_slice(&obj_bytes[start..i]);
            continue;
        }
        // Skip PDF literal strings `(...)` respecting escapes and nested parens
        if b == b'(' {
            let start = i;
            let mut depth = 1usize;
            i += 1;
            while i < obj_bytes.len() && depth > 0 {
                match obj_bytes[i] {
                    b'\\' => i = (i + 2).min(obj_bytes.len()),
                    b'(' => {
                        depth += 1;
                        i += 1;
                    }
                    b')' => {
                        depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            out.extend_from_slice(&obj_bytes[start..i]);
            continue;
        }

        let is_font_key =
            obj_bytes[i..].starts_with(b"/BaseFont") || obj_bytes[i..].starts_with(b"/FontName");
        if is_font_key {
            let after_key = i + 9;
            if after_key < obj_bytes.len()
                && (is_pdf_whitespace(obj_bytes[after_key]) || obj_bytes[after_key] == b'/')
            {
                let mut ws_end = after_key;
                while ws_end < obj_bytes.len() && is_pdf_whitespace(obj_bytes[ws_end]) {
                    ws_end += 1;
                }
                if ws_end < obj_bytes.len() && obj_bytes[ws_end] == b'/' {
                    let name_start = ws_end + 1;
                    let mut name_end = name_start;
                    while name_end < obj_bytes.len()
                        && !is_pdf_whitespace(obj_bytes[name_end])
                        && !is_pdf_delimiter(obj_bytes[name_end])
                    {
                        name_end += 1;
                    }
                    let raw_name = &obj_bytes[name_start..name_end];
                    if let Some(norm) = normalize_font_name(raw_name) {
                        out.extend_from_slice(&obj_bytes[i..name_start]);
                        out.extend_from_slice(&norm);
                        i = name_end;
                        continue;
                    }
                }
            }
        }
        out.push(b);
        i += 1;
    }
    out
}

/// Decode a raw PDF font name for human-readable display in `--info`.
pub fn display_font_name(raw_name: &[u8]) -> String {
    let decoded = decode_pdf_name_bytes(raw_name);
    match std::str::from_utf8(&decoded) {
        Ok(s) => s.to_string(),
        Err(_) => GBK.decode(&decoded).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ascii_and_gbk_and_founder_suffix_aliases() {
        assert_eq!(
            normalize_font_name(b"FangSong_GB2312").as_deref(),
            Some(b"FangSong".as_slice())
        );
        assert_eq!(
            normalize_font_name(b"ABCDEF+KaiTi_GB2312,Bold").as_deref(),
            Some(b"ABCDEF+KaiTi,Bold".as_slice())
        );
        // Already canonical name should return None.
        assert_eq!(normalize_font_name(b"SimSun"), None);
        // GBK-encoded #XX name for 仿宋_GB2312
        let (gbk, _, _) = GBK.encode("仿宋_GB2312");
        let encoded = encode_pdf_name_bytes(&gbk);
        assert_eq!(
            normalize_font_name(&encoded).as_deref(),
            Some(b"FangSong".as_slice())
        );
        // Founder GDI +suffix
        let (gbk2, _, _) = GBK.encode("仿宋_GB2312+ZBQDNp-1");
        let encoded2 = encode_pdf_name_bytes(&gbk2);
        assert_eq!(
            normalize_font_name(&encoded2).as_deref(),
            Some(b"FangSong".as_slice())
        );
    }

    #[test]
    fn normalize_in_object_skips_strings_and_comments() {
        let obj = b"<< /Title (/BaseFont /FangSong_GB2312) % /FontName /KaiTi_GB2312\n /BaseFont /FangSong_GB2312 >>";
        let out = normalize_font_names_in_object(obj);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("/Title (/BaseFont /FangSong_GB2312)"));
        assert!(s.contains("% /FontName /KaiTi_GB2312"));
        assert!(s.ends_with("/BaseFont /FangSong >>"));
    }
}
