use encoding_rs::GBK;

/// Map common Chinese GBK font names used in Founder CEB files to standard cross-platform PostScript names.
fn map_chinese_font_alias(name: &str) -> Option<&'static str> {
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
        if name_no_slash[i] == b'#' && i + 2 < name_no_slash.len() {
            if let (Some(hi), Some(lo)) = (
                hex_val(name_no_slash[i + 1]),
                hex_val(name_no_slash[i + 2]),
            ) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(name_no_slash[i]);
        i += 1;
    }
    out
}

/// Encode bytes as a valid PDF name token (without leading `/`).
fn encode_pdf_name_bytes(bytes: &[u8]) -> Vec<u8> {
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

/// Normalize a single PDF font name (without leading `/`).
/// Handles optional subset prefix (`ABCDEF+...`), GBK hex names, and standard CJK aliases.
pub fn normalize_font_name(raw_name: &[u8]) -> Option<Vec<u8>> {
    // Only touch names that actually contain `#XX` or non-ASCII bytes.
    if !raw_name.contains(&b'#') && raw_name.iter().all(|&b| b < 0x80) {
        return None;
    }

    let decoded = decode_pdf_name_bytes(raw_name);
    if decoded.iter().all(|&b| b < 0x80) {
        return None;
    }

    // Preserve 6-letter subset prefix (e.g. "ABCDEF+") if present.
    let (prefix, rest) = if decoded.len() > 7
        && decoded[6] == b'+'
        && decoded[..6].iter().all(|b| b.is_ascii_uppercase())
    {
        (&decoded[..7], &decoded[7..])
    } else {
        (&[][..], &decoded[..])
    };

    // If it's already valid UTF-8, still check alias map; otherwise decode as GBK.
    let (text, was_gbk) = match std::str::from_utf8(rest) {
        Ok(s) => (s.to_string(), false),
        Err(_) => (GBK.decode(rest).0.into_owned(), true),
    };

    // Handle optional style suffix like ",Bold" / ",Italic" / ",BoldItalic"
    let (base, style_suffix) = match text.split_once(',') {
        Some((b, s)) => (b, Some(s)),
        None => (text.as_str(), None),
    };

    if let Some(alias) = map_chinese_font_alias(base) {
        let mut out = Vec::new();
        out.extend_from_slice(prefix);
        out.extend_from_slice(alias.as_bytes());
        if let Some(suf) = style_suffix {
            out.push(b',');
            out.extend_from_slice(suf.as_bytes());
        }
        return Some(encode_pdf_name_bytes(&out));
    }

    if was_gbk {
        let mut out = Vec::new();
        out.extend_from_slice(prefix);
        out.extend_from_slice(text.as_bytes());
        return Some(encode_pdf_name_bytes(&out));
    }

    None
}

/// Normalize `/BaseFont /...` and `/FontName /...` tokens inside a non-stream PDF object slice.
pub fn normalize_font_names_in_object(obj_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(obj_bytes.len());
    let mut i = 0;
    while i < obj_bytes.len() {
        let matched_key = if obj_bytes[i..].starts_with(b"/BaseFont") {
            Some(9usize)
        } else if obj_bytes[i..].starts_with(b"/FontName") {
            Some(9usize)
        } else {
            None
        };

        if let Some(klen) = matched_key {
            let after_key = i + klen;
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
        out.push(obj_bytes[i]);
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
