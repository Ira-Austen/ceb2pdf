use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as FmtWrite;

use anyhow::{Context, Result, bail};

use super::super::clusters::DecodedImage;
use super::super::xda::resolve_cebx_path;
use super::super::xml::{XmlNode, parse_cebx_xml};
use super::super::{CebxLoadedDoc, parse_box};
use super::PdfBuilder;
use super::geometry::Matrix;
use super::resources::{ResourceScope, parse_ttf_metrics};
use crate::pdf::{PdfOptions, PdfStats};
use crate::toc::{build_pdf_outline_dicts, build_toc_tree, pdf_utf16be_hex_string};
use crate::zlib_util::{DEFAULT_MAX_VERIFY_BYTES, verify_flate_bounded, zlib_compress};

fn build_tounicode_cmap_from_pairs(pairs: &[(u16, char)]) -> String {
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <0000> <FFFF>\n\
         endcodespacerange\n",
    );
    for chunk in pairs.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(cid, ch) in chunk {
            let mut dst_hex = String::new();
            for u in ch.encode_utf16(&mut [0u16; 2]).iter() {
                let _ = write!(&mut dst_hex, "{:04X}", u);
            }
            let _ = writeln!(cmap, "<{:04X}> <{}>", cid, dst_hex);
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str(
        "endcmap\n\
         CMapName currentdict /CMap defineresource pop\n\
         end\n\
         end\n",
    );
    cmap
}

pub(super) struct PdfObjWriter {
    objects: Vec<Option<Vec<u8>>>,
}

impl PdfObjWriter {
    pub(super) fn new() -> Self {
        Self {
            objects: vec![None], // index 0 unused (object 0 is free)
        }
    }

    pub(super) fn alloc(&mut self) -> u32 {
        let id = self.objects.len() as u32;
        self.objects.push(None);
        id
    }

    pub(super) fn set(&mut self, id: u32, body: Vec<u8>) {
        self.objects[id as usize] = Some(body);
    }

    pub(super) fn push(&mut self, body: Vec<u8>) -> u32 {
        let id = self.alloc();
        self.set(id, body);
        id
    }

    pub(super) fn push_stream(&mut self, dict: &str, data: &[u8]) -> u32 {
        let mut buf = Vec::with_capacity(dict.len() + data.len() + 64);
        buf.extend_from_slice(
            format!("<< {} /Length {} >>\nstream\n", dict, data.len()).as_bytes(),
        );
        buf.extend_from_slice(data);
        buf.extend_from_slice(b"\nendstream");
        self.push(buf)
    }

    pub(super) fn serialize(&self) -> Vec<u8> {
        let est_bytes: usize = self
            .objects
            .iter()
            .filter_map(|o| o.as_ref())
            .map(|b| b.len() + 24)
            .sum::<usize>()
            + self.objects.len() * 20
            + 128;
        let mut out = Vec::with_capacity(est_bytes);
        out.extend_from_slice(b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n");
        let mut offsets = vec![0usize; self.objects.len()];
        for (id, body_opt) in self.objects.iter().enumerate().skip(1) {
            offsets[id] = out.len();
            let body = body_opt.as_deref().unwrap_or(b"null");
            out.extend_from_slice(format!("{} 0 obj\n", id).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", self.objects.len()).as_bytes(),
        );
        for off in &offsets[1..] {
            out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        let trailer = format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{}\n%%EOF\n",
            self.objects.len(),
            xref_pos
        );
        out.extend_from_slice(trailer.as_bytes());
        out
    }
}

pub(crate) fn build_pdf_from_cebx(
    doc: &CebxLoadedDoc,
    opts: &PdfOptions,
) -> Result<(Vec<u8>, PdfStats)> {
    // Load document-level PublicRes files and TemplatePage entries (with their own paths).
    let mut public_res_xmls: Vec<(String, XmlNode)> = Vec::new();
    let mut templates: HashMap<String, (String, XmlNode)> = HashMap::new();
    if let Some(common) = doc.doc_xml.child("CommonData") {
        for pr in common.children_named("PublicRes") {
            let path = resolve_cebx_path(&doc.doc_root_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&path)
                && let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas)
            {
                public_res_xmls.push((path, xml));
            }
        }
        for tp in common.children_named("TemplatePage") {
            if let (Some(id), Some(loc)) = (tp.attr("ID"), tp.attr("BaseLoc")) {
                let path = resolve_cebx_path(&doc.doc_root_path, loc);
                if let Some(bytes) = doc.archive.get(&path)
                    && let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas)
                {
                    templates.insert(id.to_string(), (path, xml));
                }
            }
        }
    }

    let mut public_scope = ResourceScope::new(None);
    for (p, xml) in &public_res_xmls {
        public_scope.ingest(xml, p);
    }

    // Pre-parse each TemplatePage's own `<PageRes>` so template-local fonts/images/paths resolve.
    let mut template_res_xmls: HashMap<String, Vec<(String, XmlNode)>> = HashMap::new();
    for (tid, (tpl_path, tpl_xml)) in &templates {
        let mut list = Vec::new();
        for pr in tpl_xml.children_named("PageRes") {
            let path = resolve_cebx_path(tpl_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&path)
                && let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas)
            {
                list.push((path, xml));
            }
        }
        template_res_xmls.insert(tid.clone(), list);
    }

    let mut builder = PdfBuilder::new(&doc.archive, doc.unit_scale, opts.normalize_fonts);

    struct RenderedPage {
        w_pt: f64,
        h_pt: f64,
        z_stream: Vec<u8>,
        used_fonts: BTreeSet<usize>,
        used_images: BTreeSet<usize>,
        used_gs: BTreeSet<String>,
    }

    let mut flate_verified = 0usize;
    let mut jpeg_verified = 0usize;
    let mut stream_count = 0usize;

    let mut rendered_pages = Vec::with_capacity(doc.page_paths.len());
    for (tpl_id_opt, page_path) in &doc.page_paths {
        let Some(page_bytes) = doc.archive.get(page_path) else {
            continue;
        };
        let page_xml = parse_cebx_xml(page_bytes, &doc.schemas)
            .with_context(|| format!("Failed to parse CEBX page {}", page_path))?;

        let box4 = page_xml
            .child("Area")
            .and_then(|a| a.child("PhysicalBox"))
            .and_then(|pb| parse_box(&pb.text))
            .unwrap_or(doc.default_box);
        let w_pt = box4[2] * doc.unit_scale;
        let h_pt = box4[3] * doc.unit_scale;

        let mut page_res_xmls: Vec<(String, XmlNode)> = Vec::new();
        for pr in page_xml.children_named("PageRes") {
            let path = resolve_cebx_path(page_path, pr.text.trim());
            if let Some(bytes) = doc.archive.get(&path)
                && let Ok(xml) = parse_cebx_xml(bytes, &doc.schemas)
            {
                page_res_xmls.push((path, xml));
            }
        }

        let mut page_scope = ResourceScope::new(Some(&public_scope));
        for (p, xml) in &page_res_xmls {
            page_scope.ingest(xml, p);
        }

        let mut content = String::new();
        let mut used_fonts = BTreeSet::new();
        let mut used_images = BTreeSet::new();
        let mut used_gs = BTreeSet::new();
        let mut emit_buf = super::PageEmitBuf {
            page_h_pt: h_pt,
            out: &mut content,
            used_fonts: &mut used_fonts,
            used_images: &mut used_images,
            used_gs: &mut used_gs,
        };

        // Optional template background using template's own PageRes scope (inheriting public_scope).
        let effective_tpl = page_xml.attr("Template").or(tpl_id_opt.as_deref());
        if let Some(tid) = effective_tpl
            && let Some((_, tpl_xml)) = templates.get(tid)
            && let Some(tc) = tpl_xml.child("Content")
        {
            let mut tpl_scope = ResourceScope::new(Some(&public_scope));
            if let Some(tlist) = template_res_xmls.get(tid) {
                for (p, xml) in tlist {
                    tpl_scope.ingest(xml, p);
                }
            }
            builder.render_content_node(tc, &tpl_scope, &Matrix::identity(), &mut emit_buf, 0);
        }

        if let Some(pc) = page_xml.child("Content") {
            builder.render_content_node(pc, &page_scope, &Matrix::identity(), &mut emit_buf, 0);
        }

        // Compress each page stream immediately to avoid keeping all uncompressed streams in RAM.
        let z_stream = zlib_compress(content.as_bytes())?;
        if opts.verify_streams {
            verify_flate_bounded(&z_stream, DEFAULT_MAX_VERIFY_BYTES)?;
            flate_verified += 1;
        }
        stream_count += 1;
        rendered_pages.push(RenderedPage {
            w_pt,
            h_pt,
            z_stream,
            used_fonts,
            used_images,
            used_gs,
        });
    }

    // Reserve fixed header objects: 1=Catalog, 2=Pages, 3=Info
    let mut writer = PdfObjWriter::new();
    let catalog_id = writer.alloc(); // 1
    let pages_id = writer.alloc(); // 2
    let info_id = writer.alloc(); // 3
    debug_assert_eq!(catalog_id, 1);
    debug_assert_eq!(pages_id, 2);
    debug_assert_eq!(info_id, 3);

    // Emit Info dict
    let mut info_parts = Vec::new();
    if let Some(ref t) = doc.title {
        info_parts.push(format!("/Title {}", pdf_utf16be_hex_string(t)));
    }
    if let Some(ref a) = doc.author {
        info_parts.push(format!("/Author {}", pdf_utf16be_hex_string(a)));
    }
    let producer = doc.creator.as_deref().unwrap_or("ceb2pdf");
    info_parts.push(format!("/Producer {}", pdf_utf16be_hex_string(producer)));
    writer.set(
        info_id,
        format!("<< {} >>", info_parts.join(" ")).into_bytes(),
    );

    // Emit ExtGState objects
    let mut gs_obj_ids: HashMap<String, u32> = HashMap::new();
    for (idx, &(fq, sq)) in builder.ext_gstates.iter().enumerate() {
        let mut dict = String::from("<< /Type /ExtGState");
        if let Some(a) = fq {
            let _ = write!(&mut dict, " /ca {:.4}", a as f64 / 255.0);
        }
        if let Some(a) = sq {
            let _ = write!(&mut dict, " /CA {:.4}", a as f64 / 255.0);
        }
        dict.push_str(" >>");
        let id = writer.push(dict.into_bytes());
        gs_obj_ids.insert(format!("GS{}", idx + 1), id);
    }

    // Emit Image XObjects
    let mut img_obj_ids = Vec::with_capacity(builder.images.len());
    for img in &builder.images {
        let id = match &img.decoded {
            DecodedImage::Jpeg {
                width,
                height,
                components,
                data,
            } => {
                let cs = match components {
                    1 => "/DeviceGray",
                    4 => "/DeviceCMYK",
                    _ => "/DeviceRGB",
                };
                if opts.verify_streams {
                    if !data.starts_with(&[0xFF, 0xD8]) {
                        bail!("JPEG stream verification failed for {}", img.pdf_name);
                    }
                    jpeg_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {} /BitsPerComponent 8 /Filter /DCTDecode",
                        width, height, cs
                    ),
                    data,
                )
            }
            DecodedImage::Rgb8 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Gray8 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Gray1 {
                width,
                height,
                data,
            } => {
                let z = zlib_compress(data)?;
                if opts.verify_streams {
                    verify_flate(&z)?;
                    flate_verified += 1;
                }
                stream_count += 1;
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /FlateDecode",
                        width, height
                    ),
                    &z,
                )
            }
            DecodedImage::Rgba8 {
                width,
                height,
                rgb,
                alpha,
            } => {
                let za = zlib_compress(alpha)?;
                let zr = zlib_compress(rgb)?;
                if opts.verify_streams {
                    verify_flate(&za)?;
                    verify_flate(&zr)?;
                    flate_verified += 2;
                }
                stream_count += 2;
                let smask_id = writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
                        width, height
                    ),
                    &za,
                );
                writer.push_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask {} 0 R /Filter /FlateDecode",
                        width, height, smask_id
                    ),
                    &zr,
                )
            }
        };
        img_obj_ids.push(id);
    }

    // Emit Font objects
    let mut font_obj_ids = Vec::with_capacity(builder.fonts.len());
    let mut font_display_names = Vec::with_capacity(builder.fonts.len());
    for font in &builder.fonts {
        font_display_names.push(font.base_font.clone());
        let flags = 4u32 | if font.is_italic { 64 } else { 0 };
        let stem_v = if font.is_bold { 120 } else { 80 };

        let type0_id = if let Some(ref emb) = font.embedded {
            let z_ttf = zlib_compress(&emb.ttf_data)?;
            if opts.verify_streams {
                verify_flate(&z_ttf)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let ff2_id = writer.push_stream(
                &format!("/Length1 {} /Filter /FlateDecode", emb.ttf_data.len()),
                &z_ttf,
            );
            let metrics = parse_ttf_metrics(&emb.ttf_data);
            let (bbox_str, asc, desc, upem) = match metrics {
                Some(ref m) => {
                    let k = 1000.0 / m.units_per_em;
                    (
                        format!(
                            "[{} {} {} {}]",
                            (m.bbox[0] as f64 * k).round() as i32,
                            (m.bbox[1] as f64 * k).round() as i32,
                            (m.bbox[2] as f64 * k).round() as i32,
                            (m.bbox[3] as f64 * k).round() as i32
                        ),
                        (m.ascent as f64 * k).round() as i32,
                        (m.descent as f64 * k).round() as i32,
                        m.units_per_em,
                    )
                }
                None => ("[-200 -200 1200 900]".to_string(), 859, -141, 1000.0),
            };
            let fd_id = writer.push(
                format!(
                    "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox {} /ItalicAngle {} /Ascent {} /Descent {} /CapHeight {} /StemV {} /FontFile2 {} 0 R >>",
                    font.base_font,
                    flags,
                    bbox_str,
                    if font.is_italic { -12 } else { 0 },
                    asc,
                    desc,
                    asc,
                    stem_v,
                    ff2_id
                )
                .into_bytes(),
            );

            let mut w_entries = String::new();
            if let Some(ref m) = metrics
                && !m.widths.is_empty()
            {
                let k = 1000.0 / upem;
                for &gid in emb.used_gids.keys() {
                    let raw_w = m
                        .widths
                        .get(gid as usize)
                        .or_else(|| m.widths.last())
                        .copied()
                        .unwrap_or(1000);
                    let _ = write!(
                        &mut w_entries,
                        "{} [{}] ",
                        gid,
                        (raw_w as f64 * k).round() as i32
                    );
                }
            }
            let w_clause = if w_entries.is_empty() {
                String::new()
            } else {
                format!(" /W [ {}]", w_entries)
            };
            let cid_id = writer.push(
                format!(
                    "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /CIDToGIDMap /Identity /DW 1000{} >>",
                    font.base_font, fd_id, w_clause
                )
                .into_bytes(),
            );

            let pairs: Vec<(u16, char)> = emb.used_gids.iter().map(|(&g, &c)| (g, c)).collect();
            let cmap = build_tounicode_cmap_from_pairs(&pairs);
            let z_cmap = zlib_compress(cmap.as_bytes())?;
            if opts.verify_streams {
                verify_flate(&z_cmap)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let tu_id = writer.push_stream("/Filter /FlateDecode", &z_cmap);

            writer.push(
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>",
                    font.base_font, cid_id, tu_id
                )
                .into_bytes(),
            )
        } else {
            let fd_id = writer.push(
                format!(
                    "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox [-200 -220 1200 950] /ItalicAngle {} /Ascent 859 /Descent -141 /CapHeight 800 /StemV {} >>",
                    font.base_font,
                    flags,
                    if font.is_italic { -12 } else { 0 },
                    stem_v
                )
                .into_bytes(),
            );
            let cid_id = writer.push(
                format!(
                    "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 4 >> /FontDescriptor {} 0 R /DW 1000 /W [ 1 95 500 ] >>",
                    font.base_font, fd_id
                )
                .into_bytes(),
            );
            let mut pairs = Vec::new();
            for &ch in &font.used_chars {
                let mut buf = [0u16; 2];
                let enc = ch.encode_utf16(&mut buf);
                if enc.len() == 1 {
                    pairs.push((enc[0], ch));
                }
            }
            let cmap = build_tounicode_cmap_from_pairs(&pairs);
            let z_cmap = zlib_compress(cmap.as_bytes())?;
            if opts.verify_streams {
                verify_flate(&z_cmap)?;
                flate_verified += 1;
            }
            stream_count += 1;
            let tu_id = writer.push_stream("/Filter /FlateDecode", &z_cmap);

            writer.push(
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /UniGB-UTF16-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>",
                    font.base_font, cid_id, tu_id
                )
                .into_bytes(),
            )
        };
        font_obj_ids.push(type0_id);
    }

    // Emit Page objects + Contents streams
    let mut page_obj_ids = Vec::with_capacity(rendered_pages.len());
    let mut page_heights = Vec::with_capacity(rendered_pages.len());
    let font_pdf_names: Vec<String> = builder.fonts.iter().map(|f| f.pdf_name.clone()).collect();
    let img_pdf_names: Vec<String> = builder.images.iter().map(|i| i.pdf_name.clone()).collect();
    // Release builder's image/font caches before serializing the final PDF.
    drop(builder);

    for rp in rendered_pages {
        let content_id = writer.push_stream("/Filter /FlateDecode", &rp.z_stream);

        let mut res_parts = Vec::new();
        if !rp.used_fonts.is_empty() {
            let mut d = String::from("/Font <<");
            for &fi in &rp.used_fonts {
                let _ = write!(&mut d, " /{} {} 0 R", font_pdf_names[fi], font_obj_ids[fi]);
            }
            d.push_str(" >>");
            res_parts.push(d);
        }
        if !rp.used_images.is_empty() {
            let mut d = String::from("/XObject <<");
            for &ii in &rp.used_images {
                let _ = write!(&mut d, " /{} {} 0 R", img_pdf_names[ii], img_obj_ids[ii]);
            }
            d.push_str(" >>");
            res_parts.push(d);
        }
        if !rp.used_gs.is_empty() {
            let mut d = String::from("/ExtGState <<");
            for gs_name in &rp.used_gs {
                if let Some(&gid) = gs_obj_ids.get(gs_name) {
                    let _ = write!(&mut d, " /{} {} 0 R", gs_name, gid);
                }
            }
            d.push_str(" >>");
            res_parts.push(d);
        }

        let page_id = writer.push(
            format!(
                "<< /Type /Page /Parent {} 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources << {} >> /Contents {} 0 R >>",
                pages_id,
                rp.w_pt,
                rp.h_pt,
                res_parts.join(" "),
                content_id
            )
            .into_bytes(),
        );
        page_obj_ids.push(page_id);
        page_heights.push(rp.h_pt);
    }

    let kids: Vec<String> = page_obj_ids
        .iter()
        .map(|id| format!("{} 0 R", id))
        .collect();
    writer.set(
        pages_id,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            page_obj_ids.len()
        )
        .into_bytes(),
    );

    // Optional TOC /Outlines
    let mut toc_embedded = 0usize;
    let outlines_ref = if opts.embed_toc && !doc.toc_entries.is_empty() {
        let tree = build_toc_tree(&doc.toc_entries);
        let mut next_id = writer.objects.len() as u32;
        if let Some((root_id, objs)) =
            build_pdf_outline_dicts(&tree, &page_obj_ids, &page_heights, &mut next_id)
        {
            while (writer.objects.len() as u32) < next_id {
                writer.alloc();
            }
            for (oid, body) in objs {
                writer.set(oid, body);
            }
            toc_embedded = doc.toc_entries.len();
            format!(" /Outlines {} 0 R /PageMode /UseOutlines", root_id)
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    writer.set(
        catalog_id,
        format!(
            "<< /Type /Catalog /Pages {} 0 R{} >>",
            pages_id, outlines_ref
        )
        .into_bytes(),
    );

    let pdf_bytes = writer.serialize();
    let stats = PdfStats {
        pdf_version: format!("%PDF-1.5 (CEBX {})", doc.archive.physical_model),
        encrypt_filter: None,
        object_count: writer.objects.len().saturating_sub(1),
        stream_count,
        page_count: page_obj_ids.len(),
        flate_verified,
        jpeg_verified,
        stamps_embedded: 0,
        stamp_placements: Vec::new(),
        toc_entries_embedded: toc_embedded,
        fonts: font_display_names,
    };
    Ok((pdf_bytes, stats))
}

pub(super) fn verify_flate(z: &[u8]) -> Result<()> {
    verify_flate_bounded(z, DEFAULT_MAX_VERIFY_BYTES)
        .context("FlateDecode stream verification failed")
}
