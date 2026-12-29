use anyhow::{Context, Result, bail};
use encoding_rs::{BIG5, GBK};

pub const CEB_MAGIC: &[u8; 11] = b"Founder CEB";

pub const SEC_DOCUMENT: u8 = 1;
pub const SEC_OUTER_KEY: u8 = 3;
pub const SEC_CONTENT_KEY: u8 = 4;
pub const SEC_CONTENT_ALG: u8 = 5;
pub const SEC_METADATA: u8 = 7;
pub const SEC_CATALOG: u8 = 8;
pub const SEC_LINKS: u8 = 9;
pub const SEC_DRM_RIGHTS: u8 = 10;
pub const SEC_DOC_INFO_V3: u8 = 16;
pub const SEC_PLUGIN: u8 = 255;

#[derive(Debug, Clone)]
pub struct CebSection {
    pub section_type: u8,
    pub sub_id: [u8; 8],
    pub offset: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Default)]
pub struct CebMetadata {
    pub fields: Vec<String>,
    pub flag: u32,
}

#[derive(Debug, Clone)]
pub struct CebFile<'a> {
    pub raw: &'a [u8],
    pub version_major: u8,
    pub version_minor: u8,
    pub sections: Vec<CebSection>,
}

impl<'a> CebFile<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self> {
        if raw.len() < 22 {
            bail!("File too small to be a CEB document ({} bytes)", raw.len());
        }
        if &raw[0..11] != CEB_MAGIC {
            bail!(
                "Invalid CEB header magic (expected {:?}, got {:?})",
                CEB_MAGIC,
                &raw[0..11]
            );
        }

        let (version_major, version_minor) = if raw[11] == 0 && raw[12] == 0 && raw[13] == 0 {
            (raw[14], raw[15])
        } else {
            let ver_str = std::str::from_utf8(&raw[12..16]).unwrap_or("2.00");
            let mut parts = ver_str.split('.');
            let mut maj: u8 = parts
                .next()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(2);
            let min: u8 = parts
                .next()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            if maj >= 3 {
                maj = 2;
            }
            (maj, min)
        };

        let entry_count = u16::from_le_bytes(raw[20..22].try_into().unwrap()) as usize;

        let table_end = 22usize
            .checked_add(entry_count * 17)
            .context("CEB index table overflow")?;
        if table_end > raw.len() {
            bail!(
                "CEB index table truncated: need {} bytes, file is {} bytes",
                table_end,
                raw.len()
            );
        }

        let mut sections = Vec::with_capacity(entry_count);
        for i in 0..entry_count {
            let base = 22 + i * 17;
            let section_type = raw[base];
            let mut sub_id = [0u8; 8];
            sub_id.copy_from_slice(&raw[base + 1..base + 9]);
            let offset = u32::from_le_bytes(raw[base + 9..base + 13].try_into().unwrap());
            let size = u32::from_le_bytes(raw[base + 13..base + 17].try_into().unwrap());

            if section_type == 0 && size == 0 {
                continue;
            }
            let end = (offset as usize)
                .checked_add(size as usize)
                .context("CEB section offset overflow")?;
            if end > raw.len() {
                bail!(
                    "CEB section type {} (offset=0x{:x}, size=0x{:x}) exceeds file size 0x{:x}",
                    section_type,
                    offset,
                    size,
                    raw.len()
                );
            }
            sections.push(CebSection {
                section_type,
                sub_id,
                offset,
                size,
            });
        }

        Ok(Self {
            raw,
            version_major,
            version_minor,
            sections,
        })
    }

    pub fn find_section(&self, section_type: u8) -> Option<&CebSection> {
        self.sections
            .iter()
            .find(|s| s.section_type == section_type)
    }

    pub fn section_bytes(&self, section_type: u8) -> Option<&'a [u8]> {
        let sec = self.find_section(section_type)?;
        let start = sec.offset as usize;
        let end = start.checked_add(sec.size as usize)?;
        self.raw.get(start..end)
    }

    pub fn plugin_sections(&self) -> impl Iterator<Item = (&CebSection, &'a [u8])> {
        self.sections
            .iter()
            .filter(|s| s.section_type == SEC_PLUGIN)
            .filter_map(|s| {
                let start = s.offset as usize;
                let end = start.checked_add(s.size as usize)?;
                Some((s, self.raw.get(start..end)?))
            })
    }

    /// Matches CCEBFileEngine::IsDRM (CEBFileEngine.dll sub_100028B0):
    /// Non-DRM public CEB files contain Section 4 and Section 5;
    /// DRM-protected commercial e-books omit Section 4/5 and use Section 10 (Apabi Rights).
    pub fn has_drm_rights(&self) -> bool {
        let has_s4 = self.find_section(SEC_CONTENT_KEY).is_some();
        let has_s5 = self.find_section(SEC_CONTENT_ALG).is_some();
        let has_s10 = self.find_section(SEC_DRM_RIGHTS).is_some();
        has_s10 && (!has_s4 || !has_s5)
    }

    pub fn detect_charset(&self) -> u16 {
        if let Some(buf) = self.section_bytes(SEC_DOC_INFO_V3)
            && buf.len() >= 70
        {
            return u16::from_le_bytes(buf[68..70].try_into().unwrap());
        }
        0 // GBK default
    }

    /// Parse optional Section 7 metadata (7x256-byte C strings + u32 flag).
    pub fn parse_metadata(&self) -> Option<CebMetadata> {
        let buf = self.section_bytes(SEC_METADATA)?;
        if buf.len() < 0x704 {
            return None;
        }
        let codepage = self.detect_charset();
        let flag = u32::from_le_bytes(buf[768..772].try_into().unwrap());
        let offsets = [0usize, 256, 512, 772, 1028, 1284, 1540];
        let mut fields = Vec::with_capacity(offsets.len());
        for off in offsets {
            fields.push(decode_c_string(&buf[off..off + 256], codepage));
        }
        Some(CebMetadata { fields, flag })
    }
}

pub fn decode_c_string(slice: &[u8], charset: u16) -> String {
    match charset {
        3 => {
            let u16s: Vec<u16> = slice
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .take_while(|&w| w != 0)
                .collect();
            String::from_utf16_lossy(&u16s)
        }
        2 => {
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            BIG5.decode(&slice[..end]).0.into_owned()
        }
        _ => {
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            GBK.decode(&slice[..end]).0.into_owned()
        }
    }
}

pub fn section_type_name(st: u8) -> &'static str {
    match st {
        SEC_DOCUMENT => "DocumentBody (PDF)",
        2 => "Thumbnail/Auxiliary",
        SEC_OUTER_KEY => "OuterStreamKey",
        SEC_CONTENT_KEY => "ContentCipherKey",
        SEC_CONTENT_ALG => "ContentCipherAlg",
        SEC_METADATA => "Metadata",
        SEC_CATALOG => "Catalog/TOC",
        SEC_LINKS => "Links",
        SEC_DRM_RIGHTS => "DRMRights (Unsupported)",
        12 => "ExtendedSecurity",
        14 => "MultimediaLinks",
        15 => "Annotations",
        SEC_DOC_INFO_V3 => "DocInfoV3",
        SEC_PLUGIN => "PluginData",
        _ => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_short_bad_magic_and_truncated_table() {
        assert!(CebFile::parse(b"short").is_err());
        assert!(CebFile::parse(&[0u8; 32]).is_err());

        let mut hdr = Vec::new();
        hdr.extend_from_slice(CEB_MAGIC);
        hdr.extend_from_slice(b" 2.00"); // 5 bytes
        hdr.extend_from_slice(&0u32.to_le_bytes()); // index table size
        hdr.extend_from_slice(&10u16.to_le_bytes()); // 10 entries > file len
        assert!(CebFile::parse(&hdr).is_err());
    }

    #[test]
    fn parse_valid_minimal_ceb_and_bounds_check() {
        let mut raw = Vec::new();
        raw.extend_from_slice(CEB_MAGIC);
        raw.extend_from_slice(&[0, 0, 0, 3, 1]); // binary version 3.1
        raw.extend_from_slice(&17u32.to_le_bytes());
        raw.extend_from_slice(&1u16.to_le_bytes());
        let payload = b"%PDF-1.4\n";
        raw.push(SEC_DOCUMENT);
        raw.extend_from_slice(&[0u8; 8]);
        raw.extend_from_slice(&((22 + 17) as u32).to_le_bytes());
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(payload);

        let ceb = CebFile::parse(&raw).unwrap();
        assert_eq!((ceb.version_major, ceb.version_minor), (3, 1));
        assert_eq!(ceb.section_bytes(SEC_DOCUMENT), Some(payload.as_slice()));
        assert!(!ceb.has_drm_rights());
        assert_eq!(ceb.plugin_sections().count(), 0);
    }

    #[test]
    fn decode_c_string_charsets() {
        let (gbk, _, _) = GBK.encode("公文");
        let mut buf = gbk.into_owned();
        buf.extend_from_slice(&[0, b'X']);
        assert_eq!(decode_c_string(&buf, 0), "公文");

        let mut u16_buf = Vec::new();
        for u in "中文".encode_utf16() {
            u16_buf.extend_from_slice(&u.to_le_bytes());
        }
        u16_buf.extend_from_slice(&[0, 0, 0x41, 0]);
        assert_eq!(decode_c_string(&u16_buf, 3), "中文");
    }
}
