pub mod ceb;
pub mod cebx;
pub mod crypto;
pub mod docx;
pub mod fonts;
pub mod layout;
pub mod output;
pub mod pdf;
pub mod pdf_crypto;
pub mod stamp;
pub mod toc;
pub(crate) mod zlib_util;

use output::{OutputPaths, write_bytes_atomic};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::ceb::{
    CebFile, CebMetadata, CebSection, SEC_CATALOG, SEC_CONTENT_ALG, SEC_CONTENT_KEY, SEC_DOCUMENT,
    SEC_OUTER_KEY,
};
use crate::crypto::{ContentCipher, StreamAlgorithm, decode_section1, unwrap_content_key};
use crate::docx::{DocxOptions, build_docx, export_markdown};
use crate::layout::extract_document_layout;
use crate::pdf::{PdfOptions, PdfStats, inspect_pdf, transform_pdf};
use crate::stamp::{SealStamp, extract_stamps};
use crate::toc::{TocEntry, TocNode, build_toc_tree, parse_toc_section};

/// Typed password error allowing callers to distinguish missing/incorrect passwords
/// from unsupported encryption schemes or corrupted streams without string matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordError {
    Required(String),
    Incorrect(String),
}

impl std::fmt::Display for PasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasswordError::Required(msg) | PasswordError::Incorrect(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PasswordError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Pdf,
    Docx,
    Markdown,
    PdfAndDocx,
    All,
}

#[derive(Debug, Clone)]
pub struct ConvertOptions {
    pub format: OutputFormat,
    pub pdf: PdfOptions,
    pub docx: DocxOptions,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            format: OutputFormat::Pdf,
            pdf: PdfOptions::default(),
            docx: DocxOptions::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConvertResult {
    pub stats: PdfStats,
    pub written_files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    Ceb,
    Cebx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionKind {
    None,
    CebSecurity,
    PdfStandard,
    CebxLocalSecurity,
    Drm,
}

/// Returns `true` when `path` has a `.ceb` or `.cebx` extension (ASCII case-insensitive).
pub fn is_ceb_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx"))
}

#[derive(Debug, Clone)]
pub struct CebInfo {
    pub format: DocumentFormat,
    pub cebx_subset: Option<String>,
    pub version_major: u8,
    pub version_minor: u8,
    pub is_drm: bool,
    pub sections: Vec<CebSection>,
    pub metadata: Option<CebMetadata>,
    pub stream_algorithm: Option<StreamAlgorithm>,
    pub pdf: Option<PdfStats>,
    pub stamps: Vec<SealStamp>,
    pub toc_entries: Vec<TocEntry>,
    pub toc_tree: Vec<TocNode>,
}

impl CebInfo {
    pub fn protection_kind(&self) -> ProtectionKind {
        if self.is_drm {
            return ProtectionKind::Drm;
        }
        match self.pdf.as_ref().and_then(|p| p.encrypt_filter.as_deref()) {
            Some("SECURITY_CEB") => ProtectionKind::CebSecurity,
            Some("Standard") => ProtectionKind::PdfStandard,
            Some("CEBX_LOCAL_SECURITY") => ProtectionKind::CebxLocalSecurity,
            Some("CEBX_DRM") => ProtectionKind::Drm,
            _ => ProtectionKind::None,
        }
    }

    pub fn is_password_protected(&self) -> bool {
        matches!(
            self.protection_kind(),
            ProtectionKind::CebSecurity
                | ProtectionKind::PdfStandard
                | ProtectionKind::CebxLocalSecurity
        )
    }
}

/// Inspect a CEB or CEBX file's container header, sections, cipher mode, stamps, TOC bookmarks, and PDF metadata.
pub fn inspect_bytes(raw: &[u8]) -> Result<CebInfo> {
    if cebx::is_cebx_bytes(raw) {
        return cebx::inspect_cebx(raw);
    }
    let ceb = CebFile::parse(raw)?;
    let is_drm = ceb.has_drm_rights();
    let metadata = ceb.parse_metadata();
    let stamps = extract_stamps(&ceb);

    let toc_entries = ceb
        .section_bytes(SEC_CATALOG)
        .and_then(|s8| parse_toc_section(s8, ceb.detect_charset()).ok())
        .unwrap_or_default();
    let toc_tree = build_toc_tree(&toc_entries);

    let stream_algorithm = if let (Some(s4), Some(s5)) = (
        ceb.section_bytes(SEC_CONTENT_KEY),
        ceb.section_bytes(SEC_CONTENT_ALG),
    ) {
        unwrap_content_key(s4, s5)
            .ok()
            .and_then(|(alg_id, _)| StreamAlgorithm::from_id(alg_id).ok())
    } else {
        None
    };

    let pdf = if let Some(s1) = ceb.section_bytes(SEC_DOCUMENT) {
        let decoded = if let Some(s3) = ceb.section_bytes(SEC_OUTER_KEY) {
            decode_section1(s1, s3).ok()
        } else {
            Some(s1.to_vec())
        };
        decoded.and_then(|buf| inspect_pdf(&buf).ok())
    } else {
        None
    };

    Ok(CebInfo {
        format: DocumentFormat::Ceb,
        cebx_subset: None,
        version_major: ceb.version_major,
        version_minor: ceb.version_minor,
        is_drm,
        sections: ceb.sections,
        metadata,
        stream_algorithm,
        pdf,
        stamps,
        toc_entries,
        toc_tree,
    })
}

/// Convert a non-DRM CEB or CEBX byte buffer into standard PDF bytes (with optional stamps & TOC outlines).
pub fn convert_to_pdf_bytes(
    raw: &[u8],
    opts: &PdfOptions,
) -> Result<(Vec<u8>, PdfStats, Vec<SealStamp>)> {
    if cebx::is_cebx_bytes(raw) {
        let (pdf_bytes, stats) = cebx::convert_cebx_to_pdf_bytes(raw, opts)?;
        return Ok((pdf_bytes, stats, Vec::new()));
    }
    let ceb = CebFile::parse(raw)?;
    if ceb.has_drm_rights() {
        bail!(
            "DRM-protected CEB files (Section 10 / Apabi Rights) are not supported. Only non-DRM public CEB documents can be converted."
        );
    }

    let s1 = ceb
        .section_bytes(SEC_DOCUMENT)
        .context("CEB container is missing Section 1 (DocumentBody)")?;

    let decoded_pdf = if let Some(s3) = ceb.section_bytes(SEC_OUTER_KEY) {
        decode_section1(s1, s3).context("Failed to decode CEB Section 1 outer stream")?
    } else {
        s1.to_vec()
    };

    let cipher = match (
        ceb.section_bytes(SEC_CONTENT_KEY),
        ceb.section_bytes(SEC_CONTENT_ALG),
    ) {
        (Some(s4), Some(s5)) => {
            let (alg_id, key) = unwrap_content_key(s4, s5)
                .context("Failed to unwrap CEB Section 4/5 content key")?;
            Some(ContentCipher::new(alg_id, key)?)
        }
        _ => None,
    };

    let stamps = extract_stamps(&ceb);
    let toc_entries = ceb
        .section_bytes(SEC_CATALOG)
        .and_then(|s8| parse_toc_section(s8, ceb.detect_charset()).ok())
        .unwrap_or_default();
    let toc_tree = build_toc_tree(&toc_entries);

    let (pdf_bytes, stats) =
        transform_pdf(&decoded_pdf, cipher.as_ref(), &stamps, &toc_tree, opts)?;
    Ok((pdf_bytes, stats, stamps))
}

/// Convert a non-DRM CEB byte buffer into editable DOCX bytes.
pub fn convert_to_docx_bytes(
    raw: &[u8],
    pdf_opts: &PdfOptions,
    docx_opts: &DocxOptions,
) -> Result<(Vec<u8>, PdfStats)> {
    let (pdf_bytes, stats, stamps) = convert_to_pdf_bytes(raw, pdf_opts)?;
    let layout = extract_document_layout(&pdf_bytes, &stamps, pdf_opts.embed_stamps)?;
    let docx_bytes = build_docx(&layout, docx_opts)?;
    Ok((docx_bytes, stats))
}

/// Convert a non-DRM CEB byte buffer into Markdown text.
pub fn convert_to_markdown(raw: &[u8], pdf_opts: &PdfOptions) -> Result<(String, PdfStats)> {
    let (pdf_bytes, stats, stamps) = convert_to_pdf_bytes(raw, pdf_opts)?;
    let layout = extract_document_layout(&pdf_bytes, &stamps, pdf_opts.embed_stamps)?;
    Ok((export_markdown(&layout), stats))
}

pub type ConvertedPdf = (Vec<u8>, PdfStats);

/// Inspect and convert a CEB or CEBX buffer in a single parse pass, avoiding redundant
/// RC4 outer-layer decoding, RSA key unwrapping, BMP seal decoding, and TOC parsing.
pub fn inspect_and_convert_to_pdf_bytes(
    raw: &[u8],
    opts: &PdfOptions,
) -> Result<(CebInfo, Option<ConvertedPdf>)> {
    if cebx::is_cebx_bytes(raw) {
        return cebx::inspect_and_convert_cebx_to_pdf_bytes(raw, opts);
    }
    let ceb = CebFile::parse(raw)?;
    let is_drm = ceb.has_drm_rights();
    let metadata = ceb.parse_metadata();
    let stamps = extract_stamps(&ceb);

    let toc_entries = ceb
        .section_bytes(SEC_CATALOG)
        .and_then(|s8| parse_toc_section(s8, ceb.detect_charset()).ok())
        .unwrap_or_default();
    let toc_tree = build_toc_tree(&toc_entries);

    let unwrapped = if let (Some(s4), Some(s5)) = (
        ceb.section_bytes(SEC_CONTENT_KEY),
        ceb.section_bytes(SEC_CONTENT_ALG),
    ) {
        Some(unwrap_content_key(s4, s5))
    } else {
        None
    };

    let stream_algorithm = unwrapped
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|(alg_id, _)| StreamAlgorithm::from_id(*alg_id).ok());

    let decoded_pdf = if let Some(s1) = ceb.section_bytes(SEC_DOCUMENT) {
        if let Some(s3) = ceb.section_bytes(SEC_OUTER_KEY) {
            Some(decode_section1(s1, s3).context("Failed to decode CEB Section 1 outer stream")?)
        } else {
            Some(s1.to_vec())
        }
    } else {
        None
    };

    let pdf_inspect = decoded_pdf.as_deref().and_then(|buf| inspect_pdf(buf).ok());
    let info = CebInfo {
        format: DocumentFormat::Ceb,
        cebx_subset: None,
        version_major: ceb.version_major,
        version_minor: ceb.version_minor,
        is_drm,
        sections: ceb.sections,
        metadata,
        stream_algorithm,
        pdf: pdf_inspect,
        stamps: stamps.clone(),
        toc_entries,
        toc_tree: toc_tree.clone(),
    };

    if is_drm {
        return Ok((info, None));
    }

    let decoded_pdf = decoded_pdf.context("CEB container is missing Section 1 (DocumentBody)")?;
    let cipher = match unwrapped {
        Some(Ok((alg_id, key))) => Some(ContentCipher::new(alg_id, key)?),
        Some(Err(e)) => return Err(e).context("Failed to unwrap CEB Section 4/5 content key"),
        None => None,
    };
    let converted = transform_pdf(&decoded_pdf, cipher.as_ref(), &stamps, &toc_tree, opts)?;
    Ok((info, Some(converted)))
}

/// Convert a `.ceb` file on disk according to `ConvertOptions`.
/// When `output_override` is `Some(path)`:
/// - If `path` is a directory (or multiple formats are requested), outputs are written inside it using the input stem.
/// - Otherwise `path` is used directly for single-format output.
pub fn convert_file_with_options(
    input: &Path,
    output_override: Option<&Path>,
    opts: &ConvertOptions,
) -> Result<ConvertResult> {
    convert_to_paths(
        input,
        OutputPaths::resolve(input, output_override, opts.format),
        opts,
    )
}

/// Convert beside the input or into a directory, including one that doesn't exist yet.
pub fn convert_file_to_directory(
    input: &Path,
    output_dir: Option<&Path>,
    opts: &ConvertOptions,
) -> Result<ConvertResult> {
    convert_to_paths(
        input,
        OutputPaths::in_directory(input, output_dir, opts.format),
        opts,
    )
}

fn convert_to_paths(
    input: &Path,
    paths: OutputPaths,
    opts: &ConvertOptions,
) -> Result<ConvertResult> {
    let raw = fs::read(input).with_context(|| format!("Failed to read {}", input.display()))?;
    // Only PDF decoration is redundant for layout exports. Honor explicit verification.
    let pdf_opts = if paths.pdf.is_some() {
        opts.pdf.clone()
    } else {
        PdfOptions {
            embed_stamps: false,
            embed_toc: false,
            ..opts.pdf.clone()
        }
    };
    let (pdf_bytes, stats, stamps) = convert_to_pdf_bytes(&raw, &pdf_opts)?;

    let mut written_files = Vec::new();
    let mut warnings = Vec::new();
    let mut write_artifact = |path: PathBuf, data: &[u8]| -> Result<()> {
        write_bytes_atomic(&path, data)?;
        written_files.push(path);
        Ok(())
    };

    if let Some(path) = paths.pdf {
        write_artifact(path, &pdf_bytes)?;
    }

    if paths.docx.is_some() || paths.markdown.is_some() {
        let layout = extract_document_layout(&pdf_bytes, &stamps, opts.pdf.embed_stamps)?;
        if let Some(w) = layout.diagnostics.warning.clone() {
            warnings.push(w);
        }
        if let Some(path) = paths.docx {
            let docx_bytes = build_docx(&layout, &opts.docx)?;
            write_artifact(path, &docx_bytes)?;
        }
        if let Some(path) = paths.markdown {
            let md = export_markdown(&layout);
            write_artifact(path, md.as_bytes())?;
        }
    }

    Ok(ConvertResult {
        stats,
        written_files,
        warnings,
    })
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    fn sample_ceb_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("苏州市人民政府令137号（苏州市生活垃圾分类促进办法）.ceb")
    }

    #[test]
    fn sample_ceb_full_pipeline_pdf_stamp_and_docx() {
        let path = sample_ceb_path();
        if !path.exists() {
            return;
        }
        let raw = fs::read(&path).unwrap();
        let info = inspect_bytes(&raw).unwrap();
        assert_eq!((info.version_major, info.version_minor), (2, 50));
        assert!(!info.is_drm);
        assert_eq!(info.stamps.len(), 1);
        assert_eq!(info.stamps[0].page, 1);
        assert_eq!(info.stamps[0].signer.as_deref(), Some("周乃翔"));
        assert_eq!((info.stamps[0].width, info.stamps[0].height), (128, 128));
        assert!((info.stamps[0].rect.left - 343.0).abs() < 0.01);
        assert!((info.stamps[0].rect.top - 530.0).abs() < 0.01);
        assert!((info.stamps[0].rect.right - 451.0).abs() < 0.01);
        assert!((info.stamps[0].rect.bottom - 584.0).abs() < 0.01);

        let opts = PdfOptions {
            normalize_fonts: true,
            verify_streams: true,
            embed_stamps: true,
            embed_toc: true,
            password: None,
        };
        let (pdf_bytes, stats, stamps) = convert_to_pdf_bytes(&raw, &opts).unwrap();
        assert_eq!(stats.page_count, 10);
        assert_eq!(stats.flate_verified, 10);
        assert_eq!(stats.jpeg_verified, 1);
        assert_eq!(stats.stamps_embedded, 1);
        assert_eq!(stats.stamp_placements.len(), 1);
        assert!((stats.stamp_placements[0].pdf_w - 108.0).abs() < 0.01);
        assert!((stats.stamp_placements[0].pdf_h - 54.0).abs() < 0.01);
        assert!(pdf_bytes.starts_with(b"%PDF-1.5\n"));

        // Verify DOCX generation
        let layout = extract_document_layout(&pdf_bytes, &stamps, true).unwrap();
        assert_eq!(layout.pages.len(), 10);
        let md = export_markdown(&layout);
        assert!(md.contains("苏州市生活垃圾分类促进办法"));
        assert!(md.contains("第一条"));
        assert!(md.contains("第三十二条"));

        let docx_bytes = build_docx(&layout, &DocxOptions::default()).unwrap();
        assert!(docx_bytes.starts_with(b"PK\x03\x04"));
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(docx_bytes)).unwrap();
        let mut doc_xml = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/document.xml").unwrap(),
            &mut doc_xml,
        )
        .unwrap();
        assert!(
            doc_xml.contains("<wp:anchor"),
            "electronic seal should be floating anchor"
        );
        assert!(
            doc_xml.contains("<w:pgMar"),
            "page margins should be preserved"
        );
        assert!(
            doc_xml.contains("<w:tab/>"),
            "right-aligned split line should use tab stop"
        );
        assert_eq!(
            doc_xml.matches("<w:br w:type=\"page\"/>").count(),
            1,
            "only intentional cover-to-body page break should be forced"
        );
        let mut settings_xml = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/settings.xml").unwrap(),
            &mut settings_xml,
        )
        .unwrap();
        assert!(
            settings_xml.contains("<w:evenAndOddHeaders/>"),
            "alternating odd/even footers should be enabled"
        );
        let mut footer_odd = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/footer_odd.xml").unwrap(),
            &mut footer_odd,
        )
        .unwrap();
        let mut footer_even = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/footer_even.xml").unwrap(),
            &mut footer_even,
        )
        .unwrap();
        assert!(footer_odd.contains("w:val=\"right\""));
        assert!(footer_even.contains("w:val=\"left\""));
        // Verify cross-page split paragraph (Page 4 -> Page 5) was merged cleanly
        assert!(
            doc_xml.contains("有关行业协会应当组织开展本行业内生活垃圾分类活动。"),
            "cross-page split sentence should be merged"
        );
        assert!(
            layout.char_scale_pct <= 98,
            "expected char_scale_pct <= 98 for sample CEB, got {}",
            layout.char_scale_pct
        );
        assert!(
            doc_xml.contains("<w:w w:val="),
            "horizontal char scaling <w:w> should be emitted in runs"
        );
        let mut styles_xml = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/styles.xml").unwrap(),
            &mut styles_xml,
        )
        .unwrap();
        assert!(styles_xml.contains("<w:widowControl w:val=\"0\"/>"));
        assert!(styles_xml.contains("<w:overflowPunct/>"));
        assert!(styles_xml.contains("<w:autoSpaceDE w:val=\"0\"/>"));
        assert!(styles_xml.contains("<w:autoSpaceDN w:val=\"0\"/>"));
        assert!(styles_xml.contains("<w:snapToGrid w:val=\"0\"/>"));
        // Verify trailing colophon (版记) is anchored flush to the bottom margin inside <w:tbl>
        assert!(
            doc_xml.contains("w:tblpYSpec=\"bottom\""),
            "colophon should anchor to bottom"
        );
        assert!(
            doc_xml.contains("w:vertAnchor=\"margin\""),
            "colophon vertAnchor should be margin"
        );
        assert!(
            doc_xml.contains("w:tblpXSpec=\"center\""),
            "colophon should center horizontally"
        );
        let tbl_start = doc_xml.find("<w:tbl>").expect("colophon <w:tbl> missing");
        let tbl_end = doc_xml.find("</w:tbl>").expect("colophon </w:tbl> missing");
        let tbl_xml = &doc_xml[tbl_start..tbl_end];
        assert!(
            tbl_xml.contains("主送："),
            "主送： should be inside colophon table"
        );
        assert!(
            tbl_xml.contains("苏州市人民政府办公室"),
            "issuing office should be inside colophon table"
        );
        let media_names: Vec<String> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
            .filter(|n| n.starts_with("word/media/"))
            .collect();
        assert!(
            media_names.iter().any(|n| n.ends_with(".jpg")),
            "banner JPEG missing: {:?}",
            media_names
        );
        assert!(
            media_names.iter().any(|n| n.ends_with(".png")),
            "seal PNG missing: {:?}",
            media_names
        );
    }

    #[test]
    fn drm_section_10_is_rejected() {
        // Construct minimal CEB header with Section 1 + Section 10 (no Section 4/5)
        let mut buf = Vec::new();
        buf.extend_from_slice(b"Founder CEB 2.50");
        buf.extend_from_slice(&34u32.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        // Entry 0: type 1, offset 60, size 8
        buf.push(1);
        buf.extend_from_slice(&[0u8; 8]);
        buf.extend_from_slice(&60u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        // Entry 1: type 10 (DRM), offset 68, size 4
        buf.push(10);
        buf.extend_from_slice(&[0u8; 8]);
        buf.extend_from_slice(&68u32.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.resize(72, 0);

        let err = convert_to_pdf_bytes(&buf, &PdfOptions::default()).unwrap_err();
        assert!(err.to_string().contains("DRM-protected"));
    }

    fn wrap_pdf_in_minimal_ceb(pdf_bytes: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"Founder CEB 2.50");
        buf.extend_from_slice(&17u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        // Entry 0: Section 1 (DocumentBody), no outer Section 3 -> plaintext PDF bytes
        buf.push(1);
        buf.extend_from_slice(&[0u8; 8]);
        buf.extend_from_slice(&(39u32).to_le_bytes());
        buf.extend_from_slice(&(pdf_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(pdf_bytes);
        buf
    }

    #[test]
    fn security_ceb_password_protection_flow() {
        // Minimal PDF with /Filter /SECURITY_CEB, /U = Base64(MD5("123456"))
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = [0usize; 6];
        offs[1] = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R >>\nendobj\n");
        offs[4] = pdf.len();
        let stream_data = b"BT ET";
        pdf.extend_from_slice(
            format!("4 0 obj\n<< /Length {} >>\nstream\n", stream_data.len()).as_bytes(),
        );
        pdf.extend_from_slice(stream_data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        offs[5] = pdf.len();
        pdf.extend_from_slice(
            b"5 0 obj\n<< /Filter /SECURITY_CEB /U (4QrcOUm6Wau+VuBX8g+IPg==) /O (4QrcOUm6Wau+VuBX8g+IPg==) >>\nendobj\n",
        );
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for o in &offs[1..] {
            pdf.extend_from_slice(format!("{:010} 00000 n \n", o).as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 6 /Root 1 0 R /Encrypt 5 0 R >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );

        let ceb = wrap_pdf_in_minimal_ceb(&pdf);
        let err_missing = transform_pdf(&pdf, None, &[], &[], &PdfOptions::default()).unwrap_err();
        assert!(err_missing.to_string().contains("SECURITY_CEB"));

        // Use a real Section 4/5 key via convert_to_pdf_bytes: attach plaintext alg 1 + 16B key
        let mut ceb_k = Vec::new();
        ceb_k.extend_from_slice(b"Founder CEB 2.50");
        ceb_k.extend_from_slice(&51u32.to_le_bytes());
        ceb_k.extend_from_slice(&3u16.to_le_bytes());
        let pdf_off = 22 + 3 * 17;
        let s4_off = pdf_off + pdf.len();
        let s5_off = s4_off + 16;
        ceb_k.push(1);
        ceb_k.extend_from_slice(&[0u8; 8]);
        ceb_k.extend_from_slice(&(pdf_off as u32).to_le_bytes());
        ceb_k.extend_from_slice(&(pdf.len() as u32).to_le_bytes());
        ceb_k.push(4);
        ceb_k.extend_from_slice(&[0u8; 8]);
        ceb_k.extend_from_slice(&(s4_off as u32).to_le_bytes());
        ceb_k.extend_from_slice(&16u32.to_le_bytes());
        ceb_k.push(5);
        ceb_k.extend_from_slice(&[0u8; 8]);
        ceb_k.extend_from_slice(&(s5_off as u32).to_le_bytes());
        ceb_k.extend_from_slice(&4u32.to_le_bytes());
        let key = [0x11u8; 16];
        // Encrypt stream 4 in place inside a copy of `pdf` so decryption restores "BT ET"
        let ciph = ContentCipher::new(1, key.to_vec()).unwrap();
        let enc_s4 = ciph.decrypt_pdf_stream(stream_data);
        let mut pdf_enc = pdf.clone();
        let s4_pos = pdf_enc
            .windows(stream_data.len())
            .position(|w| w == stream_data)
            .unwrap();
        pdf_enc[s4_pos..s4_pos + stream_data.len()].copy_from_slice(&enc_s4);
        ceb_k.extend_from_slice(&pdf_enc);
        ceb_k.extend_from_slice(&key);
        ceb_k.extend_from_slice(&1i32.to_le_bytes());
        let _ = ceb;

        let err_none = convert_to_pdf_bytes(&ceb_k, &PdfOptions::default()).unwrap_err();
        assert!(err_none.to_string().contains("SECURITY_CEB"));

        let err_bad = convert_to_pdf_bytes(
            &ceb_k,
            &PdfOptions {
                password: Some("wrong".into()),
                ..PdfOptions::default()
            },
        )
        .unwrap_err();
        assert!(err_bad.to_string().contains("口令错误"));

        let (out_pdf, _, _) = convert_to_pdf_bytes(
            &ceb_k,
            &PdfOptions {
                password: Some("123456".into()),
                ..PdfOptions::default()
            },
        )
        .unwrap();
        assert!(out_pdf.windows(stream_data.len()).any(|w| w == stream_data));
        assert!(!out_pdf.windows(b"/Encrypt".len()).any(|w| w == b"/Encrypt"));
    }

    #[test]
    fn standard_pdf_password_protection_flow_r3() {
        use crate::pdf_crypto::{md5, rc4};
        const PAD: [u8; 32] = [
            0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA,
            0x01, 0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE,
            0x64, 0x53, 0x69, 0x7A,
        ];
        let pad_pw = |pw: &[u8]| -> [u8; 32] {
            let mut out = [0u8; 32];
            let n = pw.len().min(32);
            out[..n].copy_from_slice(&pw[..n]);
            if n < 32 {
                out[n..].copy_from_slice(&PAD[..32 - n]);
            }
            out
        };
        let to_hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{:02X}", x)).collect() };

        let id0 = b"ABCDEF0123456789";
        let user_pw = b"userpass";
        let owner_pw = b"ownerpass";
        let perm: i32 = -3904;

        let mut od = md5(&pad_pw(owner_pw));
        for _ in 0..50 {
            od = md5(&od);
        }
        let mut o = rc4(&od[..16], &pad_pw(user_pw));
        for i in 1u8..=19 {
            let k: Vec<u8> = od[..16].iter().map(|&b| b ^ i).collect();
            o = rc4(&k, &o);
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&pad_pw(user_pw));
        buf.extend_from_slice(&o);
        buf.extend_from_slice(&perm.to_le_bytes());
        buf.extend_from_slice(id0);
        let mut fk = md5(&buf);
        for _ in 0..50 {
            fk = md5(&fk);
        }
        let mut ubuf = Vec::from(PAD);
        ubuf.extend_from_slice(id0);
        let mut u = rc4(&fk, &md5(&ubuf));
        for i in 1u8..=19 {
            let k: Vec<u8> = fk.iter().map(|&b| b ^ i).collect();
            u = rc4(&k, &u);
        }
        u.resize(32, 0);

        let obj_key = |num: u32| -> [u8; 16] {
            let mut b = Vec::from(fk);
            b.extend_from_slice(&num.to_le_bytes()[..3]);
            b.extend_from_slice(&0u16.to_le_bytes());
            md5(&b)
        };
        let plain_stream = b"BT /F1 12 Tf (SecretText) Tj ET";
        let enc_stream = rc4(&obj_key(4), plain_stream);
        let plain_title = b"Confidential Title";
        let enc_title = rc4(&obj_key(6), plain_title);

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = [0usize; 7];
        offs[1] = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R >>\nendobj\n");
        offs[4] = pdf.len();
        pdf.extend_from_slice(
            format!("4 0 obj\n<< /Length {} >>\nstream\n", enc_stream.len()).as_bytes(),
        );
        pdf.extend_from_slice(&enc_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        offs[5] = pdf.len();
        pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Filter /Standard /V 2 /R 3 /Length 128 /P {perm} /O <{}> /U <{}> >>\nendobj\n",
                to_hex(&o),
                to_hex(&u)
            )
            .as_bytes(),
        );
        offs[6] = pdf.len();
        pdf.extend_from_slice(
            format!("6 0 obj\n<< /Title <{}> >>\nendobj\n", to_hex(&enc_title)).as_bytes(),
        );
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
        for o in &offs[1..] {
            pdf.extend_from_slice(format!("{:010} 00000 n \n", o).as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 7 /Root 1 0 R /Info 6 0 R /Encrypt 5 0 R /ID [<{}> <{}>] >>\nstartxref\n{xref}\n%%EOF\n",
                to_hex(id0),
                to_hex(id0)
            )
            .as_bytes(),
        );

        let ceb = wrap_pdf_in_minimal_ceb(&pdf);
        assert!(convert_to_pdf_bytes(&ceb, &PdfOptions::default()).is_err());
        assert!(
            convert_to_pdf_bytes(
                &ceb,
                &PdfOptions {
                    password: Some("wrong".into()),
                    ..PdfOptions::default()
                }
            )
            .is_err()
        );

        for pw in ["userpass", "ownerpass"] {
            let (out, _, _) = convert_to_pdf_bytes(
                &ceb,
                &PdfOptions {
                    password: Some(pw.into()),
                    ..PdfOptions::default()
                },
            )
            .unwrap();
            assert!(out.windows(plain_stream.len()).any(|w| w == plain_stream));
            let title_hex = to_hex(plain_title);
            assert!(String::from_utf8_lossy(&out).contains(&title_hex));
            assert!(!String::from_utf8_lossy(&out).contains("/Encrypt"));
        }
    }

    #[test]
    fn synthetic_cebx_full_pipeline_pdf_docx_md_and_toc() {
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<__main Version="1.1" PhysicalModel="XDA" SubsetType="CEBX_Full">
  <DocBody>
    <DocInfo>
      <Title>测试 CEBX 文档</Title>
      <Author>Test Author</Author>
    </DocInfo>
    <DocRoot>Doc_1/Document.xml</DocRoot>
  </DocBody>
</__main>"#;
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Document>
  <CommonData>
    <MaxUnitID>100</MaxUnitID>
    <PageArea>
      <PhysicalBox>0 0 2100 2970</PhysicalBox>
      <ApplicationBox>0 0 2100 2970</ApplicationBox>
      <ContentBox>0 0 2100 2970</ContentBox>
    </PageArea>
    <PublicRes>PublicRes.xml</PublicRes>
  </CommonData>
  <Pages>
    <PageSet Count="1">
      <Page ID="1" BaseLoc="Page_1/Content.xml"/>
    </PageSet>
  </Pages>
  <Outlines>
    <OutlineElem Title="第一章 概述">
      <Actions><Action Event="LMD"><Goto><Dest Type="XYZ" PageNum="1" Left="300" Top="250"/></Goto></Action></Actions>
    </OutlineElem>
  </Outlines>
</Document>"#;
        let pub_res = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res BaseLoc="Res">
  <Fonts>
    <Font ID="1" FontName="宋体"/>
    <Font ID="2" FontName="Times New Roman Bold"/>
  </Fonts>
</Res>"#;
        let page1_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page>
  <PageRes>PageRes_1.xml</PageRes>
  <Content>
    <Layer>
      <PageBlock ID="10">
        <PageObject ID="11" BaseRef="20" DrawParam="30"/>
        <PageObject ID="12" BaseRef="21" DrawParam="30"/>
        <PageObject ID="13" BaseRef="22" DrawParam="31"/>
      </PageBlock>
    </Layer>
  </Content>
</Page>"#;
        let page1_res = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res BaseLoc="Res">
  <DrawParams>
    <DrawParam ID="30"><FillColor Value="[R #0 #0 #0]"/></DrawParam>
    <DrawParam ID="31"><FillColor Value="[AR #0 #FF #FF #FF]"/></DrawParam>
  </DrawParams>
  <Paths>
    <Path ID="22" Stroke="false" Fill="true">
      <AbbreviatedData>S 0 0 L 2100 0 L 2100 2970 L 0 2970 C</AbbreviatedData>
    </Path>
  </Paths>
  <Texts>
    <Text ID="20" Font="1" Size="14">
      <TextCode x="300" y="300">第一章</TextCode>
      <TextCode x="480"> </TextCode>
      <TextCode x="520">概述</TextCode>
    </Text>
    <Text ID="21" Font="2" Size="11">
      <TextCode x="300" y="420">Hello</TextCode>
      <TextCode x="420"> </TextCode>
      <TextCode x="450">CEBX</TextCode>
    </Text>
  </Texts>
</Res>"#;
        let raw = cebx::xda::build_test_xda(&[
            ("/__main.xml", main_xml.as_bytes()),
            ("/Doc_1/Document.xml", doc_xml.as_bytes()),
            ("/Doc_1/PublicRes.xml", pub_res.as_bytes()),
            ("/Doc_1/Page_1/Content.xml", page1_xml.as_bytes()),
            ("/Doc_1/Page_1/PageRes_1.xml", page1_res.as_bytes()),
        ]);

        let info = inspect_bytes(&raw).unwrap();
        assert_eq!(info.format, DocumentFormat::Cebx);
        assert_eq!((info.version_major, info.version_minor), (1, 1));
        assert!(!info.is_drm);
        assert_eq!(info.toc_entries.len(), 1);
        assert_eq!(info.pdf.as_ref().unwrap().page_count, 1);

        let opts = PdfOptions {
            verify_streams: true,
            embed_toc: true,
            ..PdfOptions::default()
        };
        let (pdf_bytes, stats, _) = convert_to_pdf_bytes(&raw, &opts).unwrap();
        assert_eq!(stats.page_count, 1);
        assert_eq!(stats.toc_entries_embedded, 1);
        assert!(stats.flate_verified >= 1);
        assert!(pdf_bytes.starts_with(b"%PDF-1.5\n"));
        assert!(
            pdf_bytes
                .windows(b"/Outlines".len())
                .any(|w| w == b"/Outlines")
        );

        let (md, _) = convert_to_markdown(&raw, &opts).unwrap();
        assert!(md.contains("第一章") && md.contains("概述"), "md={md}");
        assert!(md.contains("Hello") && md.contains("CEBX"), "md={md}");

        let (docx, _) = convert_to_docx_bytes(&raw, &opts, &DocxOptions::default()).unwrap();
        assert!(docx.starts_with(b"PK\x03\x04"));
    }

    #[test]
    fn real_apabi_help_and_empty_cebx_conversion() {
        let empty_path =
            PathBuf::from(r"C:\Program Files (x86)\Founder\Apabi Reader 4.0\Resource\empty.cebx");
        if empty_path.exists() {
            let raw = fs::read(&empty_path).unwrap();
            let info = inspect_bytes(&raw).unwrap();
            assert_eq!(info.format, DocumentFormat::Cebx);
            assert!(!info.is_drm);
            let (pdf, stats, _) = convert_to_pdf_bytes(&raw, &PdfOptions::default()).unwrap();
            assert!(pdf.starts_with(b"%PDF-1.5\n"));
            assert_eq!(stats.page_count, 0);
        }

        let help_path =
            PathBuf::from(r"C:\Program Files (x86)\Founder\Apabi Reader 4.0\ApaReaderHelp.cebx");
        if help_path.exists() {
            let raw = fs::read(&help_path).unwrap();
            let info = inspect_bytes(&raw).unwrap();
            assert_eq!(info.format, DocumentFormat::Cebx);
            assert_eq!((info.version_major, info.version_minor), (1, 1));
            assert!(!info.is_drm);
            assert_eq!(info.pdf.as_ref().unwrap().page_count, 53);
            assert!(!info.toc_entries.is_empty());

            let opts = PdfOptions {
                verify_streams: true,
                embed_toc: true,
                ..PdfOptions::default()
            };
            let (pdf, stats, _) = convert_to_pdf_bytes(&raw, &opts).unwrap();
            assert_eq!(stats.page_count, 53);
            assert!(stats.flate_verified > 0);
            assert!(stats.jpeg_verified > 0);
            assert!(stats.toc_entries_embedded > 0);
            assert!(pdf.starts_with(b"%PDF-1.5\n"));

            let (md, _) = convert_to_markdown(&raw, &opts).unwrap();
            assert!(md.contains("Apabi Reader"), "md missing title");
            assert!(
                md.contains("用户手册") || md.contains("目录导航"),
                "md missing Chinese text"
            );

            let (docx, _) = convert_to_docx_bytes(&raw, &opts, &DocxOptions::default()).unwrap();
            assert!(docx.starts_with(b"PK\x03\x04"));
        }
    }

    #[test]
    fn sample_edu_canteen_multi_stamps() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("03_edu_canteen.ceb");
        if !path.exists() {
            return;
        }
        let raw = fs::read(&path).unwrap();
        let info = inspect_bytes(&raw).unwrap();
        assert_eq!(info.stamps.len(), 2, "expected both seals in Section 255");

        assert_eq!(info.stamps[0].page, 2);
        assert_eq!(info.stamps[0].signer.as_deref(), Some("丽水市教育局"));
        assert!((info.stamps[0].rect.left - 116.0).abs() < 0.01);
        assert!((info.stamps[0].rect.top - 248.0).abs() < 0.01);
        assert!((info.stamps[0].rect.right - 235.0).abs() < 0.01);
        assert!((info.stamps[0].rect.bottom - 367.0).abs() < 0.01);

        assert_eq!(info.stamps[1].page, 2);
        assert_eq!(
            info.stamps[1].signer.as_deref(),
            Some("丽水市市场监督管理局")
        );
        assert!((info.stamps[1].rect.left - 337.0).abs() < 0.01);
        assert!((info.stamps[1].rect.top - 263.0).abs() < 0.01);
        assert!((info.stamps[1].rect.right - 456.0).abs() < 0.01);
        assert!((info.stamps[1].rect.bottom - 382.0).abs() < 0.01);

        let opts = PdfOptions {
            normalize_fonts: true,
            verify_streams: true,
            embed_stamps: true,
            embed_toc: true,
            password: None,
        };
        let (_pdf, stats, _stamps) = convert_to_pdf_bytes(&raw, &opts).unwrap();
        assert_eq!(stats.stamps_embedded, 2);
        assert_eq!(stats.stamp_placements.len(), 2);
        assert!((stats.stamp_placements[0].pdf_w - 119.0).abs() < 0.01);
        assert!((stats.stamp_placements[0].pdf_h - 119.0).abs() < 0.01);
        assert!((stats.stamp_placements[1].pdf_w - 119.0).abs() < 0.01);
        assert!((stats.stamp_placements[1].pdf_h - 119.0).abs() < 0.01);
    }
}
