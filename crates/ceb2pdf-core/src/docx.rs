use std::fmt::Write as FmtWrite;
use std::io::{Cursor, Write};

use anyhow::Result;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::layout::{
    DocumentLayout, FloatingSeal, FooterConfig, FooterMode, ImageFormat, PageElement,
    ParagraphBlock, TableBlock, TextAlign,
};

#[derive(Debug, Clone)]
pub struct DocxOptions {
    pub preserve_page_breaks: bool,
}

impl Default for DocxOptions {
    fn default() -> Self {
        Self {
            preserve_page_breaks: true,
        }
    }
}

/// Generate a standards-compliant, layout-faithful, fully editable OOXML `.docx` document in pure Rust.
pub fn build_docx(layout: &DocumentLayout, opts: &DocxOptions) -> Result<Vec<u8>> {
    let mut media_files: Vec<(String, String, &[u8])> = Vec::new(); // (rId, filename, bytes)
    let mut body_xml = String::with_capacity(48 * 1024);

    let mut has_jpg = false;
    let mut has_png = false;
    let mut ended_with_table = false;
    let mut emitted_first_sect = false;

    let m_footer = (layout.footer.distance_from_bottom_pt * 20.0).round() as u32;

    let mut footer_parts: Vec<(&'static str, &'static str, &'static str, String)> = Vec::new();
    let use_even_odd = matches!(
        layout.footer.mode,
        FooterMode::AlternatingRightLeft | FooterMode::AlternatingLeftRight
    );

    match layout.footer.mode {
        FooterMode::None => {}
        FooterMode::Uniform(align) => {
            footer_parts.push((
                "rIdFooterOdd",
                "footer1.xml",
                "default",
                build_footer_xml(&layout.footer, align),
            ));
        }
        FooterMode::AlternatingRightLeft => {
            footer_parts.push((
                "rIdFooterOdd",
                "footer_odd.xml",
                "default",
                build_footer_xml(&layout.footer, TextAlign::Right),
            ));
            footer_parts.push((
                "rIdFooterEven",
                "footer_even.xml",
                "even",
                build_footer_xml(&layout.footer, TextAlign::Left),
            ));
        }
        FooterMode::AlternatingLeftRight => {
            footer_parts.push((
                "rIdFooterOdd",
                "footer_odd.xml",
                "default",
                build_footer_xml(&layout.footer, TextAlign::Left),
            ));
            footer_parts.push((
                "rIdFooterEven",
                "footer_even.xml",
                "even",
                build_footer_xml(&layout.footer, TextAlign::Right),
            ));
        }
    }

    if layout.footer.suppress_first_page && !footer_parts.is_empty() {
        footer_parts.push((
            "rIdFooterFirst",
            "footer_first.xml",
            "first",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<w:ftr xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:p/></w:ftr>\n"
                .to_string(),
        ));
    }

    let mut footer_refs = String::new();
    for (rid, _, ref_type, _) in &footer_parts {
        let _ = write!(
            &mut footer_refs,
            "<w:footerReference w:type=\"{}\" r:id=\"{}\"/>",
            ref_type, rid
        );
    }
    let title_pg = if layout.footer.suppress_first_page && !footer_parts.is_empty() {
        "<w:titlePg/>"
    } else {
        ""
    };

    let format_sect_pr = |w_pt: f64, h_pt: f64, include_title_pg: bool| -> String {
        let pw = (w_pt * 20.0).round() as u32;
        let ph = (h_pt * 20.0).round() as u32;
        let is_landscape = w_pt > h_pt;
        let orient_attr = if is_landscape {
            " w:orient=\"landscape\""
        } else {
            ""
        };
        let (ml, mr, mt, mb) = if is_landscape {
            // Generous horizontal room for wide landscape tables.
            let lr = (layout.margins.left_pt.min(54.0) * 20.0).round() as u32;
            let tb = (layout.margins.bottom_pt.min(54.0) * 20.0).round() as u32;
            (lr, lr, tb, tb)
        } else {
            (
                (layout.margins.left_pt * 20.0).round() as u32,
                (layout.margins.right_pt * 20.0).round() as u32,
                (layout.margins.top_pt * 20.0).round() as u32,
                (layout.margins.bottom_pt * 20.0).round() as u32,
            )
        };
        let tp = if include_title_pg { title_pg } else { "" };
        format!(
            "<w:sectPr>{footer_refs}<w:pgSz w:w=\"{pw}\" w:h=\"{ph}\"{orient_attr}/><w:pgMar w:top=\"{mt}\" w:right=\"{mr}\" w:bottom=\"{mb}\" w:left=\"{ml}\" w:header=\"720\" w:footer=\"{m_footer}\" w:gutter=\"0\"/>{tp}</w:sectPr>"
        )
    };

    for (page_idx, page) in layout.pages.iter().enumerate() {
        if page_idx > 0 {
            let prev = &layout.pages[page_idx - 1];
            let size_changed = (page.width_pt - prev.width_pt).abs() > 20.0
                || (page.height_pt - prev.height_pt).abs() > 20.0;
            if size_changed {
                let include_title_pg = !emitted_first_sect;
                emitted_first_sect = true;
                let prev_sect = format_sect_pr(prev.width_pt, prev.height_pt, include_title_pg);
                let _ = writeln!(
                    &mut body_xml,
                    "<w:p><w:pPr><w:spacing w:before=\"0\" w:after=\"0\" w:line=\"20\" w:lineRule=\"exact\"/>{prev_sect}</w:pPr></w:p>"
                );
                ended_with_table = false;
            } else if opts.preserve_page_breaks && prev.explicit_break_after {
                body_xml.push_str("<w:p><w:pPr><w:spacing w:before=\"0\" w:after=\"0\" w:line=\"20\" w:lineRule=\"exact\"/></w:pPr><w:r><w:br w:type=\"page\"/></w:r></w:p>\n");
                ended_with_table = false;
            }
        }

        // Pre-render floating page-anchored electronic seals (`<wp:anchor>` In Front of Text).
        let mut floating_runs = String::new();
        for seal in &page.floating_seals {
            has_png = true;
            let img_idx = media_files.len() + 1;
            let rid = format!("rIdImg{}", img_idx);
            let filename = format!("image{}.png", img_idx);
            media_files.push((rid.clone(), filename, seal.bytes.as_slice()));
            append_floating_seal_run(&mut floating_runs, img_idx, &rid, seal);
        }
        let mut attached_seals = floating_runs.is_empty();

        for elem in &page.elements {
            match elem {
                PageElement::Paragraph(para) => {
                    write_paragraph_xml(
                        &mut body_xml,
                        para,
                        layout.char_scale_pct,
                        &floating_runs,
                        &mut attached_seals,
                        None,
                    );
                    ended_with_table = false;
                }
                PageElement::Table(tbl) => {
                    let max_w_pt =
                        (page.width_pt - layout.margins.left_pt - layout.margins.right_pt)
                            .max(200.0);
                    write_grid_table_xml(
                        &mut body_xml,
                        tbl,
                        max_w_pt,
                        layout.char_scale_pct,
                        &floating_runs,
                        &mut attached_seals,
                    );
                    ended_with_table = true;
                }
                PageElement::BottomRuledBox(box_blk) => {
                    let tbl_w_pt =
                        (page.width_pt - layout.margins.left_pt - layout.margins.right_pt)
                            .max(240.0);
                    let tbl_w_twips = (tbl_w_pt * 20.0).round() as u32;
                    let top_sz = (box_blk.top_rule_pt * 8.0).round().clamp(6.0, 24.0) as u32;
                    let mid_sz = (box_blk.middle_rule_pt * 8.0).round().clamp(4.0, 16.0) as u32;
                    let bot_sz = (box_blk.bottom_rule_pt * 8.0).round().clamp(6.0, 24.0) as u32;
                    let tab_override = Some((tbl_w_pt - 14.0).max(200.0));

                    let _ = write!(
                        &mut body_xml,
                        "<w:tbl>\n\
  <w:tblPr>\n\
    <w:tblpPr w:leftFromText=\"0\" w:rightFromText=\"0\" w:topFromText=\"180\" w:bottomFromText=\"0\" w:vertAnchor=\"margin\" w:horzAnchor=\"margin\" w:tblpXSpec=\"center\" w:tblpYSpec=\"bottom\"/>\n\
    <w:tblOverlap w:val=\"never\"/>\n\
    <w:tblW w:w=\"{tbl_w_twips}\" w:type=\"dxa\"/>\n\
    <w:tblBorders>\n\
      <w:top w:val=\"single\" w:sz=\"{top_sz}\" w:space=\"0\" w:color=\"000000\"/>\n\
      <w:left w:val=\"none\"/>\n\
      <w:bottom w:val=\"single\" w:sz=\"{bot_sz}\" w:space=\"0\" w:color=\"000000\"/>\n\
      <w:right w:val=\"none\"/>\n\
      <w:insideH w:val=\"single\" w:sz=\"{mid_sz}\" w:space=\"0\" w:color=\"000000\"/>\n\
      <w:insideV w:val=\"none\"/>\n\
    </w:tblBorders>\n\
    <w:tblCellMar>\n\
      <w:top w:w=\"50\" w:type=\"dxa\"/>\n\
      <w:bottom w:w=\"50\" w:type=\"dxa\"/>\n\
      <w:left w:w=\"0\" w:type=\"dxa\"/>\n\
      <w:right w:w=\"0\" w:type=\"dxa\"/>\n\
    </w:tblCellMar>\n\
    <w:tblLayout w:type=\"fixed\"/>\n\
  </w:tblPr>\n\
  <w:tblGrid><w:gridCol w:w=\"{tbl_w_twips}\"/></w:tblGrid>\n"
                    );
                    for row in &box_blk.rows {
                        let _ = writeln!(
                            &mut body_xml,
                            "  <w:tr><w:trPr><w:cantSplit/></w:trPr><w:tc><w:tcPr><w:tcW w:w=\"{tbl_w_twips}\" w:type=\"dxa\"/></w:tcPr>"
                        );
                        if row.is_empty() {
                            body_xml.push_str("<w:p/>");
                        } else {
                            for para in row {
                                write_paragraph_xml(
                                    &mut body_xml,
                                    para,
                                    layout.char_scale_pct,
                                    &floating_runs,
                                    &mut attached_seals,
                                    tab_override,
                                );
                            }
                        }
                        body_xml.push_str("  </w:tc></w:tr>\n");
                    }
                    body_xml.push_str("</w:tbl>\n");
                    ended_with_table = true;
                }
                PageElement::HorizontalRule(hr) => {
                    let before_twips = (hr.space_before_pt * 20.0).round() as u32;
                    let sz_eighths = (hr.thickness_pt * 8.0).round().clamp(4.0, 24.0) as u32;
                    let _ = write!(
                        &mut body_xml,
                        "<w:p><w:pPr><w:pBdr><w:bottom w:val=\"single\" w:sz=\"{sz_eighths}\" w:space=\"1\" w:color=\"000000\"/></w:pBdr><w:spacing w:before=\"{before_twips}\" w:after=\"40\" w:line=\"40\" w:lineRule=\"exact\"/></w:pPr>"
                    );
                    if !attached_seals {
                        body_xml.push_str(&floating_runs);
                        attached_seals = true;
                    }
                    body_xml.push_str("</w:p>\n");
                    ended_with_table = false;
                }
                PageElement::Image(img) => {
                    let img_idx = media_files.len() + 1;
                    let rid = format!("rIdImg{}", img_idx);
                    let ext = match img.format {
                        ImageFormat::Jpeg => {
                            has_jpg = true;
                            "jpg"
                        }
                        ImageFormat::Png => {
                            has_png = true;
                            "png"
                        }
                    };
                    let filename = format!("image{}.{}", img_idx, ext);
                    media_files.push((rid.clone(), filename, img.bytes.as_slice()));

                    let max_w_pt =
                        (page.width_pt - layout.margins.left_pt - layout.margins.right_pt)
                            .max(200.0);
                    let scale = if img.width_pt > max_w_pt {
                        max_w_pt / img.width_pt
                    } else {
                        1.0
                    };
                    let cx = ((img.width_pt * scale) * 12700.0).round() as u64;
                    let cy = ((img.height_pt * scale) * 12700.0).round() as u64;
                    let before_twips = (img.space_before_pt * 20.0).round() as u32;
                    let jc = match img.align {
                        TextAlign::Center => "center",
                        TextAlign::Right => "right",
                        TextAlign::Left => "left",
                    };
                    let alt_esc = xml_escape(&img.alt_text);

                    let _ = write!(
                        &mut body_xml,
                        "<w:p><w:pPr><w:spacing w:before=\"{before_twips}\" w:after=\"0\"/><w:jc w:val=\"{jc}\"/></w:pPr>"
                    );
                    if !attached_seals {
                        body_xml.push_str(&floating_runs);
                        attached_seals = true;
                    }
                    let _ = writeln!(
                        &mut body_xml,
                        "<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{img_idx}\" name=\"Picture {img_idx}\" descr=\"{alt_esc}\"/><a:graphic xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:nvPicPr><pic:cNvPr id=\"{img_idx}\" name=\"Picture {img_idx}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"
                    );
                    ended_with_table = false;
                }
            }
        }

        if !attached_seals {
            body_xml.push_str("<w:p>");
            body_xml.push_str(&floating_runs);
            body_xml.push_str("</w:p>\n");
            ended_with_table = false;
        }
    }

    // OOXML requires a <w:p> immediately before <w:sectPr> if the body ends with <w:tbl>.
    if ended_with_table {
        body_xml.push_str("<w:p><w:pPr><w:spacing w:before=\"0\" w:after=\"0\" w:line=\"20\" w:lineRule=\"exact\"/></w:pPr></w:p>\n");
    }

    let (last_w_pt, last_h_pt) = layout
        .pages
        .last()
        .map(|p| (p.width_pt, p.height_pt))
        .unwrap_or((595.3, 841.9));
    let trailing_sect_pr = format_sect_pr(last_w_pt, last_h_pt, !emitted_first_sect);

    const DOC_XML_PREFIX: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\">\n\
<w:body>\n";

    let mut content_types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
  <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\n\
  <Default Extension=\"xml\" ContentType=\"application/xml\"/>\n",
    );
    if has_jpg {
        content_types.push_str("  <Default Extension=\"jpg\" ContentType=\"image/jpeg\"/>\n");
    }
    if has_png {
        content_types.push_str("  <Default Extension=\"png\" ContentType=\"image/png\"/>\n");
    }
    content_types.push_str(
        "  <Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\n\
  <Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>\n\
  <Override PartName=\"/word/settings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml\"/>\n",
    );
    for (_, filename, _, _) in &footer_parts {
        let _ = writeln!(
            &mut content_types,
            "  <Override PartName=\"/word/{}\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml\"/>",
            filename
        );
    }
    content_types.push_str("</Types>\n");

    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
  <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\n\
</Relationships>\n";

    let mut doc_rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
  <Relationship Id=\"rIdStyles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\n\
  <Relationship Id=\"rIdSettings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings\" Target=\"settings.xml\"/>\n",
    );
    for (rid, filename, _, _) in &footer_parts {
        let _ = writeln!(
            &mut doc_rels,
            "  <Relationship Id=\"{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer\" Target=\"{}\"/>",
            rid, filename
        );
    }
    for (rid, filename, _) in &media_files {
        let _ = writeln!(
            &mut doc_rels,
            "  <Relationship Id=\"{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" Target=\"media/{}\"/>",
            rid, filename
        );
    }
    doc_rels.push_str("</Relationships>\n");

    let even_odd_tag = if use_even_odd {
        "  <w:evenAndOddHeaders/>\n"
    } else {
        ""
    };
    let settings_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<w:settings xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\n\
{even_odd_tag}\
  <w:defaultTabStop w:val=\"420\"/>\n\
  <w:characterSpacingControl w:val=\"compressPunctuation\"/>\n\
</w:settings>\n"
    );

    // Build styles.xml dynamically from the document's inferred dominant body font & size.
    let body_font_esc = xml_escape(&layout.body_font_name);
    let body_sz = (layout.body_font_size_pt * 2.0).round().clamp(16.0, 48.0) as u32;
    let h1_sz = (layout.body_font_size_pt * 1.45 * 2.0)
        .round()
        .clamp(28.0, 64.0) as u32;
    let h2_sz = (layout.body_font_size_pt * 1.15 * 2.0)
        .round()
        .clamp(22.0, 48.0) as u32;
    let h3_sz = (layout.body_font_size_pt * 1.05 * 2.0)
        .round()
        .clamp(20.0, 40.0) as u32;

    let styles_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\n\
  <w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\">\n\
    <w:name w:val=\"Normal\"/>\n\
    <w:pPr><w:widowControl w:val=\"0\"/><w:overflowPunct/><w:autoSpaceDE w:val=\"0\"/><w:autoSpaceDN w:val=\"0\"/><w:snapToGrid w:val=\"0\"/></w:pPr>\n\
    <w:rPr><w:rFonts w:ascii=\"{body_font_esc}\" w:hAnsi=\"{body_font_esc}\" w:eastAsia=\"{body_font_esc}\"/><w:sz w:val=\"{body_sz}\"/><w:szCs w:val=\"{body_sz}\"/></w:rPr>\n\
  </w:style>\n\
  <w:style w:type=\"paragraph\" w:styleId=\"Heading1\">\n\
    <w:name w:val=\"heading 1\"/><w:basedOn w:val=\"Normal\"/>\n\
    <w:pPr><w:outlineLvl w:val=\"0\"/></w:pPr>\n\
    <w:rPr><w:sz w:val=\"{h1_sz}\"/><w:szCs w:val=\"{h1_sz}\"/></w:rPr>\n\
  </w:style>\n\
  <w:style w:type=\"paragraph\" w:styleId=\"Heading2\">\n\
    <w:name w:val=\"heading 2\"/><w:basedOn w:val=\"Normal\"/>\n\
    <w:pPr><w:outlineLvl w:val=\"1\"/></w:pPr>\n\
    <w:rPr><w:sz w:val=\"{h2_sz}\"/><w:szCs w:val=\"{h2_sz}\"/></w:rPr>\n\
  </w:style>\n\
  <w:style w:type=\"paragraph\" w:styleId=\"Heading3\">\n\
    <w:name w:val=\"heading 3\"/><w:basedOn w:val=\"Normal\"/>\n\
    <w:pPr><w:outlineLvl w:val=\"2\"/></w:pPr>\n\
    <w:rPr><w:sz w:val=\"{h3_sz}\"/><w:szCs w:val=\"{h3_sz}\"/></w:rPr>\n\
  </w:style>\n\
</w:styles>\n"
    );

    let mut cursor = Cursor::new(Vec::with_capacity(64 * 1024));
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let zopts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("[Content_Types].xml", zopts)?;
        zip.write_all(content_types.as_bytes())?;

        zip.start_file("_rels/.rels", zopts)?;
        zip.write_all(root_rels.as_bytes())?;

        zip.start_file("word/_rels/document.xml.rels", zopts)?;
        zip.write_all(doc_rels.as_bytes())?;

        zip.start_file("word/styles.xml", zopts)?;
        zip.write_all(styles_xml.as_bytes())?;

        zip.start_file("word/settings.xml", zopts)?;
        zip.write_all(settings_xml.as_bytes())?;

        for (_, filename, _, xml) in &footer_parts {
            zip.start_file(format!("word/{}", filename), zopts)?;
            zip.write_all(xml.as_bytes())?;
        }

        zip.start_file("word/document.xml", zopts)?;
        zip.write_all(DOC_XML_PREFIX.as_bytes())?;
        zip.write_all(body_xml.as_bytes())?;
        zip.write_all(trailing_sect_pr.as_bytes())?;
        zip.write_all(b"\n</w:body>\n</w:document>\n")?;

        let media_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (_, filename, bytes) in media_files {
            zip.start_file(format!("word/media/{}", filename), media_opts)?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
    }

    Ok(cursor.into_inner())
}

fn write_grid_table_xml(
    out: &mut String,
    tbl: &TableBlock,
    max_w_pt: f64,
    char_scale_pct: u32,
    floating_runs: &str,
    attached_seals: &mut bool,
) {
    let sum_w: f64 = tbl.col_widths_pt.iter().sum::<f64>().max(1.0);
    let scale = if sum_w > max_w_pt {
        max_w_pt / sum_w
    } else {
        1.0
    };
    let col_twips: Vec<u32> = tbl
        .col_widths_pt
        .iter()
        .map(|w| (w * scale * 20.0).round().max(120.0) as u32)
        .collect();
    let total_twips: u32 = col_twips.iter().sum();

    let _ = write!(
        out,
        "<w:tbl>\n\
  <w:tblPr>\n\
    <w:tblW w:w=\"{total_twips}\" w:type=\"dxa\"/>\n\
    <w:tblCellMar>\n\
      <w:top w:w=\"40\" w:type=\"dxa\"/>\n\
      <w:bottom w:w=\"40\" w:type=\"dxa\"/>\n\
      <w:left w:w=\"56\" w:type=\"dxa\"/>\n\
      <w:right w:w=\"56\" w:type=\"dxa\"/>\n\
    </w:tblCellMar>\n\
    <w:tblLayout w:type=\"fixed\"/>\n\
  </w:tblPr>\n\
  <w:tblGrid>\n"
    );
    for cw in &col_twips {
        let _ = writeln!(out, "    <w:gridCol w:w=\"{cw}\"/>");
    }
    out.push_str("  </w:tblGrid>\n");

    let border_tag = |name: &str, pt: f64| -> String {
        if pt > 0.05 {
            let sz = (pt * 8.0).round().clamp(4.0, 24.0) as u32;
            format!("<w:{name} w:val=\"single\" w:sz=\"{sz}\" w:space=\"0\" w:color=\"000000\"/>")
        } else {
            format!("<w:{name} w:val=\"none\"/>")
        }
    };

    for row in &tbl.rows {
        let h_twips = (row.height_pt * 20.0).round().max(240.0) as u32;
        let _ = writeln!(
            out,
            "  <w:tr><w:trPr><w:trHeight w:val=\"{h_twips}\" w:hRule=\"atLeast\"/></w:trPr>"
        );
        let mut col_cursor = 0usize;
        for cell in &row.cells {
            let span = cell.col_span.max(1);
            let cell_w: u32 = col_twips
                .iter()
                .skip(col_cursor)
                .take(span)
                .sum::<u32>()
                .max(120);
            col_cursor += span;

            let _ = write!(
                out,
                "    <w:tc><w:tcPr><w:tcW w:w=\"{cell_w}\" w:type=\"dxa\"/>"
            );
            if span > 1 {
                let _ = write!(out, "<w:gridSpan w:val=\"{span}\"/>");
            }
            if cell.v_merge_restart {
                out.push_str("<w:vMerge w:val=\"restart\"/>");
            } else if cell.v_merge_continue {
                out.push_str("<w:vMerge/>");
            }
            out.push_str("<w:tcBorders>");
            out.push_str(&border_tag("top", cell.top_border_pt));
            out.push_str(&border_tag("left", cell.left_border_pt));
            out.push_str(&border_tag("bottom", cell.bottom_border_pt));
            out.push_str(&border_tag("right", cell.right_border_pt));
            out.push_str("</w:tcBorders></w:tcPr>\n");

            if cell.paragraphs.is_empty() {
                out.push_str("      <w:p/>\n");
            } else {
                let cell_tab_override = Some(((cell_w as f64 / 20.0) - 6.0).max(10.0));
                for para in &cell.paragraphs {
                    write_paragraph_xml(
                        out,
                        para,
                        char_scale_pct,
                        floating_runs,
                        attached_seals,
                        cell_tab_override,
                    );
                }
            }
            out.push_str("    </w:tc>\n");
        }
        out.push_str("  </w:tr>\n");
    }
    out.push_str("</w:tbl>\n");
}

fn build_footer_xml(cfg: &FooterConfig, align: TextAlign) -> String {
    let jc = match align {
        TextAlign::Left => "left",
        TextAlign::Center => "center",
        TextAlign::Right => "right",
    };
    let ind_twips = (cfg.side_indent_pt * 20.0).round() as u32;
    let ind_xml = match align {
        TextAlign::Left if ind_twips > 0 => format!("<w:ind w:left=\"{}\"/>", ind_twips),
        TextAlign::Right if ind_twips > 0 => format!("<w:ind w:right=\"{}\"/>", ind_twips),
        _ => String::new(),
    };
    let half_pts = (cfg.font_size_pt * 2.0).round().clamp(16.0, 36.0) as u32;
    let font_esc = xml_escape(&cfg.font_name);
    let rpr = format!(
        "<w:rPr><w:rFonts w:ascii=\"Times New Roman\" w:hAnsi=\"Times New Roman\" w:eastAsia=\"{font_esc}\" w:cs=\"{font_esc}\"/><w:sz w:val=\"{half_pts}\"/><w:szCs w:val=\"{half_pts}\"/></w:rPr>"
    );

    let prefix_run = if cfg.prefix.is_empty() {
        String::new()
    } else {
        format!(
            "<w:r>{rpr}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
            xml_escape(&cfg.prefix)
        )
    };
    let suffix_run = if cfg.suffix.is_empty() {
        String::new()
    } else {
        format!(
            "<w:r>{rpr}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
            xml_escape(&cfg.suffix)
        )
    };

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<w:ftr xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\n\
  <w:p>\n\
    <w:pPr><w:jc w:val=\"{jc}\"/>{ind_xml}</w:pPr>\n\
    {prefix_run}\
    <w:fldSimple w:instr=\" PAGE \"><w:r>{rpr}<w:t>1</w:t></w:r></w:fldSimple>\
    {suffix_run}\n\
  </w:p>\n\
</w:ftr>\n"
    )
}

fn write_paragraph_xml(
    out: &mut String,
    para: &ParagraphBlock,
    char_scale_pct: u32,
    floating_runs: &str,
    attached_seals: &mut bool,
    right_tab_override_pt: Option<f64>,
) {
    let max_fs = para
        .runs
        .iter()
        .map(|r| r.font_size_pt)
        .fold(12.0f64, f64::max);
    out.push_str("<w:p><w:pPr>");
    if let Some(level) = para.heading_level {
        let _ = write!(out, "<w:pStyle w:val=\"Heading{}\"/>", level);
    }
    if para.has_right_tab {
        let tab_pos = right_tab_override_pt.unwrap_or(para.right_tab_pos_pt);
        let tab_twips = (tab_pos * 20.0).round() as u32;
        let _ = write!(
            out,
            "<w:tabs><w:tab w:val=\"right\" w:pos=\"{}\"/></w:tabs>",
            tab_twips
        );
    }
    let before_twips = (para.space_before_pt * 20.0).round() as u32;
    let min_line_pt = if max_fs > 18.0 {
        max_fs * 1.32
    } else {
        max_fs * 1.35
    };
    let line_twips = (para.line_spacing_pt.max(min_line_pt) * 20.0)
        .round()
        .clamp(240.0, 840.0) as u32;
    let _ = write!(
        out,
        "<w:spacing w:before=\"{}\" w:after=\"0\" w:line=\"{}\" w:lineRule=\"exact\"/>",
        before_twips, line_twips
    );

    if para.hanging_indent_pt > 0.5 {
        let left_twips = (para.left_indent_pt * 20.0).round() as u32;
        let hang_twips = (para.hanging_indent_pt * 20.0).round() as u32;
        let _ = write!(
            out,
            "<w:ind w:left=\"{}\" w:hanging=\"{}\"/>",
            left_twips, hang_twips
        );
    } else if para.left_indent_pt > 1.0 && para.first_line_indent_chars > 0 {
        let left_twips = (para.left_indent_pt * 20.0).round() as u32;
        let _ = write!(
            out,
            "<w:ind w:left=\"{}\" w:firstLineChars=\"{}\"/>",
            left_twips,
            para.first_line_indent_chars * 100
        );
    } else if para.left_indent_pt > 1.0 {
        let left_twips = (para.left_indent_pt * 20.0).round() as u32;
        let _ = write!(out, "<w:ind w:left=\"{}\"/>", left_twips);
    } else if para.first_line_indent_chars > 0 {
        let _ = write!(
            out,
            "<w:ind w:firstLineChars=\"{}\"/>",
            para.first_line_indent_chars * 100
        );
    }

    match para.align {
        TextAlign::Center => out.push_str("<w:jc w:val=\"center\"/>"),
        TextAlign::Right => out.push_str("<w:jc w:val=\"right\"/>"),
        TextAlign::Left => {
            if para.has_right_tab || para.left_indent_pt > 40.0 {
                out.push_str("<w:jc w:val=\"left\"/>");
            } else {
                out.push_str("<w:jc w:val=\"both\"/>");
            }
        }
    }
    out.push_str("</w:pPr>");

    if !*attached_seals {
        out.push_str(floating_runs);
        *attached_seals = true;
    }

    for run in &para.runs {
        if run.text.is_empty() {
            continue;
        }
        let half_pts = (run.font_size_pt * 2.0).round().clamp(10.0, 144.0) as u32;
        let font_esc = xml_escape(&run.font_name);
        let color_hex = format!(
            "{:02X}{:02X}{:02X}",
            run.color_rgb[0], run.color_rgb[1], run.color_rgb[2]
        );
        out.push_str("<w:r><w:rPr>");
        let _ = write!(
            out,
            "<w:rFonts w:ascii=\"Times New Roman\" w:hAnsi=\"Times New Roman\" w:eastAsia=\"{}\" w:cs=\"{}\"/>",
            font_esc, font_esc
        );
        if run.bold {
            out.push_str("<w:b/>");
        }
        if color_hex != "000000" {
            let _ = write!(out, "<w:color w:val=\"{}\"/>", color_hex);
        }
        if char_scale_pct < 100 && para.heading_level.is_none() {
            let _ = write!(out, "<w:w w:val=\"{}\"/>", char_scale_pct);
        }
        let _ = write!(
            out,
            "<w:sz w:val=\"{}\"/><w:szCs w:val=\"{}\"/>",
            half_pts, half_pts
        );
        out.push_str("</w:rPr>");

        for (ti, seg) in run.text.split('\t').enumerate() {
            if ti > 0 {
                out.push_str("<w:tab/>");
            }
            if !seg.is_empty() {
                out.push_str("<w:t xml:space=\"preserve\">");
                out.push_str(&xml_escape(seg));
                out.push_str("</w:t>");
            }
        }
        out.push_str("</w:r>");
    }
    out.push_str("</w:p>\n");
}

fn append_floating_seal_run(out: &mut String, img_idx: usize, rid: &str, seal: &FloatingSeal) {
    let x_emu = (seal.x_pt * 12700.0).round() as i64;
    let y_emu = (seal.y_top_pt * 12700.0).round() as i64;
    let cx = (seal.width_pt * 12700.0).round() as u64;
    let cy = (seal.height_pt * 12700.0).round() as u64;
    let alt_esc = xml_escape(&seal.alt_text);

    let _ = write!(
        out,
        "<w:r><w:drawing><wp:anchor distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\" simplePos=\"0\" relativeHeight=\"251659264\" behindDoc=\"0\" locked=\"0\" layoutInCell=\"1\" allowOverlap=\"1\">\
<wp:simplePos x=\"0\" y=\"0\"/>\
<wp:positionH relativeFrom=\"page\"><wp:posOffset>{x_emu}</wp:posOffset></wp:positionH>\
<wp:positionV relativeFrom=\"page\"><wp:posOffset>{y_emu}</wp:posOffset></wp:positionV>\
<wp:extent cx=\"{cx}\" cy=\"{cy}\"/>\
<wp:effectExtent l=\"0\" t=\"0\" r=\"0\" b=\"0\"/>\
<wp:wrapNone/>\
<wp:docPr id=\"{img_idx}\" name=\"Seal {img_idx}\" descr=\"{alt_esc}\"/>\
<wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" noChangeAspect=\"1\"/></wp:cNvGraphicFramePr>\
<a:graphic xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\">\
<a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\">\
<pic:pic xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\">\
<pic:nvPicPr><pic:cNvPr id=\"{img_idx}\" name=\"Seal {img_idx}\"/><pic:cNvPicPr/></pic:nvPicPr>\
<pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill>\
<pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr>\
</pic:pic></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r>"
    );
}

/// Export structured layout to clean Markdown.
pub fn export_markdown(layout: &DocumentLayout) -> String {
    let mut md = String::with_capacity(16 * 1024);
    for (pidx, page) in layout.pages.iter().enumerate() {
        if pidx > 0 && layout.pages[pidx - 1].explicit_break_after {
            md.push_str("\n---\n\n");
        }
        for elem in &page.elements {
            match elem {
                PageElement::Paragraph(para) => {
                    let text: String = para.runs.iter().map(|r| r.text.as_str()).collect();
                    let trimmed = text.trim().replace('\t', "    ");
                    if trimmed.is_empty() {
                        continue;
                    }
                    match para.heading_level {
                        Some(1) => {
                            let _ = writeln!(&mut md, "# {}\n", trimmed);
                        }
                        Some(2) => {
                            let _ = writeln!(&mut md, "## {}\n", trimmed);
                        }
                        Some(3) => {
                            let _ = writeln!(&mut md, "### {}\n", trimmed);
                        }
                        _ => {
                            let _ = writeln!(&mut md, "{}\n", trimmed);
                        }
                    }
                }
                PageElement::Table(tbl) => {
                    for (ri, row) in tbl.rows.iter().enumerate() {
                        let cells_txt: Vec<String> = row
                            .cells
                            .iter()
                            .map(|c| {
                                c.paragraphs
                                    .iter()
                                    .map(|p| {
                                        p.runs
                                            .iter()
                                            .map(|r| r.text.as_str())
                                            .collect::<String>()
                                            .trim()
                                            .replace('|', "\\|")
                                    })
                                    .filter(|s| !s.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .collect();
                        let _ = writeln!(&mut md, "| {} |", cells_txt.join(" | "));
                        if ri == 0 {
                            let sep = vec!["---"; cells_txt.len().max(1)];
                            let _ = writeln!(&mut md, "| {} |", sep.join(" | "));
                        }
                    }
                    md.push('\n');
                }
                PageElement::HorizontalRule(_) => {
                    md.push_str("---\n\n");
                }
                PageElement::Image(img) => {
                    let _ = writeln!(&mut md, "![{}]()\n", img.alt_text);
                }
                PageElement::BottomRuledBox(box_blk) => {
                    md.push_str("---\n\n");
                    for row in &box_blk.rows {
                        for para in row {
                            let text: String = para.runs.iter().map(|r| r.text.as_str()).collect();
                            let trimmed = text.trim().replace('\t', "    ");
                            if !trimmed.is_empty() {
                                let _ = writeln!(&mut md, "{}\n", trimmed);
                            }
                        }
                    }
                    md.push_str("---\n\n");
                }
            }
        }
        for seal in &page.floating_seals {
            let _ = writeln!(&mut md, "![{}]()\n", seal.alt_text);
        }
    }
    md
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' && c != '\r' => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{LayoutDiagnostics, PageLayout, PageMargins, RuledBoxBlock};

    #[test]
    fn uniform_multipage_docx_emits_title_pg_and_empty_box_row_has_p() {
        let layout = DocumentLayout {
            margins: PageMargins {
                top_pt: 72.0,
                bottom_pt: 72.0,
                left_pt: 72.0,
                right_pt: 72.0,
            },
            footer: FooterConfig {
                mode: FooterMode::Uniform(TextAlign::Center),
                suppress_first_page: true,
                distance_from_bottom_pt: 36.0,
                ..FooterConfig::default()
            },
            body_font_name: "SimSun".to_string(),
            body_font_size_pt: 12.0,
            char_scale_pct: 100,
            diagnostics: LayoutDiagnostics::default(),
            pages: vec![
                PageLayout {
                    page_number: 1,
                    width_pt: 595.0,
                    height_pt: 842.0,
                    elements: vec![],
                    floating_seals: vec![],
                    footer_text: None,
                    explicit_break_after: true,
                },
                PageLayout {
                    page_number: 2,
                    width_pt: 595.0,
                    height_pt: 842.0,
                    elements: vec![PageElement::BottomRuledBox(RuledBoxBlock {
                        rows: vec![vec![]],
                        top_rule_pt: 1.0,
                        middle_rule_pt: 0.5,
                        bottom_rule_pt: 1.0,
                    })],
                    floating_seals: vec![],
                    footer_text: None,
                    explicit_break_after: false,
                },
            ],
        };
        let bytes = build_docx(&layout, &DocxOptions::default()).unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut doc_xml = String::new();
        std::io::Read::read_to_string(&mut zip.by_name("word/document.xml").unwrap(), &mut doc_xml)
            .unwrap();
        assert!(
            doc_xml.contains("<w:titlePg/>"),
            "expected <w:titlePg/> in {doc_xml}"
        );
        assert!(
            doc_xml.contains("<w:p/>"),
            "empty BottomRuledBox row must contain <w:p/>"
        );
    }
}
