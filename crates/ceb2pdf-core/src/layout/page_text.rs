use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use super::{
    DocumentLayout, LayoutScope, PageElement, ParagraphBlock, PdfFontInfo,
    extract_document_layout_from_objects, extract_document_layout_impl,
};
use crate::pdf::parse_decrypted_pdf_objects;
use anyhow::Result;

/// Reusable parsed-PDF page text extractor that caches the indirect object table
/// and font CMap cache across multiple single-page plain-text extractions.
pub struct PdfPageTextIndex {
    objects: BTreeMap<u32, (u16, Vec<u8>)>,
    page_ids: Vec<u32>,
    font_cache: HashMap<u32, Rc<PdfFontInfo>>,
}

impl PdfPageTextIndex {
    pub fn new(decrypted_pdf: &[u8]) -> Result<Self> {
        let (objects, page_ids) = parse_decrypted_pdf_objects(decrypted_pdf)?;
        Ok(Self {
            objects,
            page_ids,
            font_cache: HashMap::new(),
        })
    }

    pub fn page_plain_text(&mut self, page_index_0based: usize) -> Result<String> {
        if page_index_0based >= self.page_ids.len() {
            return Ok(String::new());
        }
        let layout = extract_document_layout_from_objects(
            &self.objects,
            &self.page_ids,
            &[],
            false,
            LayoutScope::PageText(page_index_0based),
            &mut self.font_cache,
            &mut HashMap::new(),
        )?;
        Ok(layout.page_plain_text(0))
    }
}

impl DocumentLayout {
    /// Extract plain UTF-8 text from a single page (0-based index) in reading order.
    /// Returns an empty string when `page_index_0based` is out of bounds or contains no text.
    pub fn page_plain_text(&self, page_index_0based: usize) -> String {
        let Some(page) = self.pages.get(page_index_0based) else {
            return String::new();
        };

        let mut lines: Vec<String> = Vec::new();
        let push_para = |dst: &mut Vec<String>, para: &ParagraphBlock| {
            let text: String = para.runs.iter().map(|r| r.text.as_str()).collect();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                dst.push(trimmed.replace('\t', "    "));
            }
        };

        for elem in &page.elements {
            match elem {
                PageElement::Paragraph(para) => push_para(&mut lines, para),
                PageElement::Table(tbl) => {
                    for row in &tbl.rows {
                        let mut cell_texts: Vec<String> = Vec::with_capacity(row.cells.len());
                        for cell in &row.cells {
                            let mut parts = Vec::new();
                            for para in &cell.paragraphs {
                                push_para(&mut parts, para);
                            }
                            cell_texts.push(parts.join(" "));
                        }
                        let row_line = cell_texts.join("\t");
                        if !row_line.trim().is_empty() {
                            lines.push(row_line);
                        }
                    }
                }
                PageElement::BottomRuledBox(box_blk) => {
                    for row_paras in &box_blk.rows {
                        let mut parts = Vec::new();
                        for para in row_paras {
                            push_para(&mut parts, para);
                        }
                        if !parts.is_empty() {
                            lines.push(parts.join("    "));
                        }
                    }
                }
                PageElement::Image(_) | PageElement::HorizontalRule(_) => {}
            }
        }

        lines.join("\n")
    }
}

/// Extract UTF-8 text using only this page for paragraph and margin estimates.
/// Line breaks may differ from full-document export. Out-of-bounds pages return empty text.
pub fn extract_page_plain_text(decrypted_pdf: &[u8], page_index_0based: usize) -> Result<String> {
    let layout = text_layout(decrypted_pdf, page_index_0based)?;
    Ok(layout.page_plain_text(0))
}

fn text_layout(pdf: &[u8], index: usize) -> Result<DocumentLayout> {
    extract_document_layout_impl(pdf, &[], false, LayoutScope::PageText(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_copy_only_lays_out_the_requested_page_in_tree_order() {
        // Handwritten PDF: the second page comes first by object number.
        let pdf = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [4 0 R 3 0 R] /Count 2 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /Contents 5 0 R >> endobj
4 0 obj << /Type /Page /Parent 2 0 R /Contents 6 0 R >> endobj
5 0 obj << >> stream
BT /F1 12 Tf 100 600 Td (Second) Tj ET
endstream endobj
6 0 obj << >> stream
BT /F1 12 Tf 100 600 Td (First) Tj ET
endstream endobj
%%EOF";
        let layout = text_layout(pdf, 1).unwrap();
        assert_eq!(layout.pages.len(), 1);
        assert_eq!(layout.pages[0].page_number, 2);
        assert_eq!(extract_page_plain_text(pdf, 1).unwrap(), "Second");
        assert_eq!(extract_page_plain_text(pdf, 0).unwrap(), "First");
        assert!(extract_page_plain_text(pdf, 2).unwrap().is_empty());
        assert!(extract_page_plain_text(pdf, usize::MAX).unwrap().is_empty());
    }

    #[test]
    fn copying_text_skips_embedded_images_but_document_export_keeps_them() {
        let pdf = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >> endobj
4 0 obj << >> stream
q 50 0 0 50 90 700 cm /Im Do Q
BT /F1 12 Tf 90 600 Td (Caption) Tj ET
endstream endobj
5 0 obj << /Type /XObject /Subtype /Image /Filter /DCTDecode /Length 4 >> stream
\xff\xd8\xff\xd9
endstream endobj
%%EOF";
        let has_image = |layout: &DocumentLayout| {
            layout.pages[0]
                .elements
                .iter()
                .any(|e| matches!(e, PageElement::Image(_)))
        };
        let document = super::super::extract_document_layout(pdf, &[], false).unwrap();
        assert!(has_image(&document));
        let copied = text_layout(pdf, 0).unwrap();
        assert!(!has_image(&copied));
        assert_eq!(copied.page_plain_text(0), "Caption");
    }
}
