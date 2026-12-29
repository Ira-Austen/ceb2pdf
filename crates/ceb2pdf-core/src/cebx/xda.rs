use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

use anyhow::{Context, Result, bail};

use super::crypto::CebxDecryptor;
use crate::zlib_util::{DEFAULT_MAX_STREAM_BYTES, read_zlib_bounded};

pub const XDA_MAGIC: &[u8; 4] = b"@XDA";

const MAX_ZIP_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const MAX_XDA_NAMES_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RawXdaBlock {
    pub filters: Vec<u8>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CebxArchive {
    pub physical_model: String,
    pub files: HashMap<String, Vec<u8>>,
    lower_index: HashMap<String, String>,
    pub encrypted_blocks: HashMap<String, RawXdaBlock>,
}

impl CebxArchive {
    fn new(
        physical_model: String,
        files: HashMap<String, Vec<u8>>,
        encrypted_blocks: HashMap<String, RawXdaBlock>,
    ) -> Self {
        let lower_index = files
            .keys()
            .map(|k| (k.to_ascii_lowercase(), k.clone()))
            .collect();
        Self {
            physical_model,
            files,
            lower_index,
            encrypted_blocks,
        }
    }

    fn insert_file(&mut self, key: String, val: Vec<u8>) {
        self.lower_index
            .insert(key.to_ascii_lowercase(), key.clone());
        self.files.insert(key, val);
    }

    pub fn get(&self, path: &str) -> Option<&[u8]> {
        let norm = normalize_cebx_path(path);
        if let Some(v) = self.files.get(&norm) {
            return Some(v.as_slice());
        }
        let lower = norm.to_ascii_lowercase();
        let real_key = self.lower_index.get(&lower)?;
        self.files.get(real_key).map(Vec::as_slice)
    }

    pub fn entry_count(&self) -> usize {
        self.files.len() + self.encrypted_blocks.len()
    }

    pub fn is_plaintext_metadata_entry(path: &str, security_path: Option<&str>) -> bool {
        let norm = normalize_cebx_path(path);
        let lower = norm.to_ascii_lowercase();
        if lower == "/__main.xml"
            || lower.starts_with("/__ecsenv/")
            || lower.ends_with(".bsg")
            || lower == "/security.xml"
            || lower.ends_with("/security.xml")
            || lower.ends_with("securitydescription.xml")
        {
            return true;
        }
        if let Some(sp) = security_path {
            let sp_norm = normalize_cebx_path(sp).to_ascii_lowercase();
            if lower == sp_norm {
                return true;
            }
        }
        false
    }

    pub fn decrypt_single_entry(
        &mut self,
        path: &str,
        page_num: Option<u32>,
        decryptor: &CebxDecryptor,
        security_path: Option<&str>,
    ) -> Result<()> {
        let norm = normalize_cebx_path(path);
        let norm_lower = norm.to_ascii_lowercase();

        let enc_key = if self.encrypted_blocks.contains_key(&norm) {
            Some(norm.clone())
        } else {
            self.encrypted_blocks
                .keys()
                .find(|k| k.to_ascii_lowercase() == norm_lower)
                .cloned()
        };

        if let Some(k) = enc_key {
            let block = self.encrypted_blocks.remove(&k).unwrap();
            let decoded = decode_xda_filters(
                &k,
                &block.filters,
                &block.payload,
                Some((decryptor, page_num)),
            )?;
            self.insert_file(k, decoded);
            return Ok(());
        }

        if self.physical_model == "ZIP" && !Self::is_plaintext_metadata_entry(&norm, security_path)
        {
            let file_key = if self.files.contains_key(&norm) {
                Some(norm)
            } else {
                self.lower_index.get(&norm_lower).cloned()
            };
            if let Some(k) = file_key
                && let Some(ct) = self.files.get(&k)
            {
                let pt = decryptor.decrypt_stream(&k, page_num, ct)?;
                self.insert_file(k, pt);
            }
        }

        Ok(())
    }

    pub fn decrypt_all_entries(
        &mut self,
        decryptor: &CebxDecryptor,
        security_path: Option<&str>,
        page_map: &HashMap<String, u32>,
        already_decrypted: &HashSet<String>,
    ) -> Result<()> {
        let enc_blocks = std::mem::take(&mut self.encrypted_blocks);
        for (name, block) in enc_blocks {
            let page_num = infer_page_num(&name, page_map);
            let decoded = decode_xda_filters(
                &name,
                &block.filters,
                &block.payload,
                Some((decryptor, page_num)),
            )?;
            self.insert_file(name, decoded);
        }

        if self.physical_model == "ZIP" {
            let already_lower: HashSet<String> = already_decrypted
                .iter()
                .map(|s| normalize_cebx_path(s).to_ascii_lowercase())
                .collect();
            let keys: Vec<String> = self.files.keys().cloned().collect();
            for k in keys {
                let kl = k.to_ascii_lowercase();
                if already_lower.contains(&kl)
                    || Self::is_plaintext_metadata_entry(&k, security_path)
                {
                    continue;
                }
                let page_num = infer_page_num(&k, page_map);
                if let Some(ct) = self.files.get(&k) {
                    let pt = decryptor.decrypt_stream(&k, page_num, ct)?;
                    self.insert_file(k, pt);
                }
            }
        }

        Ok(())
    }
}

fn infer_page_num(path: &str, page_map: &HashMap<String, u32>) -> Option<u32> {
    let norm = normalize_cebx_path(path);
    let lower = norm.to_ascii_lowercase();
    if let Some(&pn) = page_map.get(&lower) {
        return Some(pn);
    }
    if let Some((parent, _)) = lower.rsplit_once('/')
        && let Some(&pn) = page_map.get(parent)
    {
        return Some(pn);
    }
    for seg in lower.split('/') {
        if let Some(rest) = seg.strip_prefix("page_") {
            let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_len > 0
                && let Ok(n) = rest[..digits_len].parse::<u32>()
            {
                return Some(n);
            }
        }
    }
    None
}

fn decode_xda_filters(
    name: &str,
    filters: &[u8],
    payload: &[u8],
    decrypt_ctx: Option<(&CebxDecryptor, Option<u32>)>,
) -> Result<Vec<u8>> {
    let mut data: Cow<'_, [u8]> = Cow::Borrowed(payload);
    for &f in filters.iter().rev() {
        match f {
            0x01 => {}
            0x02 => {
                let buf = read_zlib_bounded(&data, DEFAULT_MAX_STREAM_BYTES)
                    .with_context(|| format!("Failed to zlib-decompress CEBX entry {}", name))?;
                data = Cow::Owned(buf);
            }
            0x80 => {
                let Some((decryptor, page_num)) = decrypt_ctx else {
                    bail!(
                        "CEBX XDA entry {} is encrypted (filter=0x80) and requires decryption",
                        name
                    );
                };
                data = Cow::Owned(decryptor.decrypt_stream(name, page_num, &data)?);
            }
            other => bail!(
                "Unsupported CEBX XDA block filter (type=0x{:02x}) for {}",
                other,
                name
            ),
        }
    }
    Ok(data.into_owned())
}

pub fn is_xda(raw: &[u8]) -> bool {
    raw.len() >= 26 && &raw[0..4] == XDA_MAGIC
}

pub fn is_cebx_zip(raw: &[u8]) -> bool {
    if raw.len() < 4 || &raw[0..4] != b"PK\x03\x04" {
        return false;
    }
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(raw)) else {
        return false;
    };
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index_raw(i) {
            let name = normalize_cebx_path(entry.name());
            if name.eq_ignore_ascii_case("/__main.xml") {
                return true;
            }
        }
    }
    false
}

pub fn normalize_cebx_path(path: &str) -> String {
    let s = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn resolve_cebx_path(base_file: &str, rel: &str) -> String {
    let rel_norm = rel.replace('\\', "/");
    if rel_norm.starts_with('/') {
        return normalize_cebx_path(&rel_norm);
    }
    let base_norm = normalize_cebx_path(base_file);
    let parent = match base_norm.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &base_norm[..idx],
    };
    if parent == "/" {
        normalize_cebx_path(&format!("/{}", rel_norm))
    } else {
        normalize_cebx_path(&format!("{}/{}", parent, rel_norm))
    }
}

pub fn parse_archive(raw: &[u8]) -> Result<CebxArchive> {
    if is_xda(raw) {
        parse_xda_archive(raw)
    } else if raw.len() >= 4 && &raw[0..4] == b"PK\x03\x04" {
        parse_zip_archive(raw)
    } else {
        bail!("Unsupported CEBX container format (expected @XDA or ZIP)")
    }
}

fn parse_xda_archive(raw: &[u8]) -> Result<CebxArchive> {
    if raw.len() < 0x1A {
        bail!("CEBX @XDA file too small ({} bytes)", raw.len());
    }
    let cen_off = u32::from_le_bytes(raw[0x16..0x1A].try_into().unwrap()) as usize;
    if cen_off.checked_add(37).is_none_or(|end| end > raw.len()) {
        bail!(
            "CEBX @XDA central entry offset 0x{:x} out of bounds",
            cen_off
        );
    }
    if &raw[cen_off..cen_off + 4] != b"C.En" {
        bail!(
            "Invalid CEBX @XDA C.En signature at 0x{:x}: {:?}",
            cen_off,
            &raw[cen_off..cen_off + 4]
        );
    }

    let cbs_off = u32::from_le_bytes(raw[cen_off + 8..cen_off + 12].try_into().unwrap()) as usize;
    let len1 = u32::from_le_bytes(raw[cen_off + 33..cen_off + 37].try_into().unwrap()) as usize;
    let z1_start = cen_off + 37;
    let z1_end = z1_start
        .checked_add(len1)
        .context("CEBX @XDA entry table overflow")?;
    if z1_end > raw.len() {
        bail!("CEBX @XDA entry table exceeds file size");
    }

    let names_raw = read_zlib_bounded(&raw[z1_start..z1_end], MAX_XDA_NAMES_BYTES)
        .context("Failed to decompress CEBX @XDA entry names table")?;

    if names_raw.len() < 4 {
        bail!("CEBX @XDA entry names table truncated");
    }
    let count = u32::from_le_bytes(names_raw[0..4].try_into().unwrap()) as usize;
    let max_possible = (names_raw.len() - 4) / 17;
    if count > max_possible {
        bail!(
            "CEBX @XDA entry count {} exceeds table bounds (max {})",
            count,
            max_possible
        );
    }
    let mut pos = 4usize;
    let mut names = Vec::with_capacity(count);
    for i in 0..count {
        if pos + 16 > names_raw.len() {
            bail!("CEBX @XDA entry record {} truncated", i);
        }
        pos += 16; // id (4B) + reserved (12B)
        let nul = names_raw[pos..]
            .iter()
            .position(|&b| b == 0)
            .with_context(|| format!("CEBX @XDA entry {} missing NUL terminator", i))?;
        let name = String::from_utf8_lossy(&names_raw[pos..pos + nul]).into_owned();
        names.push(normalize_cebx_path(&name));
        pos += nul + 1;
    }

    if cbs_off.checked_add(4).is_none_or(|end| end > raw.len()) {
        bail!("CEBX @XDA C.BS offset 0x{:x} out of bounds", cbs_off);
    }
    if &raw[cbs_off..cbs_off + 4] != b"C.BS" {
        bail!(
            "Invalid CEBX @XDA C.BS signature at 0x{:x}: {:?}",
            cbs_off,
            &raw[cbs_off..cbs_off + 4]
        );
    }

    let mut off = cbs_off + 4;
    let mut files = HashMap::with_capacity(count);
    let mut encrypted_blocks = HashMap::new();
    for name in names {
        if off + 6 > raw.len() {
            bail!(
                "CEBX @XDA block header truncated at 0x{:x} for {}",
                off,
                name
            );
        }
        let _flag = raw[off];
        let blen = u32::from_le_bytes(raw[off + 1..off + 5].try_into().unwrap()) as usize;
        let mut pos = off + 5;
        let mut filters = Vec::new();
        let mut found_term = false;
        while pos < raw.len() && filters.len() <= 8 {
            let b = raw[pos];
            pos += 1;
            if b == 0xFF {
                found_term = true;
                break;
            }
            filters.push(b);
        }
        if !found_term {
            bail!(
                "Invalid CEBX @XDA block filter list (missing 0xFF terminator) at 0x{:x} for {}",
                off,
                name
            );
        }
        let payload_start = pos;
        let payload_end = payload_start
            .checked_add(blen)
            .context("CEBX @XDA block length overflow")?;
        if payload_end > raw.len() {
            bail!(
                "CEBX @XDA block payload truncated for {} (need {}..{}, file {})",
                name,
                payload_start,
                payload_end,
                raw.len()
            );
        }
        let payload = &raw[payload_start..payload_end];
        if filters.contains(&0x80) {
            encrypted_blocks.insert(
                name,
                RawXdaBlock {
                    filters,
                    payload: payload.to_vec(),
                },
            );
        } else {
            let decoded = decode_xda_filters(&name, &filters, payload, None)?;
            files.insert(name, decoded);
        }
        off = payload_end;
    }

    Ok(CebxArchive::new("XDA".to_string(), files, encrypted_blocks))
}

fn parse_zip_archive(raw: &[u8]) -> Result<CebxArchive> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(raw)).context("Failed to open ZIP-based CEBX archive")?;
    let mut files = HashMap::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = normalize_cebx_path(entry.name());
        let cap = (entry.size() as usize).min(MAX_ZIP_ENTRY_BYTES);
        let mut buf = Vec::with_capacity(cap.min(1024 * 1024));
        entry
            .take((MAX_ZIP_ENTRY_BYTES as u64) + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("Failed to read ZIP CEBX entry {}", name))?;
        if buf.len() > MAX_ZIP_ENTRY_BYTES {
            bail!(
                "ZIP CEBX entry {} exceeds max allowed size ({} bytes)",
                name,
                MAX_ZIP_ENTRY_BYTES
            );
        }
        files.insert(name, buf);
    }
    if !files.contains_key("/__main.xml")
        && !files.keys().any(|k| k.eq_ignore_ascii_case("/__main.xml"))
    {
        bail!("ZIP archive does not contain /__main.xml (not a CEBX package)");
    }
    Ok(CebxArchive::new("ZIP".to_string(), files, HashMap::new()))
}

#[cfg(test)]
pub(crate) fn build_test_xda_filtered(entries: &[(&str, &[u8], &[u8])]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let mut names_raw = Vec::new();
    names_raw.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (idx, (name, _, _)) in entries.iter().enumerate() {
        names_raw.extend_from_slice(&((idx + 1) as u32).to_le_bytes());
        names_raw.extend_from_slice(&[0u8; 12]);
        names_raw.extend_from_slice(name.as_bytes());
        names_raw.push(0);
    }
    let mut z1_enc = ZlibEncoder::new(Vec::new(), Compression::default());
    z1_enc.write_all(&names_raw).unwrap();
    let z1 = z1_enc.finish().unwrap();

    let cen_off = 0x1Au32;
    let cbs_off = cen_off + 37 + z1.len() as u32;
    let mut out = vec![0u8; 0x1A];
    out[0..4].copy_from_slice(XDA_MAGIC);
    out[0x16..0x1A].copy_from_slice(&cen_off.to_le_bytes());

    out.extend_from_slice(b"C.En");
    out.extend_from_slice(&(cbs_off - cen_off).to_le_bytes());
    out.extend_from_slice(&cbs_off.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(3);
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&(z1.len() as u32).to_le_bytes());
    out.extend_from_slice(&z1);

    out.extend_from_slice(b"C.BS");
    for (_, filters, payload) in entries {
        out.push(0);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(filters);
        out.push(0xFF);
        out.extend_from_slice(payload);
    }
    out
}

#[cfg(test)]
pub(crate) fn build_test_xda(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let compressed: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(name, data)| {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            (*name, enc.finish().unwrap())
        })
        .collect();
    let refs: Vec<(&str, &[u8], &[u8])> = compressed
        .iter()
        .map(|(name, zd)| (*name, [2u8].as_slice(), zd.as_slice()))
        .collect();
    build_test_xda_filtered(&refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xda_roundtrip_and_path_resolution() {
        let main_xml = b"<?xml version=\"1.0\"?><__main/>";
        let doc_xml = b"<Document/>";
        let xda = build_test_xda(&[("/__main.xml", main_xml), ("/Doc_1/Document.xml", doc_xml)]);
        assert!(is_xda(&xda));
        let arc = parse_archive(&xda).unwrap();
        assert_eq!(arc.physical_model, "XDA");
        assert_eq!(arc.get("/__main.xml").unwrap(), main_xml);
        assert_eq!(arc.get("doc_1/document.xml").unwrap(), doc_xml);
        assert_eq!(
            resolve_cebx_path("/Doc_1/Page_1/Content.xml", "PageRes_1.xml"),
            "/Doc_1/Page_1/PageRes_1.xml"
        );
        assert_eq!(
            resolve_cebx_path("/Doc_1/Page_1/PageRes_1.xml", "../Res/1.jpg"),
            "/Doc_1/Res/1.jpg"
        );
        assert_eq!(
            resolve_cebx_path("/Doc_1/Page_1/Content.xml", "/Doc_1/PublicRes.xml"),
            "/Doc_1/PublicRes.xml"
        );
    }

    #[test]
    fn xda_rejects_inflated_entry_count() {
        let mut names = Vec::new();
        names.extend_from_slice(&u32::MAX.to_le_bytes());
        let zd = crate::zlib_util::zlib_compress(&names).unwrap();
        let xda = build_test_xda_filtered(&[]);
        // Replace z1 with inflated entry count payload
        let mut bad = xda[..0x1A].to_vec();
        let cen_off = 0x1Au32;
        let cbs_off = cen_off + 37 + zd.len() as u32;
        bad[0x16..0x1A].copy_from_slice(&cen_off.to_le_bytes());
        bad.extend_from_slice(b"C.En");
        bad.extend_from_slice(&(cbs_off - cen_off).to_le_bytes());
        bad.extend_from_slice(&cbs_off.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.push(3);
        bad.extend_from_slice(&[0u8; 16]);
        bad.extend_from_slice(&(zd.len() as u32).to_le_bytes());
        bad.extend_from_slice(&zd);
        bad.extend_from_slice(b"C.BS");
        assert!(parse_archive(&bad).is_err());
    }

    #[test]
    fn zip_cebx_roundtrip() {
        use std::io::Write;
        let mut cur = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("__main.xml", opts).unwrap();
            zw.write_all(b"<__main Version=\"1.1\"/>").unwrap();
            zw.start_file("Doc_1/Document.xml", opts).unwrap();
            zw.write_all(b"<Document/>").unwrap();
            zw.finish().unwrap();
        }
        let raw = cur.into_inner();
        assert!(is_cebx_zip(&raw));
        let arc = parse_archive(&raw).unwrap();
        assert_eq!(arc.physical_model, "ZIP");
        assert_eq!(
            arc.get("/__main.xml").unwrap(),
            b"<__main Version=\"1.1\"/>"
        );
    }
}
