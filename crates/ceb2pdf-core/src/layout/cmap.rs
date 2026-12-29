use super::stream::hex_nibble;
use std::collections::HashMap;
use std::ops::RangeInclusive;

#[derive(Debug, Clone, Default)]
pub(super) struct ToUnicodeMap {
    single_ranges: Vec<RangeInclusive<u8>>,
    double_ranges: Vec<RangeInclusive<u16>>,
    one_byte: HashMap<u8, String>,
    two_byte: HashMap<u16, String>,
}

impl ToUnicodeMap {
    pub(super) fn is_empty(&self) -> bool {
        self.one_byte.is_empty() && self.two_byte.is_empty()
    }
    pub(super) fn code_width(&self, first: u8, second: u8, fixed_width: bool) -> usize {
        if self.single_ranges.iter().any(|r| r.contains(&first)) {
            return 1;
        }
        let code = u16::from_be_bytes([first, second]);
        if fixed_width
            || self.double_ranges.iter().any(|r| r.contains(&code))
            || self.two_byte.contains_key(&code)
        {
            return 2;
        }
        // Without a declared width, preserve ASCII and explicitly mapped single bytes.
        if first.is_ascii() || self.one_byte.contains_key(&first) {
            1
        } else {
            2
        }
    }
    pub(super) fn get_two(&self, b0: u8, b1: u8) -> Option<&str> {
        self.two_byte
            .get(&u16::from_be_bytes([b0, b1]))
            .map(String::as_str)
    }
    pub(super) fn get_one(&self, b0: u8) -> Option<&str> {
        self.one_byte.get(&b0).map(String::as_str)
    }
    fn insert_code(&mut self, len: usize, code: u32, val: String) {
        if len == 2 {
            self.two_byte.insert(code as u16, val);
        } else if len == 1 {
            self.one_byte.insert(code as u8, val);
        }
    }
}

fn parse_hex_bytes(tok: &str) -> Option<Vec<u8>> {
    let s = tok.trim().strip_prefix('<')?.strip_suffix('>')?;
    let hex: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    if hex.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len().div_ceil(2));
    let mut i = 0;
    while i < hex.len() {
        let hi = hex_nibble(hex[i]);
        let lo = if i + 1 < hex.len() {
            hex_nibble(hex[i + 1])
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn bytes_to_unicode(b: &[u8]) -> Option<String> {
    if b.len() >= 2 && b.len().is_multiple_of(2) {
        let u16s: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    } else if b.len() == 1 {
        Some((b[0] as char).to_string())
    } else {
        None
    }
}

fn extract_hex_tokens(s: &str) -> Vec<String> {
    let mut toks = Vec::new();
    let mut cur = s;
    while let Some(st) = cur.find('<') {
        if let Some(en) = cur[st..].find('>') {
            toks.push(cur[st..st + en + 1].to_string());
            cur = &cur[st + en + 1..];
        } else {
            break;
        }
    }
    toks
}

fn parse_codespaces(text: &str, map: &mut ToUnicodeMap) {
    for section in text.split("begincodespacerange").skip(1) {
        let Some((body, _)) = section.split_once("endcodespacerange") else {
            continue;
        };
        let tokens = extract_hex_tokens(body);
        for [lo, hi] in tokens.as_chunks::<2>().0 {
            let (Some(lo), Some(hi)) = (parse_hex_bytes(lo), parse_hex_bytes(hi)) else {
                continue;
            };
            match (lo.as_slice(), hi.as_slice()) {
                ([a], [b]) => map.single_ranges.push(*a..=*b),
                ([a, b], [c, d]) => map
                    .double_ranges
                    .push(u16::from_be_bytes([*a, *b])..=u16::from_be_bytes([*c, *d])),
                _ => {}
            }
        }
    }
}

/// Parse a PDF `/ToUnicode` CMap stream (`beginbfchar` and multi-line `beginbfrange` sections).
pub(super) fn parse_tounicode_cmap(data: &[u8]) -> ToUnicodeMap {
    let mut map = ToUnicodeMap::default();
    let text = String::from_utf8_lossy(data);

    parse_codespaces(&text, &mut map);
    // beginbfchar ... endbfchar
    let mut rest: &str = &text;
    while let Some(st) = rest.find("beginbfchar") {
        let after = &rest[st + "beginbfchar".len()..];
        let Some(en) = after.find("endbfchar") else {
            break;
        };
        let toks = extract_hex_tokens(&after[..en]);
        for pair in toks.as_chunks::<2>().0 {
            if let (Some(src), Some(dst_b)) = (parse_hex_bytes(&pair[0]), parse_hex_bytes(&pair[1]))
                && src.len() <= 2
                && let Some(s) = bytes_to_unicode(&dst_b)
            {
                let code = src.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
                map.insert_code(src.len(), code, s);
            }
        }
        rest = &after[en + "endbfchar".len()..];
    }

    // beginbfrange ... endbfrange (tokenized across newlines to support multi-line `[...]` arrays)
    let mut rest: &str = &text;
    while let Some(st) = rest.find("beginbfrange") {
        let after = &rest[st + "beginbfrange".len()..];
        let Some(en) = after.find("endbfrange") else {
            break;
        };
        let body = &after[..en];
        let mut cursor = body;
        while let Some(lo_start) = cursor.find('<') {
            let Some(lo_end) = cursor[lo_start..].find('>') else {
                break;
            };
            let lo_tok = &cursor[lo_start..lo_start + lo_end + 1];
            cursor = &cursor[lo_start + lo_end + 1..];
            let Some(hi_start) = cursor.find('<') else {
                break;
            };
            let Some(hi_end) = cursor[hi_start..].find('>') else {
                break;
            };
            let hi_tok = &cursor[hi_start..hi_start + hi_end + 1];
            cursor = &cursor[hi_start + hi_end + 1..];
            let trimmed = cursor.trim_start();
            let consumed_ws = cursor.len() - trimmed.len();
            cursor = &cursor[consumed_ws..];

            let (Some(lo_b), Some(hi_b)) = (parse_hex_bytes(lo_tok), parse_hex_bytes(hi_tok))
            else {
                continue;
            };
            if lo_b.len() != hi_b.len() || lo_b.len() > 2 {
                continue;
            }
            let lo = lo_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
            let hi = hi_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);

            if cursor.starts_with('[') {
                let Some(arr_end) = cursor.find(']') else {
                    break;
                };
                let val_toks = extract_hex_tokens(&cursor[1..arr_end]);
                for (offset, vtok) in val_toks.iter().enumerate() {
                    let code = lo + offset as u32;
                    if code > hi {
                        break;
                    }
                    if let Some(dst_b) = parse_hex_bytes(vtok)
                        && let Some(s) = bytes_to_unicode(&dst_b)
                    {
                        map.insert_code(lo_b.len(), code, s);
                    }
                }
                cursor = &cursor[arr_end + 1..];
            } else if let Some(d_start) = cursor.find('<')
                && let Some(d_end) = cursor[d_start..].find('>')
            {
                let dst_tok = &cursor[d_start..d_start + d_end + 1];
                cursor = &cursor[d_start + d_end + 1..];
                if let Some(dst_b) = parse_hex_bytes(dst_tok)
                    && hi >= lo
                    && hi - lo <= 4096
                {
                    let base_cp = if dst_b.len() == 2 {
                        Some(u16::from_be_bytes([dst_b[0], dst_b[1]]) as u32)
                    } else if dst_b.len() == 4 {
                        let s = bytes_to_unicode(&dst_b).unwrap_or_default();
                        s.chars().next().map(|c| c as u32)
                    } else {
                        None
                    };
                    if let Some(base_u) = base_cp {
                        for code in lo..=hi {
                            if let Some(ch) = char::from_u32(base_u + (code - lo)) {
                                map.insert_code(lo_b.len(), code, ch.to_string());
                            }
                        }
                    }
                }
            }
        }
        rest = &after[en + "endbfrange".len()..];
    }

    map
}
