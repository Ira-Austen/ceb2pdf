pub mod clusters;
pub mod crypto;
pub mod pdf_writer;
pub mod xda;
pub mod xml;

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};

use crate::ceb::CebMetadata;
use crate::fonts::display_font_name;
use crate::pdf::{PdfOptions, PdfStats};
use crate::toc::{TocEntry, TocFitMode, build_toc_tree};
use crate::{CebInfo, DocumentFormat};

use self::crypto::CebxLocalSecurity;
use self::xda::{CebxArchive, normalize_cebx_path, parse_archive, resolve_cebx_path};
use self::xml::{BsgSchema, XmlNode, parse_cebx_xml};

pub fn is_cebx_bytes(raw: &[u8]) -> bool {
    xda::is_xda(raw) || xda::is_cebx_zip(raw)
}

#[derive(Debug, Clone)]
pub(crate) struct CebxSecurityInfo {
    pub is_drm: bool,
    pub has_local_security: bool,
    pub security_path: Option<String>,
    pub local_security: Option<CebxLocalSecurity>,
    pub parse_error: Option<String>,
}

#[derive(Debug, Clone)]
struct CebxHeader {
    archive: CebxArchive,
    schemas: Vec<BsgSchema>,
    version_major: u8,
    version_minor: u8,
    subset_type: Option<String>,
    metadata: CebMetadata,
    title: Option<String>,
    author: Option<String>,
    creator: Option<String>,
    security: CebxSecurityInfo,
    doc_root_path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CebxLoadedDoc {
    pub archive: CebxArchive,
    pub schemas: Vec<BsgSchema>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub creator: Option<String>,
    pub doc_root_path: String,
    pub doc_xml: XmlNode,
    pub page_paths: Vec<(Option<String>, String)>, // (optional template_id, resolved content path)
    pub toc_entries: Vec<TocEntry>,
    pub unit_scale: f64,
    pub default_box: [f64; 4], // [x, y, w, h] in DefaultUnit
}

fn load_schemas(archive: &CebxArchive) -> Vec<BsgSchema> {
    let mut schemas = Vec::new();
    let mut keys: Vec<&String> = archive
        .files
        .keys()
        .filter(|k| k.to_ascii_lowercase().ends_with(".bsg"))
        .collect();
    keys.sort();
    for k in keys {
        if let Some(bytes) = archive.files.get(k)
            && let Ok(s) = BsgSchema::parse(bytes)
        {
            schemas.push(s);
        }
    }
    schemas
}

fn parse_version(ver: &str) -> (u8, u8) {
    let mut parts = ver.trim().split('.');
    let maj = parts.next().and_then(|s| s.parse::<u8>().ok()).unwrap_or(1);
    let min = parts.next().and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
    (maj, min)
}

pub(crate) fn parse_unit_scale(unit: Option<&str>) -> f64 {
    match unit.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("mm") => 72.0 / 25.4,
        Some("0.01mm") => 72.0 / 2540.0,
        Some("0.1mm") | None | Some("") => 72.0 / 254.0,
        Some("cm") => 72.0 / 2.54,
        Some("pt") => 1.0,
        Some("inch") | Some("in") => 72.0,
        _ => 72.0 / 254.0,
    }
}

pub(crate) fn parse_box(text: &str) -> Option<[f64; 4]> {
    let nums: Vec<f64> = text
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() >= 4 && nums[2] > 0.0 && nums[3] > 0.0 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

fn collect_page_entries(
    node: &XmlNode,
    doc_root_path: &str,
    default_template: Option<&str>,
    out: &mut Vec<(Option<String>, String)>,
) {
    let cur_tpl = node.attr("Template").or(default_template);
    match node.name.as_str() {
        "Page" => {
            if let Some(loc) = node.attr("BaseLoc") {
                out.push((
                    cur_tpl.map(|s| s.to_string()),
                    resolve_cebx_path(doc_root_path, loc),
                ));
            }
        }
        "Pages" | "PageSet" => {
            for ch in &node.children {
                collect_page_entries(ch, doc_root_path, cur_tpl, out);
            }
        }
        _ => {}
    }
}

fn collect_outlines(node: &XmlNode, level: u16, unit_scale: f64, out: &mut Vec<TocEntry>) {
    if node.name == "OutlineElem" {
        let title = node.attr("Title").unwrap_or("").trim().to_string();
        let mut page = 1u32;
        let mut fit_mode = TocFitMode::Fit;
        let mut coords = [0.0f64; 4];

        if let Some(actions) = node.child("Actions")
            && let Some(action) = actions.child("Action")
            && let Some(goto) = action.child("Goto")
            && let Some(dest) = goto.child("Dest")
        {
            if let Some(pn) = dest.attr("PageNum").and_then(|s| s.parse::<u32>().ok()) {
                page = pn.max(1);
            }
            let left = dest
                .attr("Left")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                * unit_scale;
            let top = dest
                .attr("Top")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                * unit_scale;
            let right = dest
                .attr("Right")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                * unit_scale;
            let bottom = dest
                .attr("Bottom")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                * unit_scale;
            let zoom = dest
                .attr("Zoom")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);

            match dest.attr("Type").unwrap_or("Fit") {
                "XYZ" => {
                    fit_mode = TocFitMode::Xyz;
                    coords = [left, top, zoom, 0.0];
                }
                "FitH" => {
                    fit_mode = TocFitMode::FitH;
                    coords = [top, 0.0, 0.0, 0.0];
                }
                "FitV" => {
                    fit_mode = TocFitMode::FitV;
                    coords = [left, 0.0, 0.0, 0.0];
                }
                "FitR" => {
                    fit_mode = TocFitMode::FitR;
                    coords = [left, top, right, bottom];
                }
                _ => fit_mode = TocFitMode::Fit,
            }
        }

        if !title.is_empty() {
            out.push(TocEntry {
                level,
                title,
                flags: 0,
                link_type: 0,
                page,
                fit_mode,
                coords,
            });
        }
        for ch in node.children_named("OutlineElem") {
            collect_outlines(ch, level + 1, unit_scale, out);
        }
    } else {
        for ch in node.children_named("OutlineElem") {
            collect_outlines(ch, level, unit_scale, out);
        }
    }
}

fn apply_security_xml(
    sec_xml: &XmlNode,
    doc_id_hex: Option<&str>,
    version_major: u8,
    version_minor: u8,
    info: &mut CebxSecurityInfo,
) -> bool {
    let mut matched = false;
    if sec_xml.child("DRMSecurity").is_some() {
        info.is_drm = true;
        matched = true;
    }
    if sec_xml.child("LocalSecurity").is_some() {
        info.has_local_security = true;
        matched = true;
        match CebxLocalSecurity::parse(sec_xml, doc_id_hex, version_major, version_minor) {
            Ok(ls) => info.local_security = Some(ls),
            Err(e) => info.parse_error = Some(format!("{e:#}")),
        }
    }
    matched
}

fn inspect_security(
    archive: &CebxArchive,
    schemas: &[BsgSchema],
    doc_body: &XmlNode,
    doc_id_hex: Option<&str>,
    version_major: u8,
    version_minor: u8,
) -> CebxSecurityInfo {
    let mut info = CebxSecurityInfo {
        is_drm: false,
        has_local_security: false,
        security_path: None,
        local_security: None,
        parse_error: None,
    };

    if let Some(sec_desc) = doc_body.child("SecDescription") {
        let sec_rel = sec_desc
            .child("SecurityLoc")
            .map(|n| n.text.trim())
            .or_else(|| sec_desc.attr("BaseLoc"))
            .filter(|s| !s.is_empty());
        if let Some(p) = sec_rel {
            let resolved = resolve_cebx_path("/__main.xml", p);
            info.security_path = Some(resolved.clone());
            if let Some(bytes) = archive.get(&resolved) {
                match parse_cebx_xml(bytes, schemas) {
                    Ok(sec_xml) => {
                        apply_security_xml(
                            &sec_xml,
                            doc_id_hex,
                            version_major,
                            version_minor,
                            &mut info,
                        );
                    }
                    Err(e) => {
                        info.has_local_security = true;
                        info.parse_error = Some(format!("Failed to parse {}: {e:#}", resolved));
                    }
                }
            }
        } else {
            apply_security_xml(
                sec_desc,
                doc_id_hex,
                version_major,
                version_minor,
                &mut info,
            );
        }
    }

    // Fallback: inspect any top-level Security*.xml file inside the archive.
    if !info.is_drm && !info.has_local_security {
        let mut keys: Vec<&String> = archive.files.keys().collect();
        keys.sort();
        for k in keys {
            let lower = k.to_ascii_lowercase();
            if (lower.ends_with("/security.xml") || lower.ends_with("securitydescription.xml"))
                && let Some(bytes) = archive.files.get(k)
                && let Ok(sec_xml) = parse_cebx_xml(bytes, schemas)
                && apply_security_xml(
                    &sec_xml,
                    doc_id_hex,
                    version_major,
                    version_minor,
                    &mut info,
                )
            {
                info.security_path = Some(k.clone());
            }
        }
    }

    info
}

fn parse_cebx_header(raw: &[u8]) -> Result<CebxHeader> {
    let archive = parse_archive(raw)?;
    let schemas = load_schemas(&archive);

    let main_bytes = archive
        .get("/__main.xml")
        .context("CEBX package is missing /__main.xml")?;
    let main_xml =
        parse_cebx_xml(main_bytes, &schemas).context("Failed to parse CEBX /__main.xml")?;

    let (version_major, version_minor) = main_xml
        .attr("Version")
        .map(parse_version)
        .unwrap_or((1, 0));
    let subset_type = main_xml.attr("SubsetType").map(|s| s.to_string());

    let doc_body = main_xml
        .child("DocBody")
        .context("CEBX /__main.xml is missing <DocBody>")?;

    let mut title = None;
    let mut author = None;
    let mut creator = None;
    let mut doc_id_hex = None;
    let mut fields = Vec::new();
    if let Some(info) = doc_body.child("DocInfo") {
        if let Some(id) = info
            .child("DocID")
            .map(|n| n.text.trim())
            .filter(|s| !s.is_empty())
        {
            doc_id_hex = Some(id.to_string());
        }
        if let Some(t) = info
            .child("Title")
            .map(|n| n.text.trim())
            .filter(|s| !s.is_empty())
        {
            title = Some(t.to_string());
            fields.push(t.to_string());
        }
        if let Some(a) = info
            .child("Author")
            .map(|n| n.text.trim())
            .filter(|s| !s.is_empty())
        {
            author = Some(a.to_string());
            fields.push(a.to_string());
        }
        if let Some(ci) = info.child("CreatorInfo") {
            if let Some(c) = ci
                .child("Creator")
                .map(|n| n.text.trim())
                .filter(|s| !s.is_empty())
            {
                creator = Some(c.to_string());
                fields.push(c.to_string());
            }
            if let Some(d) = ci
                .child("CreationDate")
                .map(|n| n.text.trim())
                .filter(|s| !s.is_empty())
            {
                fields.push(d.to_string());
            }
        }
        if let Some(dt) = info
            .child("DocType")
            .map(|n| n.text.trim())
            .filter(|s| !s.is_empty())
        {
            fields.push(dt.to_string());
        }
    }
    if doc_id_hex.is_none() {
        doc_id_hex = doc_body
            .child("DocID")
            .map(|n| n.text.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
    }

    let security = inspect_security(
        &archive,
        &schemas,
        doc_body,
        doc_id_hex.as_deref(),
        version_major,
        version_minor,
    );

    let doc_root_rel = doc_body
        .child("DocRoot")
        .map(|n| n.text.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Doc_1/Document.xml");
    let doc_root_path = resolve_cebx_path("/__main.xml", doc_root_rel);

    Ok(CebxHeader {
        archive,
        schemas,
        version_major,
        version_minor,
        subset_type,
        metadata: CebMetadata { fields, flag: 0 },
        title,
        author,
        creator,
        security,
        doc_root_path,
    })
}

fn finish_load_cebx(
    mut header: CebxHeader,
    password: Option<&str>,
    inspect_only: bool,
) -> Result<CebxLoadedDoc> {
    if header.security.has_local_security {
        let local_sec = header.security.local_security.as_ref().with_context(|| {
            match header.security.parse_error.as_deref() {
                Some(err) => format!("CEBX <LocalSecurity> metadata error: {err}"),
                None => "CEBX <LocalSecurity> metadata could not be parsed or is missing from Security.xml".to_string(),
            }
        })?;
        let decryptor = local_sec.unlock(password)?;
        let sec_path = header.security.security_path.as_deref();
        let mut already_decrypted = HashSet::new();

        // Pass 1: decrypt Document.xml first so we can map page numbers for segment keys.
        header
            .archive
            .decrypt_single_entry(&header.doc_root_path, None, &decryptor, sec_path)?;
        already_decrypted.insert(normalize_cebx_path(&header.doc_root_path));

        if inspect_only {
            // Only decrypt PublicRes entries referenced by Document.xml for font inspection.
            if let Some(doc_bytes) = header.archive.get(&header.doc_root_path)
                && let Ok(doc_xml) = parse_cebx_xml(doc_bytes, &header.schemas)
                && let Some(common) = doc_xml.child("CommonData")
            {
                let res_paths: Vec<String> = common
                    .children_named("PublicRes")
                    .map(|pr| resolve_cebx_path(&header.doc_root_path, pr.text.trim()))
                    .collect();
                for rp in res_paths {
                    let _ = header
                        .archive
                        .decrypt_single_entry(&rp, None, &decryptor, sec_path);
                }
            }
        } else {
            let mut page_map: HashMap<String, u32> = HashMap::new();
            if let Some(doc_bytes) = header.archive.get(&header.doc_root_path)
                && let Ok(doc_xml) = parse_cebx_xml(doc_bytes, &header.schemas)
                && let Some(pages) = doc_xml.child("Pages")
            {
                let mut p_entries = Vec::new();
                collect_page_entries(pages, &header.doc_root_path, None, &mut p_entries);
                let mut parent_counts: HashMap<String, usize> = HashMap::new();
                for (_, p) in &p_entries {
                    let norm_l = normalize_cebx_path(p).to_ascii_lowercase();
                    if let Some((parent, _)) = norm_l.rsplit_once('/') {
                        *parent_counts.entry(parent.to_string()).or_insert(0) += 1;
                    }
                }
                for (idx, (_, p)) in p_entries.iter().enumerate() {
                    let pn = (idx + 1) as u32;
                    let norm_l = normalize_cebx_path(p).to_ascii_lowercase();
                    page_map.insert(norm_l.clone(), pn);
                    if let Some((parent, _)) = norm_l.rsplit_once('/')
                        && parent != "/"
                        && parent_counts.get(parent).copied().unwrap_or(0) == 1
                    {
                        page_map.insert(parent.to_string(), pn);
                    }
                }
            }

            // Pass 2: decrypt all remaining encrypted entries.
            header.archive.decrypt_all_entries(
                &decryptor,
                sec_path,
                &page_map,
                &already_decrypted,
            )?;
        }
    }

    let doc_bytes = header
        .archive
        .get(&header.doc_root_path)
        .with_context(|| format!("CEBX package is missing DocRoot {}", header.doc_root_path))?;
    let doc_xml = parse_cebx_xml(doc_bytes, &header.schemas)
        .with_context(|| format!("Failed to parse CEBX {}", header.doc_root_path))?;

    let common = doc_xml.child("CommonData");
    let unit_scale = parse_unit_scale(
        common
            .and_then(|c| c.child("DefaultUnit"))
            .map(|n| n.text.as_str()),
    );
    let default_box = common
        .and_then(|c| c.child("PageArea"))
        .and_then(|pa| pa.child("PhysicalBox"))
        .and_then(|pb| parse_box(&pb.text))
        .unwrap_or([0.0, 0.0, 2100.0, 2970.0]);

    let mut page_paths = Vec::new();
    if let Some(pages) = doc_xml.child("Pages") {
        collect_page_entries(pages, &header.doc_root_path, None, &mut page_paths);
    }

    let mut toc_entries = Vec::new();
    if let Some(outlines) = doc_xml.child("Outlines") {
        collect_outlines(outlines, 0, unit_scale, &mut toc_entries);
    }

    Ok(CebxLoadedDoc {
        archive: header.archive,
        schemas: header.schemas,
        title: header.title,
        author: header.author,
        creator: header.creator,
        doc_root_path: header.doc_root_path,
        doc_xml,
        page_paths,
        toc_entries,
        unit_scale,
        default_box,
    })
}

fn collect_font_names_from_res(res_node: &XmlNode, out: &mut BTreeSet<String>) {
    if let Some(fonts) = res_node.child("Fonts") {
        for f in fonts.children_named("Font") {
            if let Some(name) = f.attr("FontName") {
                let disp = display_font_name(name.as_bytes());
                if !disp.trim().is_empty() {
                    out.insert(disp);
                }
            }
        }
    }
}

pub fn inspect_cebx(raw: &[u8]) -> Result<CebInfo> {
    let header = parse_cebx_header(raw)?;
    let encrypt_filter = if header.security.is_drm {
        Some("CEBX_DRM".to_string())
    } else if header.security.has_local_security {
        Some("CEBX_LOCAL_SECURITY".to_string())
    } else {
        None
    };

    let entry_count = header.archive.entry_count();
    let pdf_version = format!("PDF-1.5 (CEBX {})", header.archive.physical_model);
    let version_major = header.version_major;
    let version_minor = header.version_minor;
    let subset_type = header.subset_type.clone();
    let is_drm = header.security.is_drm;
    let metadata = if header.metadata.fields.is_empty() {
        None
    } else {
        Some(header.metadata.clone())
    };

    let loaded_opt = if is_drm {
        // For DRM files, move header instead of cloning it.
        if header.archive.get(&header.doc_root_path).is_some() {
            let mut drm_hdr = header;
            drm_hdr.security.has_local_security = false;
            finish_load_cebx(drm_hdr, None, true).ok()
        } else {
            None
        }
    } else if header.security.has_local_security {
        // Try empty password auto-unlock so metadata/page count show up if unlocked;
        // otherwise gracefully report header info with encrypt_filter = CEBX_LOCAL_SECURITY.
        finish_load_cebx(header, None, true).ok()
    } else {
        Some(finish_load_cebx(header, None, true)?)
    };

    if let Some(doc) = loaded_opt {
        let toc_tree = build_toc_tree(&doc.toc_entries);

        let mut fonts = BTreeSet::new();
        if let Some(common) = doc.doc_xml.child("CommonData") {
            for pr in common.children_named("PublicRes") {
                let p = resolve_cebx_path(&doc.doc_root_path, pr.text.trim());
                if let Some(bytes) = doc.archive.get(&p)
                    && let Ok(res_xml) = parse_cebx_xml(bytes, &doc.schemas)
                {
                    collect_font_names_from_res(&res_xml, &mut fonts);
                }
            }
        }

        let pdf = Some(PdfStats {
            pdf_version,
            encrypt_filter,
            object_count: entry_count,
            stream_count: entry_count,
            page_count: doc.page_paths.len(),
            flate_verified: 0,
            jpeg_verified: 0,
            stamps_embedded: 0,
            stamp_placements: Vec::new(),
            toc_entries_embedded: doc.toc_entries.len(),
            fonts: fonts.into_iter().collect(),
        });

        Ok(CebInfo {
            format: DocumentFormat::Cebx,
            cebx_subset: subset_type,
            version_major,
            version_minor,
            is_drm,
            sections: Vec::new(),
            metadata,
            stream_algorithm: None,
            pdf,
            stamps: Vec::new(),
            toc_entries: doc.toc_entries,
            toc_tree,
        })
    } else {
        let pdf = Some(PdfStats {
            pdf_version,
            encrypt_filter,
            object_count: entry_count,
            stream_count: entry_count,
            page_count: 0,
            flate_verified: 0,
            jpeg_verified: 0,
            stamps_embedded: 0,
            stamp_placements: Vec::new(),
            toc_entries_embedded: 0,
            fonts: Vec::new(),
        });

        Ok(CebInfo {
            format: DocumentFormat::Cebx,
            cebx_subset: subset_type,
            version_major,
            version_minor,
            is_drm,
            sections: Vec::new(),
            metadata,
            stream_algorithm: None,
            pdf,
            stamps: Vec::new(),
            toc_entries: Vec::new(),
            toc_tree: Vec::new(),
        })
    }
}

struct CebxHeaderMeta {
    version_major: u8,
    version_minor: u8,
    subset_type: Option<String>,
    metadata: Option<CebMetadata>,
    pdf_version: String,
    entry_count: usize,
    is_drm: bool,
    encrypt_filter: Option<String>,
}

fn info_from_loaded_doc(header_meta: CebxHeaderMeta, doc: &CebxLoadedDoc) -> CebInfo {
    let CebxHeaderMeta {
        version_major,
        version_minor,
        subset_type,
        metadata,
        pdf_version,
        entry_count,
        is_drm,
        encrypt_filter,
    } = header_meta;
    let toc_tree = build_toc_tree(&doc.toc_entries);
    let mut fonts = BTreeSet::new();
    if let Some(common) = doc.doc_xml.child("CommonData") {
        for pr in common.children_named("PublicRes") {
            let p = resolve_cebx_path(&doc.doc_root_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&p)
                && let Ok(res_xml) = parse_cebx_xml(bytes, &doc.schemas)
            {
                collect_font_names_from_res(&res_xml, &mut fonts);
            }
        }
    }
    let pdf = Some(PdfStats {
        pdf_version,
        encrypt_filter,
        object_count: entry_count,
        stream_count: entry_count,
        page_count: doc.page_paths.len(),
        flate_verified: 0,
        jpeg_verified: 0,
        stamps_embedded: 0,
        stamp_placements: Vec::new(),
        toc_entries_embedded: doc.toc_entries.len(),
        fonts: fonts.into_iter().collect(),
    });
    CebInfo {
        format: DocumentFormat::Cebx,
        cebx_subset: subset_type,
        version_major,
        version_minor,
        is_drm,
        sections: Vec::new(),
        metadata,
        stream_algorithm: None,
        pdf,
        stamps: Vec::new(),
        toc_entries: doc.toc_entries.clone(),
        toc_tree,
    }
}

pub fn convert_cebx_to_pdf_bytes(raw: &[u8], opts: &PdfOptions) -> Result<(Vec<u8>, PdfStats)> {
    let header = parse_cebx_header(raw)?;
    if header.security.is_drm {
        bail!(
            "DRM-protected CEBX files (DRMSecurity) are not supported. Only non-DRM public CEBX documents can be converted."
        );
    }
    let doc = finish_load_cebx(header, opts.password.as_deref(), false)?;
    pdf_writer::build_pdf_from_cebx(&doc, opts)
}

pub(crate) fn inspect_and_convert_cebx_to_pdf_bytes(
    raw: &[u8],
    opts: &PdfOptions,
) -> Result<(CebInfo, Option<crate::ConvertedPdf>)> {
    let header = parse_cebx_header(raw)?;
    let encrypt_filter = if header.security.is_drm {
        Some("CEBX_DRM".to_string())
    } else if header.security.has_local_security {
        Some("CEBX_LOCAL_SECURITY".to_string())
    } else {
        None
    };
    let entry_count = header.archive.entry_count();
    let pdf_version = format!("PDF-1.5 (CEBX {})", header.archive.physical_model);
    let version_major = header.version_major;
    let version_minor = header.version_minor;
    let subset_type = header.subset_type.clone();
    let is_drm = header.security.is_drm;
    let metadata = if header.metadata.fields.is_empty() {
        None
    } else {
        Some(header.metadata.clone())
    };
    if is_drm {
        let pdf = Some(PdfStats {
            pdf_version,
            encrypt_filter,
            object_count: entry_count,
            stream_count: entry_count,
            page_count: 0,
            flate_verified: 0,
            jpeg_verified: 0,
            stamps_embedded: 0,
            stamp_placements: Vec::new(),
            toc_entries_embedded: 0,
            fonts: Vec::new(),
        });
        return Ok((
            CebInfo {
                format: DocumentFormat::Cebx,
                cebx_subset: subset_type,
                version_major,
                version_minor,
                is_drm: true,
                sections: Vec::new(),
                metadata,
                stream_algorithm: None,
                pdf,
                stamps: Vec::new(),
                toc_entries: Vec::new(),
                toc_tree: Vec::new(),
            },
            None,
        ));
    }
    let doc = finish_load_cebx(header, opts.password.as_deref(), false)?;
    let info = info_from_loaded_doc(
        CebxHeaderMeta {
            version_major,
            version_minor,
            subset_type,
            metadata,
            pdf_version,
            entry_count,
            is_drm: false,
            encrypt_filter,
        },
        &doc,
    );
    let converted = pdf_writer::build_pdf_from_cebx(&doc, opts)?;
    Ok((info, Some(converted)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cebx::crypto::{
        CebxCipherMode, CebxDigestMethod, TestSecuritySpec, build_test_local_security_xml,
        encrypt_stream_with_key,
    };
    use crate::cebx::xda::{build_test_xda, build_test_xda_filtered};
    use crate::docx::DocxOptions;
    use crate::pdf_crypto::base64_encode;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::{Cursor, Write};

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn sample_doc_xml(pages: &[(&str, &str)]) -> Vec<u8> {
        let mut page_elems = String::new();
        for (idx, (_, loc)) in pages.iter().enumerate() {
            page_elems.push_str(&format!(r#"<Page ID="{}" BaseLoc="{}"/>"#, idx + 1, loc));
        }
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Document><CommonData><DefaultUnit>0.1mm</DefaultUnit><PageArea><PhysicalBox>0 0 2100 2970</PhysicalBox></PageArea><PublicRes>PublicRes.xml</PublicRes></CommonData><Pages><PageSet Count="{}">{}</PageSet></Pages></Document>"#,
            pages.len(),
            page_elems
        )
        .into_bytes()
    }

    fn sample_public_res_xml() -> &'static [u8] {
        br#"<?xml version="1.0" encoding="UTF-8"?><Res BaseLoc="Res"><Fonts><Font ID="1" FontName="SimSun"/></Fonts></Res>"#
    }

    fn sample_page_xml(res_name: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Page><PageRes>{}</PageRes><Content><Layer><PageBlock ID="10"><PageObject ID="11" BaseRef="20" DrawParam="30"/></PageBlock></Layer></Content></Page>"#,
            res_name
        )
        .into_bytes()
    }

    fn sample_page_res_xml(text: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Res BaseLoc="Res"><DrawParams><DrawParam ID="30"><FillColor Value="[R #0 #0 #0]"/></DrawParam></DrawParams><Texts><Text ID="20" Font="1" Size="14"><TextCode x="300" y="300">{}</TextCode></Text></Texts></Res>"#,
            text
        )
        .into_bytes()
    }

    fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cur = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in entries {
                zw.start_file(name.trim_start_matches('/'), opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        cur.into_inner()
    }

    struct TestXdaSpec<'a> {
        ver_maj: u8,
        ver_min: u8,
        doc_id_hex: &'a str,
        digest: CebxDigestMethod,
        cipher: CebxCipherMode,
        admin_pwd: &'a str,
        user_pwd: &'a str,
        rights_xml: &'a str,
        seg_desc_xml: &'a str,
        pages: &'a [(&'a str, &'a str, Option<u32>, Option<CebxCipherMode>)],
        raw_page_mode: bool,
    }

    fn build_encrypted_xda(spec: TestXdaSpec<'_>) -> Vec<u8> {
        let TestXdaSpec {
            ver_maj,
            ver_min,
            doc_id_hex,
            digest,
            cipher,
            admin_pwd,
            user_pwd,
            rights_xml,
            seg_desc_xml,
            pages,
            raw_page_mode,
        } = spec;
        let main_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><__main Version="{}.{}" PhysicalModel="XDA"><DocBody><DocInfo><DocID>{}</DocID><Title>Encrypted Sample</Title><Author>Tester</Author></DocInfo><DocRoot>Doc_1/Document.xml</DocRoot><SecDescription><SecurityLoc>/Security.xml</SecurityLoc></SecDescription></DocBody></__main>"#,
            ver_maj, ver_min, doc_id_hex
        );
        let secret_r: [u8; 32] = (0x21u8..=0x40).collect::<Vec<_>>().try_into().unwrap();
        let (sec_xml, ck) = build_test_local_security_xml(&TestSecuritySpec {
            doc_id_hex,
            version_major: ver_maj,
            version_minor: ver_min,
            digest_method: digest,
            encrypt_method: cipher,
            admin_pwd,
            user_pwd,
            rights_xml,
            segment_desc_xml: seg_desc_xml,
            secret_r: &secret_r,
        });
        let ver_code = ((ver_maj as u16) << 8) | (ver_min as u16);

        let page_refs: Vec<(&str, &str)> = pages.iter().map(|(t, l, _, _)| (*t, *l)).collect();
        let doc_xml = sample_doc_xml(&page_refs);
        let pub_res = sample_public_res_xml();

        let main_z = zlib_compress(main_xml.as_bytes());
        let sec_z = zlib_compress(&sec_xml);
        let doc_enc = encrypt_stream_with_key(
            &ck,
            cipher,
            ver_code,
            Some([0x11; 16]),
            &zlib_compress(&doc_xml),
        );
        let pub_enc = encrypt_stream_with_key(
            &ck,
            cipher,
            ver_code,
            Some([0x22; 16]),
            &zlib_compress(pub_res),
        );

        let mut owned_entries: Vec<(String, Vec<u8>, Vec<u8>)> = vec![
            ("/__main.xml".to_string(), vec![0x02], main_z),
            ("/Security.xml".to_string(), vec![0x02], sec_z),
            ("/Doc_1/Document.xml".to_string(), vec![0x02, 0x80], doc_enc),
            (
                "/Doc_1/PublicRes.xml".to_string(),
                vec![0x02, 0x80],
                pub_enc,
            ),
        ];

        for (idx, (text, rel_loc, seg_id, seg_cipher)) in pages.iter().enumerate() {
            let full_path = format!("/Doc_1/{}", rel_loc.trim_start_matches('/'));
            let page_dir = full_path
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or("/Doc_1");
            let res_file = format!("PageRes_{}.xml", idx + 1);
            let res_full = format!("{}/{}", page_dir, res_file);
            let xml = sample_page_xml(&res_file);
            let res_xml = sample_page_res_xml(text);
            let (key, use_cipher) = match seg_id {
                Some(sid) => {
                    let k =
                        digest.digest_to_16(format!("{}{}", base64_encode(&ck), sid).as_bytes());
                    (k, seg_cipher.unwrap_or(cipher))
                }
                None => (ck, cipher),
            };
            let iv = [0x40u8.wrapping_add(idx as u8); 16];
            let iv_res = [0x80u8.wrapping_add(idx as u8); 16];
            if raw_page_mode {
                let enc = encrypt_stream_with_key(&key, use_cipher, ver_code, Some(iv), &xml);
                let enc_res =
                    encrypt_stream_with_key(&key, use_cipher, ver_code, Some(iv_res), &res_xml);
                owned_entries.push((full_path, vec![0x01, 0x80], enc));
                owned_entries.push((res_full, vec![0x01, 0x80], enc_res));
            } else {
                let enc = encrypt_stream_with_key(
                    &key,
                    use_cipher,
                    ver_code,
                    Some(iv),
                    &zlib_compress(&xml),
                );
                let enc_res = encrypt_stream_with_key(
                    &key,
                    use_cipher,
                    ver_code,
                    Some(iv_res),
                    &zlib_compress(&res_xml),
                );
                owned_entries.push((full_path, vec![0x02, 0x80], enc));
                owned_entries.push((res_full, vec![0x02, 0x80], enc_res));
            }
        }

        let refs: Vec<(&str, &[u8], &[u8])> = owned_entries
            .iter()
            .map(|(n, f, p)| (n.as_str(), f.as_slice(), p.as_slice()))
            .collect();
        build_test_xda_filtered(&refs)
    }

    #[test]
    fn drm_cebx_is_rejected() {
        let main = br#"<?xml version="1.0"?><__main Version="1.1"><DocBody><DocRoot>Doc_1/Document.xml</DocRoot><SecDescription><SecurityLoc>/Security.xml</SecurityLoc></SecDescription></DocBody></__main>"#;
        let doc = br#"<Document><CommonData><PageArea><PhysicalBox>0 0 2100 2970</PhysicalBox></PageArea></CommonData><Pages><PageSet Count="1"><Page ID="1" BaseLoc="Page_1/Content.xml"/></PageSet></Pages></Document>"#;
        let sec = br#"<Security ID="1"><DRMSecurity><ManufacturerID>Founder</ManufacturerID><EncryptMethod>AES</EncryptMethod></DRMSecurity></Security>"#;
        let raw = build_test_xda(&[
            ("/__main.xml", main),
            ("/Doc_1/Document.xml", doc),
            ("/Security.xml", sec),
        ]);
        let info = inspect_cebx(&raw).unwrap();
        assert!(info.is_drm);
        assert_eq!(info.format, DocumentFormat::Cebx);
        let err = convert_cebx_to_pdf_bytes(&raw, &PdfOptions::default()).unwrap_err();
        assert!(err.to_string().contains("DRM-protected CEBX"));

        // Also ensure inspect_cebx succeeds gracefully when DRM DocRoot is encrypted.
        let raw_enc_drm = build_test_xda_filtered(&[
            ("/__main.xml", &[0x02], &zlib_compress(main)),
            ("/Security.xml", &[0x02], &zlib_compress(sec)),
            (
                "/Doc_1/Document.xml",
                &[0x02, 0x80],
                b"opaque-drm-ciphertext",
            ),
        ]);
        let info2 = inspect_cebx(&raw_enc_drm).unwrap();
        assert!(info2.is_drm);
        assert_eq!(
            info2.pdf.as_ref().unwrap().encrypt_filter.as_deref(),
            Some("CEBX_DRM")
        );
        assert_eq!(info2.pdf.as_ref().unwrap().page_count, 0);
        assert!(convert_cebx_to_pdf_bytes(&raw_enc_drm, &PdfOptions::default()).is_err());
    }

    #[test]
    fn local_security_v10_xda_roundtrip() {
        let raw = build_encrypted_xda(TestXdaSpec {
            ver_maj: 1,
            ver_min: 0,
            doc_id_hex: "80757E0533352F44B122BC980A8F03AC",
            digest: CebxDigestMethod::Md5,
            cipher: CebxCipherMode::Aes128Ctr,
            admin_pwd: "admin-v10",
            user_pwd: "user-v10",
            rights_xml: r#"<RightsObject><Print>1</Print></RightsObject>"#,
            seg_desc_xml: "",
            pages: &[("Hello CEBX v1.0", "Page_1/Content.xml", None, None)],
            raw_page_mode: false,
        });

        let info = inspect_cebx(&raw).unwrap();
        assert!(!info.is_drm);
        assert_eq!(
            info.pdf.as_ref().unwrap().encrypt_filter.as_deref(),
            Some("CEBX_LOCAL_SECURITY")
        );
        assert_eq!(info.pdf.as_ref().unwrap().page_count, 0);

        let err_none = convert_cebx_to_pdf_bytes(&raw, &PdfOptions::default()).unwrap_err();
        assert!(err_none.to_string().contains("CEBX_LOCAL_SECURITY"));
        let err_bad = convert_cebx_to_pdf_bytes(
            &raw,
            &PdfOptions {
                password: Some("wrong-pass".to_string()),
                ..PdfOptions::default()
            },
        )
        .unwrap_err();
        assert!(err_bad.to_string().contains("口令错误"));

        for pwd in ["user-v10", "admin-v10"] {
            let (pdf, stats) = convert_cebx_to_pdf_bytes(
                &raw,
                &PdfOptions {
                    password: Some(pwd.to_string()),
                    ..PdfOptions::default()
                },
            )
            .unwrap();
            assert!(pdf.starts_with(b"%PDF-1.5"));
            assert_eq!(stats.page_count, 1);
        }
    }

    #[test]
    fn local_security_v11_xda_pdf_markdown_docx_roundtrip() {
        let raw = build_encrypted_xda(TestXdaSpec {
            ver_maj: 1,
            ver_min: 1,
            doc_id_hex: "112233445566778899AABBCCDDEEFF00",
            digest: CebxDigestMethod::Sha256,
            cipher: CebxCipherMode::Aes128Ctr,
            admin_pwd: "管理员密码",
            user_pwd: "用户密码",
            rights_xml: r#"<RightsObject z="2" a="1"><Perm Type="Print">1</Perm></RightsObject>"#,
            seg_desc_xml: "",
            pages: &[("Secret CEBX v1.1 Text", "Page_1/Content.xml", None, None)],
            raw_page_mode: false,
        });

        let opts = PdfOptions {
            password: Some("用户密码".to_string()),
            ..PdfOptions::default()
        };
        let (md, stats) = crate::convert_to_markdown(&raw, &opts).unwrap();
        assert_eq!(stats.page_count, 1);
        assert!(md.contains("Secret CEBX v1.1 Text"), "md={}", md);

        let (docx, dstats) =
            crate::convert_to_docx_bytes(&raw, &opts, &DocxOptions::default()).unwrap();
        assert_eq!(dstats.page_count, 1);
        assert!(docx.starts_with(b"PK\x03\x04"));
    }

    #[test]
    fn local_security_v12_xda_with_iv_prefix_and_raw_filter() {
        let raw = build_encrypted_xda(TestXdaSpec {
            ver_maj: 1,
            ver_min: 2,
            doc_id_hex: "AABBCCDDEEFF00112233445566778899",
            digest: CebxDigestMethod::Sha256,
            cipher: CebxCipherMode::Aes128Ctr,
            admin_pwd: "adm12",
            user_pwd: "usr12",
            rights_xml: r#"<RightsObject Id="RO12"><Perm>1</Perm></RightsObject>"#,
            seg_desc_xml: "",
            pages: &[("Hello IV Prefix v1.2", "Page_1/Content.xml", None, None)],
            raw_page_mode: true,
        });
        let opts = PdfOptions {
            password: Some("usr12".to_string()),
            ..PdfOptions::default()
        };
        let (md, stats) = crate::convert_to_markdown(&raw, &opts).unwrap();
        assert_eq!(stats.page_count, 1);
        assert!(md.contains("Hello IV Prefix v1.2"), "md={}", md);
    }

    #[test]
    fn local_security_segmented_xda_sha1_and_cbc() {
        let seg_desc = r#"<SegmentDescription><SegmentMethod>Standard</SegmentMethod><SegmentTable><Segment SegID="1" PageRange="1"><Component>Doc_1/Page_1/Content.xml</Component></Segment><Segment SegID="2" PageRange="2" EncryptMethod="AES-128-CBC"/></SegmentTable></SegmentDescription>"#;
        let raw = build_encrypted_xda(TestXdaSpec {
            ver_maj: 1,
            ver_min: 2,
            doc_id_hex: "DEADBEEFCAFEBABE0123456789ABCDEF",
            digest: CebxDigestMethod::Sha1,
            cipher: CebxCipherMode::Aes128Ctr,
            admin_pwd: "seg-admin",
            user_pwd: "seg-user",
            rights_xml: r#"<RightsObject><Allow>All</Allow></RightsObject>"#,
            seg_desc_xml: seg_desc,
            pages: &[
                (
                    "Segment One CTR",
                    "Page_1/Content.xml",
                    Some(1),
                    Some(CebxCipherMode::Aes128Ctr),
                ),
                (
                    "Segment Two CBC",
                    "Page_2/Content.xml",
                    Some(2),
                    Some(CebxCipherMode::Aes128Cbc),
                ),
                ("Unsegmented Master", "Page_3/Content.xml", None, None),
            ],
            raw_page_mode: false,
        });
        let opts = PdfOptions {
            password: Some("seg-user".to_string()),
            ..PdfOptions::default()
        };
        let (md, stats) = crate::convert_to_markdown(&raw, &opts).unwrap();
        assert_eq!(stats.page_count, 3);
        assert!(md.contains("Segment One CTR"), "md={}", md);
        assert!(md.contains("Segment Two CBC"), "md={}", md);
        assert!(md.contains("Unsegmented Master"), "md={}", md);
    }

    #[test]
    fn local_security_empty_user_password_auto_unlocks() {
        let raw = build_encrypted_xda(TestXdaSpec {
            ver_maj: 1,
            ver_min: 1,
            doc_id_hex: "0102030405060708090A0B0C0D0E0F10",
            digest: CebxDigestMethod::Sha256,
            cipher: CebxCipherMode::Aes128Ctr,
            admin_pwd: "only-admin",
            user_pwd: "",
            rights_xml: r#"<RightsObject><Perm>1</Perm></RightsObject>"#,
            seg_desc_xml: "",
            pages: &[("Auto Unlocked Page", "Page_1/Content.xml", None, None)],
            raw_page_mode: false,
        });
        let info = inspect_cebx(&raw).unwrap();
        assert_eq!(
            info.pdf.as_ref().unwrap().encrypt_filter.as_deref(),
            Some("CEBX_LOCAL_SECURITY")
        );
        assert_eq!(info.pdf.as_ref().unwrap().page_count, 1);
        let (md, stats) = crate::convert_to_markdown(&raw, &PdfOptions::default()).unwrap();
        assert_eq!(stats.page_count, 1);
        assert!(md.contains("Auto Unlocked Page"), "md={}", md);
    }

    #[test]
    fn local_security_zip_cebx_v11_and_v12_roundtrip() {
        for (maj, min) in [(1u8, 1u8), (1u8, 2u8)] {
            let doc_id_hex = "FFEEDDCCBBAA99887766554433221100";
            let ver_code = ((maj as u16) << 8) | (min as u16);
            let main_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><__main Version="{}.{}" PhysicalModel="ZIP"><DocBody><DocInfo><DocID>{}</DocID></DocInfo><DocRoot>Doc_1/Document.xml</DocRoot><SecDescription><SecurityLoc>/Security.xml</SecurityLoc></SecDescription></DocBody></__main>"#,
                maj, min, doc_id_hex
            );
            let secret_r = [0x66u8; 32];
            let (sec_xml, ck) = build_test_local_security_xml(&TestSecuritySpec {
                doc_id_hex,
                version_major: maj,
                version_minor: min,
                digest_method: CebxDigestMethod::Sha256,
                encrypt_method: CebxCipherMode::Aes128Ctr,
                admin_pwd: "zip-admin",
                user_pwd: "zip-user",
                rights_xml: r#"<RightsObject><Perm>1</Perm></RightsObject>"#,
                segment_desc_xml: "",
                secret_r: &secret_r,
            });
            let doc_xml = sample_doc_xml(&[("ZIP", "Page_1/Content.xml")]);
            let pub_res = sample_public_res_xml();
            let page_xml = sample_page_xml("PageRes_1.xml");
            let page_res = sample_page_res_xml("ZIP Encrypted Hello");

            let doc_enc = encrypt_stream_with_key(
                &ck,
                CebxCipherMode::Aes128Ctr,
                ver_code,
                Some([0x12; 16]),
                &doc_xml,
            );
            let pub_enc = encrypt_stream_with_key(
                &ck,
                CebxCipherMode::Aes128Ctr,
                ver_code,
                Some([0x34; 16]),
                pub_res,
            );
            let page_enc = encrypt_stream_with_key(
                &ck,
                CebxCipherMode::Aes128Ctr,
                ver_code,
                Some([0x56; 16]),
                &page_xml,
            );
            let page_res_enc = encrypt_stream_with_key(
                &ck,
                CebxCipherMode::Aes128Ctr,
                ver_code,
                Some([0x78; 16]),
                &page_res,
            );

            let raw = build_test_zip(&[
                ("__main.xml", main_xml.as_bytes()),
                ("Security.xml", &sec_xml),
                ("Doc_1/Document.xml", &doc_enc),
                ("Doc_1/PublicRes.xml", &pub_enc),
                ("Doc_1/Page_1/Content.xml", &page_enc),
                ("Doc_1/Page_1/PageRes_1.xml", &page_res_enc),
            ]);

            let info = inspect_cebx(&raw).unwrap();
            assert_eq!(
                info.pdf.as_ref().unwrap().encrypt_filter.as_deref(),
                Some("CEBX_LOCAL_SECURITY")
            );
            let opts = PdfOptions {
                password: Some("zip-user".to_string()),
                ..PdfOptions::default()
            };
            let (md, stats) = crate::convert_to_markdown(&raw, &opts).unwrap();
            assert_eq!(stats.page_count, 1);
            assert!(
                md.contains("ZIP Encrypted Hello"),
                "v{}.{} md={}",
                maj,
                min,
                md
            );
        }
    }
}
