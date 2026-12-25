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
    pub index_table_size: u32,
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

        let index_table_size = u32::from_le_bytes(raw[16..20].try_into().unwrap());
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
            index_table_size,
            sections,
        })
    }

    pub fn find_section(&self, section_type: u8) -> Option<&CebSection> {
        self.sections.iter().find(|s| s.section_type == section_type)
    }

    pub fn section_bytes(&self, section_type: u8) -> Option<&'a [u8]> {
        let sec = self.find_section(section_type)?;
        let start = sec.offset as usize;
        let end = start + sec.size as usize;
        Some(&self.raw[start..end])
    }

    pub fn plugin_sections(&self) -> Vec<(&CebSection, &'a [u8])> {
        self.sections
            .iter()
            .filter(|s| s.section_type == SEC_PLUGIN)
            .map(|s| {
                let start = s.offset as usize;
                let end = start + s.size as usize;
                (s, &self.raw[start..end])
            })
            .collect()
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
        if let Some(buf) = self.section_bytes(SEC_DOC_INFO_V3) {
            if buf.len() >= 70 {
                return u16::from_le_bytes(buf[68..70].try_into().unwrap());
            }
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
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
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
