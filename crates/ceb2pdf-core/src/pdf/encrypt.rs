use anyhow::{Context, Result, bail};
use encoding_rs::GBK;

use super::parser::{
    extract_balanced_dict, extract_int_value, extract_name_value, find_key_value, parse_uint,
    read_pdf_hex_string_bytes, read_pdf_literal_string_bytes, write_pdf_hex_string,
};
use crate::fonts::is_pdf_whitespace;
use crate::pdf_crypto::{
    PdfCipherKind, StandardEncryptDict, StandardSecurityHandler, security_ceb_password_hash,
};

pub(super) fn verify_security_ceb_password(enc_dict: &[u8], password: Option<&str>) -> Result<()> {
    let u_val = extract_pdf_string_value(enc_dict, b"/U")
        .map(|b| trim_trailing_nul(&b))
        .unwrap_or_default();
    let o_val = extract_pdf_string_value(enc_dict, b"/O")
        .map(|b| trim_trailing_nul(&b))
        .unwrap_or_default();

    if u_val.is_empty() && o_val.is_empty() {
        return Ok(());
    }

    let Some(pwd) = password.filter(|s| !s.is_empty()) else {
        return Err(crate::PasswordError::Required(
            "该 CEB 文件受口令保护（SECURITY_CEB），请通过 -p/--password 或界面口令框提供打开口令"
                .to_string(),
        )
        .into());
    };

    let mut cands = vec![pwd.as_bytes().to_vec()];
    if !pwd.is_ascii() {
        let gbk_b = GBK.encode(pwd).0.into_owned();
        if gbk_b != pwd.as_bytes() {
            cands.push(gbk_b);
        }
    }

    for cand in cands {
        let hashed = security_ceb_password_hash(&cand);
        let hb = hashed.as_bytes();
        if (!u_val.is_empty() && u_val == hb) || (!o_val.is_empty() && o_val == hb) {
            return Ok(());
        }
    }

    Err(
        crate::PasswordError::Incorrect("口令错误：无法解锁该 SECURITY_CEB 文档".to_string())
            .into(),
    )
}

fn trim_trailing_nul(bytes: &[u8]) -> Vec<u8> {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == 0 || is_pdf_whitespace(bytes[end - 1])) {
        end -= 1;
    }
    bytes[..end].to_vec()
}

fn parse_signed_int(buf: &[u8]) -> Option<(i32, usize)> {
    let mut p = 0;
    let neg = if buf.get(p) == Some(&b'-') {
        p += 1;
        true
    } else if buf.get(p) == Some(&b'+') {
        p += 1;
        false
    } else {
        false
    };
    let (mag, consumed) = parse_uint(&buf[p..])?;
    let val = if neg {
        (mag as i64).wrapping_neg()
    } else {
        mag as i64
    };
    Some((val as i32, p + consumed))
}

fn extract_signed_int_value(buf: &[u8], key: &[u8]) -> Option<i32> {
    let pos = find_key_value(buf, key)?;
    parse_signed_int(&buf[pos..]).map(|(v, _)| v)
}

fn extract_bool_value(buf: &[u8], key: &[u8]) -> Option<bool> {
    let pos = find_key_value(buf, key)?;
    if buf[pos..].starts_with(b"true") {
        Some(true)
    } else if buf[pos..].starts_with(b"false") {
        Some(false)
    } else {
        None
    }
}

fn extract_pdf_string_value(buf: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let pos = find_key_value(buf, key)?;
    match buf.get(pos)? {
        b'(' => Some(read_pdf_literal_string_bytes(buf, pos).0),
        b'<' if buf.get(pos + 1) != Some(&b'<') => Some(read_pdf_hex_string_bytes(buf, pos).0),
        _ => None,
    }
}

pub(super) fn extract_trailer_id0(trailer_dict: &[u8]) -> Option<Vec<u8>> {
    let pos = find_key_value(trailer_dict, b"/ID")?;
    if trailer_dict.get(pos) != Some(&b'[') {
        return None;
    }
    let mut p = pos + 1;
    while p < trailer_dict.len() && is_pdf_whitespace(trailer_dict[p]) {
        p += 1;
    }
    match trailer_dict.get(p)? {
        b'(' => Some(read_pdf_literal_string_bytes(trailer_dict, p).0),
        b'<' if trailer_dict.get(p + 1) != Some(&b'<') => {
            Some(read_pdf_hex_string_bytes(trailer_dict, p).0)
        }
        _ => None,
    }
}

fn resolve_v4_cipher(enc_dict: &[u8], filter_name: Option<&str>) -> PdfCipherKind {
    match filter_name {
        None | Some("Identity") => PdfCipherKind::Identity,
        Some(cf_name) => {
            let cf_dict = find_key_value(enc_dict, b"/CF")
                .and_then(|p| extract_balanced_dict(&enc_dict[p..]));
            let target_key = format!("/{cf_name}");
            let sub_dict = cf_dict
                .as_ref()
                .and_then(|d| find_key_value(d, target_key.as_bytes()).map(|p| (d, p)))
                .and_then(|(d, p)| extract_balanced_dict(&d[p..]));
            match sub_dict
                .as_deref()
                .and_then(|d| extract_name_value(d, b"/CFM"))
                .as_deref()
            {
                Some("AESV2") => PdfCipherKind::Aes128,
                Some("AESV3") => PdfCipherKind::Aes256,
                Some("V2") => PdfCipherKind::Rc4,
                Some("None") => PdfCipherKind::Identity,
                _ => PdfCipherKind::Rc4,
            }
        }
    }
}

pub(super) fn parse_standard_encrypt_dict(
    enc_dict: &[u8],
    id0: Vec<u8>,
) -> Result<StandardEncryptDict> {
    let v = extract_int_value(enc_dict, b"/V").unwrap_or(0) as u32;
    let r = extract_int_value(enc_dict, b"/R").unwrap_or(2) as u32;
    let key_bits = extract_int_value(enc_dict, b"/Length").unwrap_or(if v == 5 {
        256
    } else if v == 1 {
        40
    } else {
        128
    });
    let p = extract_signed_int_value(enc_dict, b"/P").unwrap_or(0);
    let o = extract_pdf_string_value(enc_dict, b"/O")
        .context("Missing /O in PDF /Encrypt dictionary")?;
    let u = extract_pdf_string_value(enc_dict, b"/U")
        .context("Missing /U in PDF /Encrypt dictionary")?;
    let oe = extract_pdf_string_value(enc_dict, b"/OE");
    let ue = extract_pdf_string_value(enc_dict, b"/UE");
    let encrypt_metadata = extract_bool_value(enc_dict, b"/EncryptMetadata").unwrap_or(true);

    let (stm_cipher, str_cipher) = match v {
        1 | 2 => (PdfCipherKind::Rc4, PdfCipherKind::Rc4),
        4 => {
            let stmf = extract_name_value(enc_dict, b"/StmF");
            let strf = extract_name_value(enc_dict, b"/StrF");
            (
                resolve_v4_cipher(enc_dict, stmf.as_deref()),
                resolve_v4_cipher(enc_dict, strf.as_deref()),
            )
        }
        5 => {
            let stmf = extract_name_value(enc_dict, b"/StmF");
            let strf = extract_name_value(enc_dict, b"/StrF");
            (
                if stmf.is_some() {
                    resolve_v4_cipher(enc_dict, stmf.as_deref())
                } else {
                    PdfCipherKind::Aes256
                },
                if strf.is_some() {
                    resolve_v4_cipher(enc_dict, strf.as_deref())
                } else {
                    PdfCipherKind::Aes256
                },
            )
        }
        other => bail!("Unsupported PDF Standard encryption /V {}", other),
    };

    Ok(StandardEncryptDict {
        v,
        r,
        key_bits,
        p,
        o,
        u,
        oe,
        ue,
        id0,
        stm_cipher,
        str_cipher,
        encrypt_metadata,
    })
}

/// Decrypt all literal `(...)` and hex `<...>` PDF strings inside a non-stream object slice,
/// re-emitting them as `<HEX>`. Leaves `<< >>`, names, numbers, and comments intact.
pub(super) fn decrypt_strings_in_pdf_slice(
    src: &[u8],
    obj_num: u32,
    gen_num: u16,
    handler: &StandardSecurityHandler,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len() + 16);
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        match b {
            b'%' => {
                let s = i;
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
                out.extend_from_slice(&src[s..i]);
            }
            b'(' => {
                let (raw, next) = read_pdf_literal_string_bytes(src, i);
                let dec = handler.decrypt_string(obj_num, gen_num, &raw)?;
                write_pdf_hex_string(&mut out, &dec);
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                out.extend_from_slice(b"<<");
                i += 2;
            }
            b'>' if i + 1 < src.len() && src[i + 1] == b'>' => {
                out.extend_from_slice(b">>");
                i += 2;
            }
            b'<' => {
                let (raw, next) = read_pdf_hex_string_bytes(src, i);
                let dec = handler.decrypt_string(obj_num, gen_num, &raw)?;
                write_pdf_hex_string(&mut out, &dec);
                i = next;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(out)
}
