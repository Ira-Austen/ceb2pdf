//! Pure-Rust CEBX `<LocalSecurity>` password-protected decryption handler.
//!
//! Matches Apabi Reader 4.0 `XEKrnl.dll` behavior:
//! - Passwords are encoded as UTF-16LE bytes (no BOM, no NUL terminator).
//! - `pad_password_64` copies up to 64 bytes of password UTF-16LE bytes and
//!   cyclically appends the 16-byte `<DocID>` to reach 64 bytes.
//! - `pwd_key = MD5(padded_64_bytes)`.
//! - `<AdminPassword>` = `Base64(SHA-256(admin_pwd_key))`.
//! - `<UserPassword>` =
//!   - CEBX v1.0 (`0x0100`): `Base64(SHA-256(user_pwd_key))`
//!   - CEBX v1.1+: `Base64(SHA-256(user_pwd_key || canonical_rights_object_utf16le))`
//! - `<ECK>` = `"Base64(ECK_admin)|Base64(ECK_user)"`, decrypted with
//!   AES-128-CTR (`key = pwd_key`, `iv = 0`) to recover secret `R`.
//! - `H_ctx`:
//!   - CEBX v1.0: `MD5(canonical_rights_object_utf16le)`
//!   - CEBX v1.1+: `MD5(admin_pwd_str_utf8 || user_pwd_str_utf8 || canonical_rights_object_utf16le)`
//! - Master content key `CK = MD5(H_ctx || R)`.
//! - Segment key (`SegmentMethod = "Standard"`):
//!   `Digest(Base64(CK) || decimal_ascii(SegID))` truncated/zero-padded to 16 bytes.
//! - Stream IV prefix: CEBX v1.2+ (`version_code >= 0x0102`) prepends a 16-byte IV
//!   to each encrypted stream; v1.0/v1.1 use all-zero IV.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, Result, bail};

use crate::cebx::xda::normalize_cebx_path;
use crate::cebx::xml::XmlNode;
use crate::crypto::zeroize_bytes;
use crate::pdf_crypto::{Aes, aes_128_ctr_crypt, base64_decode, base64_encode, md5, sha1, sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CebxDigestMethod {
    Md5,
    Sha1,
    Sha256,
}

impl CebxDigestMethod {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "" | "SHA-256" | "SHA256" => Ok(Self::Sha256),
            "SHA-1" | "SHA1" => Ok(Self::Sha1),
            "MD5" => Ok(Self::Md5),
            other => bail!("Unsupported CEBX <DigestMethod>: {}", other),
        }
    }

    pub fn digest_to_16(self, data: &[u8]) -> [u8; 16] {
        let mut out = [0u8; 16];
        match self {
            Self::Md5 => out = md5(data),
            Self::Sha1 => {
                let d = sha1(data);
                out.copy_from_slice(&d[..16]);
            }
            Self::Sha256 => {
                let d = sha256(data);
                out.copy_from_slice(&d[..16]);
            }
        }
        out
    }

    #[cfg(test)]
    pub fn as_xml_str(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CebxCipherMode {
    Aes128Ctr,
    Aes128Cbc,
}

impl CebxCipherMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "" | "AES-128-CTR" | "AES" | "AES128" | "AES-CTR" => Ok(Self::Aes128Ctr),
            "AES-128-CBC" | "AES-CBC" => Ok(Self::Aes128Cbc),
            other => bail!("Unsupported CEBX <EncryptMethod>: {}", other),
        }
    }

    #[cfg(test)]
    pub fn as_xml_str(self) -> &'static str {
        match self {
            Self::Aes128Ctr => "AES-128-CTR",
            Self::Aes128Cbc => "AES-128-CBC",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CebxSegmentRule {
    pub seg_id: u32,
    pub page_ranges: Vec<(u32, u32)>,
    pub components_lower: Vec<String>,
    pub encrypt_method: Option<CebxCipherMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CebxAccessRole {
    Admin,
    User,
}

#[derive(Debug, Clone)]
pub struct CebxLocalSecurity {
    pub doc_id: [u8; 16],
    pub version_code: u16,
    pub digest_method: CebxDigestMethod,
    pub encrypt_method: CebxCipherMode,
    pub pwd_method: String,
    pub ck_encrypt_method: String,
    pub admin_password_hash: Option<String>,
    pub user_password_hash: Option<String>,
    pub eck: String,
    pub rights_object_utf16le: Vec<u8>,
    pub segment_method: Option<String>,
    pub segments: Vec<CebxSegmentRule>,
}

pub struct CebxDecryptor {
    pub role: CebxAccessRole,
    pub content_key: [u8; 16],
    master_aes: Box<Aes>,
    seg_cache: HashMap<u32, ([u8; 16], Box<Aes>)>,
    pub version_code: u16,
    pub digest_method: CebxDigestMethod,
    pub encrypt_method: CebxCipherMode,
    pub segment_method: Option<String>,
    pub segments: Vec<CebxSegmentRule>,
}

impl fmt::Debug for CebxDecryptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CebxDecryptor")
            .field("role", &self.role)
            .field("content_key", &"<redacted>")
            .field("version_code", &self.version_code)
            .field("digest_method", &self.digest_method)
            .field("encrypt_method", &self.encrypt_method)
            .finish()
    }
}

impl Drop for CebxDecryptor {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.content_key);
        for (k, _) in self.seg_cache.values_mut() {
            zeroize_bytes(k);
        }
    }
}

/// Encode a UTF-8 string as UTF-16LE bytes (no BOM, no NUL terminator).
pub fn utf16le_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Parse a 32-hex-character `<DocID>` (ignoring ASCII whitespace and `'-'`) into 16 bytes.
pub fn parse_doc_id_hex(hex_str: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = hex_str
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'-')
        .collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        let hi = hex_nibble(hex[i * 2])?;
        let lo = hex_nibble(hex[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Exact canonical serialization of `<RightsObject>` matching `XEKrnl.dll` `101112C0` + `102AA430`:
/// `<Tagattr1="val1"attr2="val2">text_or_children</Tag>` (NO spaces before or between attributes,
/// attributes sorted lexicographically by name), encoded as UTF-16LE without BOM or NUL.
pub fn canonicalize_rights_object_utf16le(node: &XmlNode) -> Vec<u8> {
    let mut out = String::new();
    canonicalize_node(node, &mut out);
    utf16le_bytes(&out)
}

fn canonicalize_node(node: &XmlNode, out: &mut String) {
    out.push('<');
    out.push_str(&node.name);
    let mut attrs: Vec<(&str, &str)> = node
        .attrs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    attrs.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in attrs {
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(v);
        out.push('"');
    }
    out.push('>');
    if !node.text.is_empty() {
        out.push_str(&node.text);
    } else {
        for ch in &node.children {
            canonicalize_node(ch, out);
        }
    }
    out.push_str("</");
    out.push_str(&node.name);
    out.push('>');
}

/// Pad UTF-16LE password bytes to 64 bytes by cyclically repeating the 16-byte `<DocID>`.
pub fn pad_password_64(pwd_utf16le: &[u8], doc_id: &[u8; 16]) -> [u8; 64] {
    let mut out = [0u8; 64];
    let copy_len = pwd_utf16le.len().min(64);
    out[..copy_len].copy_from_slice(&pwd_utf16le[..copy_len]);
    for i in copy_len..64 {
        out[i] = doc_id[(i - copy_len) % 16];
    }
    out
}

/// Derive the 16-byte password key `MD5(pad_password_64(utf16le(password), doc_id))`.
pub fn derive_pwd_key(password: &str, doc_id: &[u8; 16]) -> [u8; 16] {
    let pwd_bytes = utf16le_bytes(password);
    md5(&pad_password_64(&pwd_bytes, doc_id))
}

fn parse_page_ranges(s: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for part in s.split([',', ';']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                let (lo, hi) = if start <= end {
                    (start, end)
                } else {
                    (end, start)
                };
                out.push((lo, hi));
            }
        } else if let Ok(n) = p.parse::<u32>() {
            out.push((n, n));
        }
    }
    out
}

impl CebxLocalSecurity {
    pub fn parse(
        sec_xml: &XmlNode,
        doc_id_hex: Option<&str>,
        version_major: u8,
        version_minor: u8,
    ) -> Result<Self> {
        let local = sec_xml
            .child("LocalSecurity")
            .context("CEBX security XML is missing <LocalSecurity>")?;

        let doc_id = doc_id_hex.and_then(parse_doc_id_hex).unwrap_or([0u8; 16]);
        let version_code = ((version_major as u16) << 8) | (version_minor as u16);

        let digest_method = CebxDigestMethod::parse(
            sec_xml
                .child("DigestMethod")
                .map(|n| n.text.as_str())
                .unwrap_or(""),
        )?;
        let encrypt_method = CebxCipherMode::parse(
            sec_xml
                .child("EncryptMethod")
                .map(|n| n.text.as_str())
                .unwrap_or(""),
        )?;

        let pwd_method = local
            .child("PwdMethod")
            .map(|n| n.text.trim().to_string())
            .unwrap_or_else(|| "Standard".to_string());
        let ck_encrypt_method = local
            .child("CKEncryptMethod")
            .map(|n| n.text.trim().to_string())
            .unwrap_or_else(|| "Standard".to_string());
        let admin_password_hash = local
            .child("AdminPassword")
            .map(|n| n.text.trim().to_string())
            .filter(|s| !s.is_empty());
        let user_password_hash = local
            .child("UserPassword")
            .map(|n| n.text.trim().to_string())
            .filter(|s| !s.is_empty());
        let eck = local
            .child("ECK")
            .map(|n| n.text.trim().to_string())
            .unwrap_or_default();
        let rights_object_utf16le = local
            .child("RightsObject")
            .map(canonicalize_rights_object_utf16le)
            .unwrap_or_default();

        let mut segment_method = None;
        let mut segments = Vec::new();
        if let Some(seg_desc) = sec_xml.child("SegmentDescription") {
            segment_method = seg_desc
                .child("SegmentMethod")
                .map(|n| n.text.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(table) = seg_desc.child("SegmentTable") {
                for seg in table.children_named("Segment") {
                    let seg_id = seg
                        .attr("SegID")
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .unwrap_or(0);
                    let page_ranges = seg
                        .attr("PageRange")
                        .map(parse_page_ranges)
                        .unwrap_or_default();
                    let seg_cipher = match seg.attr("EncryptMethod") {
                        Some(m) if !m.trim().is_empty() => Some(CebxCipherMode::parse(m)?),
                        _ => None,
                    };
                    let mut components_lower = Vec::new();
                    for comp in seg.children_named("Component") {
                        let t = comp.text.trim();
                        if !t.is_empty() {
                            components_lower.push(normalize_cebx_path(t).to_ascii_lowercase());
                        }
                    }
                    segments.push(CebxSegmentRule {
                        seg_id,
                        page_ranges,
                        components_lower,
                        encrypt_method: seg_cipher,
                    });
                }
            }
        }

        Ok(Self {
            doc_id,
            version_code,
            digest_method,
            encrypt_method,
            pwd_method,
            ck_encrypt_method,
            admin_password_hash,
            user_password_hash,
            eck,
            rights_object_utf16le,
            segment_method,
            segments,
        })
    }

    pub fn unlock(&self, password: Option<&str>) -> Result<CebxDecryptor> {
        if !self.pwd_method.is_empty() && !self.pwd_method.eq_ignore_ascii_case("Standard") {
            bail!("Unsupported CEBX <PwdMethod>: {}", self.pwd_method);
        }
        if !self.ck_encrypt_method.is_empty()
            && !self.ck_encrypt_method.eq_ignore_ascii_case("Standard")
        {
            bail!(
                "Unsupported CEBX <CKEncryptMethod>: {}",
                self.ck_encrypt_method
            );
        }

        let cand = match password {
            Some(p) if !p.is_empty() => p,
            _ => "",
        };
        let pwd_key = derive_pwd_key(cand, &self.doc_id);

        let role = if let Some(ref ah) = self.admin_password_hash {
            if base64_encode(&sha256(&pwd_key)) == ah.trim() {
                Some(CebxAccessRole::Admin)
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            let uh = self.user_password_hash.as_deref()?;
            let hash = if self.version_code == 0x0100 {
                sha256(&pwd_key)
            } else {
                let mut buf = Vec::with_capacity(16 + self.rights_object_utf16le.len());
                buf.extend_from_slice(&pwd_key);
                buf.extend_from_slice(&self.rights_object_utf16le);
                sha256(&buf)
            };
            if base64_encode(&hash) == uh.trim() {
                Some(CebxAccessRole::User)
            } else {
                None
            }
        });

        let Some(role) = role else {
            if password.is_none_or(str::is_empty) {
                return Err(crate::PasswordError::Required(
                    "该 CEBX 文档受口令保护（CEBX_LOCAL_SECURITY），请通过 -p/--password 或界面口令框提供打开口令"
                        .to_string(),
                )
                .into());
            }
            return Err(crate::PasswordError::Incorrect(
                "口令错误：无法解锁该 CEBX 口令保护文档（CEBX_LOCAL_SECURITY）".to_string(),
            )
            .into());
        };

        let eck_b64 = match self.eck.split_once('|') {
            Some((admin_part, user_part)) => match role {
                CebxAccessRole::Admin => admin_part.trim(),
                CebxAccessRole::User => user_part.trim(),
            },
            None => self.eck.trim(),
        };
        if eck_b64.is_empty() {
            bail!("CEBX <ECK> is missing key material for {:?}", role);
        }
        let eck_raw = base64_decode(eck_b64).context("Failed to Base64-decode CEBX <ECK>")?;
        let r = aes_128_ctr_crypt(&pwd_key, [0u8; 16], &eck_raw)
            .context("Failed to decrypt CEBX <ECK>")?;

        let h_ctx = if self.version_code == 0x0100 {
            md5(&self.rights_object_utf16le)
        } else {
            let admin_str = self.admin_password_hash.as_deref().unwrap_or("");
            let user_str = self.user_password_hash.as_deref().unwrap_or("");
            let mut buf = Vec::with_capacity(
                admin_str.len() + user_str.len() + self.rights_object_utf16le.len(),
            );
            buf.extend_from_slice(admin_str.as_bytes());
            buf.extend_from_slice(user_str.as_bytes());
            buf.extend_from_slice(&self.rights_object_utf16le);
            md5(&buf)
        };

        let mut ck_input = Vec::with_capacity(16 + r.len());
        ck_input.extend_from_slice(&h_ctx);
        ck_input.extend_from_slice(&r);
        let content_key = md5(&ck_input);
        let content_key_b64 = base64_encode(&content_key);
        let master_aes = Box::new(Aes::new(&content_key)?);

        let mut seg_cache = HashMap::with_capacity(self.segments.len());
        let standard_seg = self
            .segment_method
            .as_deref()
            .is_none_or(|m| m.is_empty() || m.eq_ignore_ascii_case("Standard"));
        if standard_seg {
            for seg in &self.segments {
                if let std::collections::hash_map::Entry::Vacant(e) = seg_cache.entry(seg.seg_id) {
                    let mut buf = format!("{}{}", content_key_b64, seg.seg_id).into_bytes();
                    let seg_key = self.digest_method.digest_to_16(&buf);
                    zeroize_bytes(&mut buf);
                    let seg_aes = Box::new(Aes::new(&seg_key)?);
                    e.insert((seg_key, seg_aes));
                }
            }
        }
        let mut ck_b64_bytes = content_key_b64.into_bytes();
        zeroize_bytes(&mut ck_b64_bytes);

        Ok(CebxDecryptor {
            role,
            content_key,
            master_aes,
            seg_cache,
            version_code: self.version_code,
            digest_method: self.digest_method,
            encrypt_method: self.encrypt_method,
            segment_method: self.segment_method.clone(),
            segments: self.segments.clone(),
        })
    }
}

impl CebxDecryptor {
    fn entry_key_aes_cipher(
        &self,
        path: &str,
        page_num: Option<u32>,
    ) -> ([u8; 16], &Aes, CebxCipherMode) {
        let standard_seg = self
            .segment_method
            .as_deref()
            .is_none_or(|m| m.is_empty() || m.eq_ignore_ascii_case("Standard"));

        if standard_seg && !self.segments.is_empty() {
            let norm_path = normalize_cebx_path(path);
            let norm_lower = norm_path.to_ascii_lowercase();
            for seg in &self.segments {
                let comp_match = seg.components_lower.iter().any(|cl| {
                    if *cl == norm_lower {
                        return true;
                    }
                    let cl_trimmed = cl.trim_end_matches('/');
                    norm_lower
                        .strip_prefix(cl_trimmed)
                        .is_some_and(|rest| rest.starts_with('/'))
                });
                let page_match = page_num
                    .is_some_and(|pn| seg.page_ranges.iter().any(|&(lo, hi)| pn >= lo && pn <= hi));
                if (comp_match || page_match)
                    && let Some((seg_key, seg_aes)) = self.seg_cache.get(&seg.seg_id)
                {
                    let cipher = seg.encrypt_method.unwrap_or(self.encrypt_method);
                    return (*seg_key, seg_aes.as_ref(), cipher);
                }
            }
        }

        (
            self.content_key,
            self.master_aes.as_ref(),
            self.encrypt_method,
        )
    }

    pub fn key_and_cipher_for_entry(
        &self,
        path: &str,
        page_num: Option<u32>,
    ) -> ([u8; 16], CebxCipherMode) {
        let (k, _, c) = self.entry_key_aes_cipher(path, page_num);
        (k, c)
    }

    pub fn decrypt_stream(
        &self,
        path: &str,
        page_num: Option<u32>,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let (_key, aes, cipher) = self.entry_key_aes_cipher(path, page_num);
        let (iv, ct) = if self.version_code >= 0x0102 {
            if data.len() < 16 {
                bail!(
                    "Encrypted CEBX v1.2+ stream {} too short ({} bytes, expected 16-byte IV prefix)",
                    path,
                    data.len()
                );
            }
            let iv: [u8; 16] = data[..16].try_into().unwrap();
            (iv, &data[16..])
        } else {
            ([0u8; 16], data)
        };

        match cipher {
            CebxCipherMode::Aes128Ctr => Ok(aes.ctr_crypt(iv, ct)),
            CebxCipherMode::Aes128Cbc => {
                if ct.is_empty() {
                    return Ok(Vec::new());
                }
                aes.cbc_decrypt_pkcs7(iv, ct)
                    .with_context(|| format!("AES-128-CBC decryption failed for {}", path))
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn encrypt_stream_with_key(
    key: &[u8; 16],
    cipher: CebxCipherMode,
    version_code: u16,
    iv_opt: Option<[u8; 16]>,
    plain: &[u8],
) -> Vec<u8> {
    use crate::pdf_crypto::aes_cbc_encrypt_nopad;

    let has_iv_prefix = version_code >= 0x0102;
    let iv = if has_iv_prefix {
        iv_opt.unwrap_or([0xA5; 16])
    } else {
        [0u8; 16]
    };
    let ct = match cipher {
        CebxCipherMode::Aes128Ctr => aes_128_ctr_crypt(key, iv, plain).unwrap(),
        CebxCipherMode::Aes128Cbc => {
            let pad = 16 - (plain.len() % 16);
            let mut padded = Vec::with_capacity(plain.len() + pad);
            padded.extend_from_slice(plain);
            padded.resize(plain.len() + pad, pad as u8);
            aes_cbc_encrypt_nopad(key, iv, &padded).unwrap()
        }
    };
    if has_iv_prefix {
        let mut out = Vec::with_capacity(16 + ct.len());
        out.extend_from_slice(&iv);
        out.extend_from_slice(&ct);
        out
    } else {
        ct
    }
}

#[cfg(test)]
pub(crate) struct TestSecuritySpec<'a> {
    pub(crate) doc_id_hex: &'a str,
    pub(crate) version_major: u8,
    pub(crate) version_minor: u8,
    pub(crate) digest_method: CebxDigestMethod,
    pub(crate) encrypt_method: CebxCipherMode,
    pub(crate) admin_pwd: &'a str,
    pub(crate) user_pwd: &'a str,
    pub(crate) rights_xml: &'a str,
    pub(crate) segment_desc_xml: &'a str,
    pub(crate) secret_r: &'a [u8; 32],
}

#[cfg(test)]
pub(crate) fn build_test_local_security_xml(spec: &TestSecuritySpec<'_>) -> (Vec<u8>, [u8; 16]) {
    let TestSecuritySpec {
        doc_id_hex,
        version_major,
        version_minor,
        digest_method,
        encrypt_method,
        admin_pwd,
        user_pwd,
        rights_xml,
        segment_desc_xml,
        secret_r,
    } = *spec;
    let doc_id = parse_doc_id_hex(doc_id_hex).expect("valid 32-hex test DocID");
    let version_code = ((version_major as u16) << 8) | (version_minor as u16);

    let ro_node = crate::cebx::xml::parse_plain_xml(rights_xml.as_bytes()).unwrap();
    let ro_utf16le = canonicalize_rights_object_utf16le(&ro_node);

    let admin_key = derive_pwd_key(admin_pwd, &doc_id);
    let user_key = derive_pwd_key(user_pwd, &doc_id);

    let admin_hash = base64_encode(&sha256(&admin_key));
    let user_hash = if version_code == 0x0100 {
        base64_encode(&sha256(&user_key))
    } else {
        let mut buf = Vec::with_capacity(16 + ro_utf16le.len());
        buf.extend_from_slice(&user_key);
        buf.extend_from_slice(&ro_utf16le);
        base64_encode(&sha256(&buf))
    };

    let eck_admin = base64_encode(&aes_128_ctr_crypt(&admin_key, [0u8; 16], secret_r).unwrap());
    let eck_user = base64_encode(&aes_128_ctr_crypt(&user_key, [0u8; 16], secret_r).unwrap());

    let h_ctx = if version_code == 0x0100 {
        md5(&ro_utf16le)
    } else {
        let mut buf = Vec::with_capacity(admin_hash.len() + user_hash.len() + ro_utf16le.len());
        buf.extend_from_slice(admin_hash.as_bytes());
        buf.extend_from_slice(user_hash.as_bytes());
        buf.extend_from_slice(&ro_utf16le);
        md5(&buf)
    };
    let mut ck_in = Vec::with_capacity(16 + secret_r.len());
    ck_in.extend_from_slice(&h_ctx);
    ck_in.extend_from_slice(secret_r);
    let ck = md5(&ck_in);

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Security ID="1"><DigestMethod>{}</DigestMethod><EncryptMethod>{}</EncryptMethod><EncryptMode>1</EncryptMode>{}<LocalSecurity><PwdMethod>Standard</PwdMethod><AdminPassword>{}</AdminPassword><UserPassword>{}</UserPassword>{}<CKEncryptMethod>Standard</CKEncryptMethod><ECK>{}|{}</ECK></LocalSecurity></Security>"#,
        digest_method.as_xml_str(),
        encrypt_method.as_xml_str(),
        segment_desc_xml,
        admin_hash,
        user_hash,
        rights_xml,
        eck_admin,
        eck_user,
    );
    (xml.into_bytes(), ck)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cebx::xml::parse_plain_xml;

    #[test]
    fn canonicalize_rights_object_exact_no_spaces_sorted_utf16le() {
        let xml = r#"<RightsObject z="last" a="first">  <Print copy="true" Allow="1">yes</Print> <Copy Value="0"></Copy></RightsObject>"#;
        let node = parse_plain_xml(xml.as_bytes()).unwrap();
        let bytes = canonicalize_rights_object_utf16le(&node);
        let expected_str = r#"<RightsObjecta="first"z="last"><PrintAllow="1"copy="true">yes</Print><CopyValue="0"></Copy></RightsObject>"#;
        assert_eq!(bytes, utf16le_bytes(expected_str));
    }

    #[test]
    fn pad_password_64_repeats_doc_id() {
        let doc_id = *b"\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f";
        let pwd = utf16le_bytes("ab"); // 4 bytes: b'a', 0, b'b', 0
        let padded = pad_password_64(&pwd, &doc_id);
        assert_eq!(&padded[0..4], b"a\x00b\x00");
        assert_eq!(&padded[4..20], &doc_id);
        assert_eq!(&padded[20..36], &doc_id);
        assert_eq!(&padded[36..52], &doc_id);
        assert_eq!(&padded[52..64], &doc_id[..12]);

        // Password longer than 64 bytes truncates to 64
        let long_pwd = utf16le_bytes("0123456789abcdefghijklmnopqrstuvwxyz"); // 72 bytes
        let padded_long = pad_password_64(&long_pwd, &doc_id);
        assert_eq!(&padded_long[..], &long_pwd[..64]);
    }

    #[test]
    fn local_security_v10_v11_v12_unlock_and_segment_keys() {
        let doc_id_hex = "80757E0533352F44B122BC980A8F03AC";
        let secret_r: [u8; 32] = (1u8..=32).collect::<Vec<_>>().try_into().unwrap();
        let rights =
            r#"<RightsObject Version="1.0" Id="RO1"><Perm Type="Print">1</Perm></RightsObject>"#;
        let seg_desc = r#"<SegmentDescription><SegmentMethod>Standard</SegmentMethod><SegmentTable><Segment SegID="1" PageRange="1-2"><Component>Doc_1/PublicRes.xml</Component></Segment><Segment SegID="2" PageRange="3" EncryptMethod="AES-128-CBC"><Component>Doc_1/Special.xml</Component></Segment></SegmentTable></SegmentDescription>"#;

        for (maj, min, digest) in [
            (1u8, 0u8, CebxDigestMethod::Md5),
            (1u8, 1u8, CebxDigestMethod::Sha1),
            (1u8, 2u8, CebxDigestMethod::Sha256),
        ] {
            let (sec_bytes, ck) = build_test_local_security_xml(&TestSecuritySpec {
                doc_id_hex,
                version_major: maj,
                version_minor: min,
                digest_method: digest,
                encrypt_method: CebxCipherMode::Aes128Ctr,
                admin_pwd: "admin密码",
                user_pwd: "user123",
                rights_xml: rights,
                segment_desc_xml: seg_desc,
                secret_r: &secret_r,
            });
            let sec_xml = parse_plain_xml(&sec_bytes).unwrap();
            let ls = CebxLocalSecurity::parse(&sec_xml, Some(doc_id_hex), maj, min).unwrap();

            assert!(ls.unlock(None).is_err());
            assert!(ls.unlock(Some("wrong")).is_err());

            let dec_admin = ls.unlock(Some("admin密码")).unwrap();
            assert_eq!(dec_admin.role, CebxAccessRole::Admin);
            assert_eq!(dec_admin.content_key, ck);

            let dec_user = ls.unlock(Some("user123")).unwrap();
            assert_eq!(dec_user.role, CebxAccessRole::User);
            assert_eq!(dec_user.content_key, ck);

            // Unsegmented entry uses master CK
            let (k_def, m_def) = dec_user.key_and_cipher_for_entry("/Doc_1/Document.xml", None);
            assert_eq!(k_def, ck);
            assert_eq!(m_def, CebxCipherMode::Aes128Ctr);

            // Segment 1 by page range & component
            let expected_s1 = digest.digest_to_16(format!("{}1", base64_encode(&ck)).as_bytes());
            let (k_s1_page, _) =
                dec_user.key_and_cipher_for_entry("/Doc_1/Page_2/Content.xml", Some(2));
            let (k_s1_comp, _) = dec_user.key_and_cipher_for_entry("/Doc_1/PublicRes.xml", None);
            assert_eq!(k_s1_page, expected_s1);
            assert_eq!(k_s1_comp, expected_s1);

            // Segment 2 overrides cipher to AES-128-CBC
            let expected_s2 = digest.digest_to_16(format!("{}2", base64_encode(&ck)).as_bytes());
            let (k_s2, m_s2) = dec_user.key_and_cipher_for_entry("/Doc_1/Special.xml", None);
            assert_eq!(k_s2, expected_s2);
            assert_eq!(m_s2, CebxCipherMode::Aes128Cbc);

            // Stream encrypt/decrypt roundtrip
            let plain = b"Sensitive CEBX XML stream payload with arbitrary length!";
            let ver_code = ((maj as u16) << 8) | (min as u16);
            let ct_ctr = encrypt_stream_with_key(
                &k_s1_comp,
                CebxCipherMode::Aes128Ctr,
                ver_code,
                Some([0x33; 16]),
                plain,
            );
            if ver_code >= 0x0102 {
                assert_eq!(ct_ctr.len(), plain.len() + 16);
            } else {
                assert_eq!(ct_ctr.len(), plain.len());
            }
            assert_eq!(
                dec_user
                    .decrypt_stream("/Doc_1/PublicRes.xml", None, &ct_ctr)
                    .unwrap(),
                plain
            );

            let ct_cbc = encrypt_stream_with_key(
                &k_s2,
                CebxCipherMode::Aes128Cbc,
                ver_code,
                Some([0x77; 16]),
                plain,
            );
            assert_eq!(
                dec_user
                    .decrypt_stream("/Doc_1/Special.xml", None, &ct_cbc)
                    .unwrap(),
                plain
            );
        }
    }

    #[test]
    fn empty_user_password_auto_unlocks() {
        let doc_id_hex = "00112233445566778899AABBCCDDEEFF";
        let secret_r = [0x5Au8; 32];
        let rights = r#"<RightsObject><Perm>1</Perm></RightsObject>"#;
        let (sec_bytes, ck) = build_test_local_security_xml(&TestSecuritySpec {
            doc_id_hex,
            version_major: 1,
            version_minor: 1,
            digest_method: CebxDigestMethod::Sha256,
            encrypt_method: CebxCipherMode::Aes128Ctr,
            admin_pwd: "owner-only",
            user_pwd: "",
            rights_xml: rights,
            segment_desc_xml: "",
            secret_r: &secret_r,
        });
        let sec_xml = parse_plain_xml(&sec_bytes).unwrap();
        let ls = CebxLocalSecurity::parse(&sec_xml, Some(doc_id_hex), 1, 1).unwrap();
        let dec = ls.unlock(None).unwrap();
        assert_eq!(dec.role, CebxAccessRole::User);
        assert_eq!(dec.content_key, ck);
        let dec_admin = ls.unlock(Some("owner-only")).unwrap();
        assert_eq!(dec_admin.role, CebxAccessRole::Admin);
        assert_eq!(dec_admin.content_key, ck);
    }
}
