use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;

use anyhow::Result;
use encoding_rs::GBK;
use flate2::read::ZlibDecoder;

use crate::fonts::{display_font_name, is_pdf_delimiter, is_pdf_whitespace};
use crate::pdf::{
    contains_token_pair, extract_balanced_dict, extract_indirect_ref, extract_media_box,
    extract_name_value, extract_object_stream, find_key_value, find_subslice,
    parse_decrypted_pdf_objects, parse_indirect_ref_list, parse_uint,
};
use crate::stamp::{SealStamp, encode_rgba_png};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone)]
pub struct TextRun {
    pub text: String,
    pub font_name: String,
    pub font_size_pt: f64,
    pub color_rgb: [u8; 3],
    pub bold: bool,
}

#[derive(Debug, Clone)]
pub struct ParagraphBlock {
    pub runs: Vec<TextRun>,
    pub align: TextAlign,
    /// Left indent relative to document body left margin (in pt).
    pub left_indent_pt: f64,
    /// Hanging indent (in pt), detected purely geometrically when continuation lines align right of line 1.
    pub hanging_indent_pt: f64,
    /// Standard CJK first-line indent in characters (e.g. 2 -> 200 hundredths of a char).
    pub first_line_indent_chars: u32,
    pub heading_level: Option<u8>,
    /// Vertical space before this paragraph (in pt) measured from original PDF geometry.
    pub space_before_pt: f64,
    /// Line height (in pt) measured from original PDF line spacing.
    pub line_spacing_pt: f64,
    /// Whether this paragraph uses a right-aligned tab stop (for `\t` inside runs).
    pub has_right_tab: bool,
    pub right_tab_pos_pt: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
}

#[derive(Debug, Clone)]
pub struct ImageBlock {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
    pub width_pt: f64,
    pub height_pt: f64,
    pub align: TextAlign,
    pub left_indent_pt: f64,
    pub space_before_pt: f64,
    pub alt_text: String,
}

/// Floating page-anchored electronic seal (`<wp:anchor>` In Front of Text in DOCX).
#[derive(Debug, Clone)]
pub struct FloatingSeal {
    pub bytes: Vec<u8>,
    pub x_pt: f64,
    pub y_top_pt: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    pub alt_text: String,
}

#[derive(Debug, Clone)]
pub struct HorizontalRuleBlock {
    pub space_before_pt: f64,
    pub thickness_pt: f64,
}

/// A single cell inside a geometrically reconstructed 2D bordered table.
#[derive(Debug, Clone)]
pub struct TableCell {
    pub paragraphs: Vec<ParagraphBlock>,
    pub col_span: usize,
    pub row_span: usize,
    pub v_merge_restart: bool,
    pub v_merge_continue: bool,
    pub top_border_pt: f64,
    pub bottom_border_pt: f64,
    pub left_border_pt: f64,
    pub right_border_pt: f64,
}

#[derive(Debug, Clone)]
pub struct TableRow {
    pub cells: Vec<TableCell>,
    pub height_pt: f64,
}

/// General 2D grid table reconstructed purely from horizontal & vertical vector line segments.
#[derive(Debug, Clone)]
pub struct TableBlock {
    pub col_widths_pt: Vec<f64>,
    pub rows: Vec<TableRow>,
    pub space_before_pt: f64,
}

/// A trailing rule-bounded block positioned flush to the bottom page margin (e.g. memo footer / colophon).
#[derive(Debug, Clone)]
pub struct RuledBoxBlock {
    pub top_rule_pt: f64,
    pub middle_rule_pt: f64,
    pub bottom_rule_pt: f64,
    pub rows: Vec<Vec<ParagraphBlock>>,
}

#[derive(Debug, Clone)]
pub enum PageElement {
    Paragraph(ParagraphBlock),
    Image(ImageBlock),
    HorizontalRule(HorizontalRuleBlock),
    Table(TableBlock),
    BottomRuledBox(RuledBoxBlock),
}

#[derive(Debug, Clone, Copy)]
pub struct PageMargins {
    pub top_pt: f64,
    pub bottom_pt: f64,
    pub left_pt: f64,
    pub right_pt: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterMode {
    None,
    Uniform(TextAlign),
    /// Odd pages right-aligned, even pages left-aligned.
    AlternatingRightLeft,
    /// Odd pages left-aligned, even pages right-aligned.
    AlternatingLeftRight,
}

#[derive(Debug, Clone)]
pub struct FooterConfig {
    pub mode: FooterMode,
    /// Suppress footer on page 1 (`<w:titlePg/>`) when page 1 has no footer in original PDF.
    pub suppress_first_page: bool,
    /// Distance of footer from page bottom edge (in pt).
    pub distance_from_bottom_pt: f64,
    /// Horizontal indent from left/right body margin (in pt).
    pub side_indent_pt: f64,
    pub font_name: String,
    pub font_size_pt: f64,
    pub prefix: String,
    pub suffix: String,
}

impl Default for FooterConfig {
    fn default() -> Self {
        Self {
            mode: FooterMode::None,
            suppress_first_page: false,
            distance_from_bottom_pt: 54.0,
            side_indent_pt: 0.0,
            font_name: "Times New Roman".to_string(),
            font_size_pt: 12.0,
            prefix: String::new(),
            suffix: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PageLayout {
    pub page_number: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub elements: Vec<PageElement>,
    pub floating_seals: Vec<FloatingSeal>,
    pub footer_text: Option<String>,
    /// True only when this page intentionally ends early or the next page starts a new visual section.
    pub explicit_break_after: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Text,
    VectorOutlines,
    ScannedImages,
    MostlyEmpty,
}

#[derive(Debug, Clone)]
pub struct LayoutDiagnostics {
    pub content_kind: ContentKind,
    pub total_chars: usize,
    pub cjk_chars: usize,
    pub curved_paths: usize,
    pub image_pages: usize,
    pub total_pages: usize,
    pub warning: Option<String>,
}

impl Default for LayoutDiagnostics {
    fn default() -> Self {
        Self {
            content_kind: ContentKind::Text,
            total_chars: 0,
            cjk_chars: 0,
            curved_paths: 0,
            image_pages: 0,
            total_pages: 0,
            warning: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DocumentLayout {
    pub margins: PageMargins,
    pub has_page_numbers: bool,
    pub footer: FooterConfig,
    /// Dominant body font name inferred statistically from full-width body lines.
    pub body_font_name: String,
    /// Dominant body font size (pt) inferred statistically from full-width body lines.
    pub body_font_size_pt: f64,
    /// Horizontal character width scale percentage (95..=100) measured from PDF pitch.
    pub char_scale_pct: u32,
    pub diagnostics: LayoutDiagnostics,
    pub pages: Vec<PageLayout>,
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

#[derive(Debug, Clone)]
struct FooterHit {
    page_number: usize,
    page_w: f64,
    text: String,
    x_min: f64,
    x_max: f64,
    y: f64,
    font_name: String,
    font_size_pt: f64,
}

#[derive(Debug, Clone)]
struct PdfFontInfo {
    display_name: String,
    is_gbk: bool,
    is_utf16be: bool,
    is_explicit_bold: bool,
    is_founder_eu: bool,
    to_unicode: HashMap<Vec<u8>, String>,
}

#[derive(Debug, Clone)]
struct PdfImageAsset {
    format: ImageFormat,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct RawSpan {
    x: f64,
    y: f64, // baseline in bottom-up PDF points
    end_x: f64,
    text: String,
    font_name: String,
    font_size_pt: f64,
    color_rgb: [u8; 3],
    bold: bool,
    contains_tab: bool,
}

#[derive(Debug, Clone)]
struct RawImagePlacement {
    y_top: f64,    // bottom-up PDF Y of top edge
    y_bottom: f64, // bottom-up PDF Y of bottom edge
    x: f64,
    width_pt: f64,
    height_pt: f64,
    format: ImageFormat,
    bytes: Vec<u8>,
    alt_text: String,
}

/// Axis-aligned horizontal or vertical vector line segment extracted from PDF content streams.
#[derive(Debug, Clone, Copy)]
struct RawSegment {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    thickness: f64,
}

impl RawSegment {
    fn is_horizontal(&self) -> bool {
        (self.y1 - self.y0).abs() < 2.5
    }

    fn is_vertical(&self) -> bool {
        (self.x1 - self.x0).abs() < 2.5
    }

    fn min_x(&self) -> f64 {
        self.x0.min(self.x1)
    }

    fn max_x(&self) -> f64 {
        self.x0.max(self.x1)
    }

    fn min_y(&self) -> f64 {
        self.y0.min(self.y1)
    }

    fn max_y(&self) -> f64 {
        self.y0.max(self.y1)
    }

    fn mid_x(&self) -> f64 {
        (self.x0 + self.x1) * 0.5
    }

    fn mid_y(&self) -> f64 {
        (self.y0 + self.y1) * 0.5
    }
}

#[derive(Debug, Clone)]
struct RawRule {
    y: f64,
    width: f64,
    thickness: f64,
}

#[derive(Debug, Clone)]
struct RawLine {
    y: f64,
    x_min: f64,
    x_max: f64,
    max_font_size: f64,
    has_tab: bool,
    runs: Vec<TextRun>,
}

impl RawLine {
    fn plain_text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

#[derive(Debug)]
struct PositionedElement {
    y_top: f64,
    y_bottom: f64,
    elem: PageElement,
}

struct RawPageData {
    page_number: usize,
    page_w: f64,
    page_h: f64,
    spans: Vec<RawSpan>,
    images: Vec<RawImagePlacement>,
    table_elements: Vec<PositionedElement>,
    raw_rules: Vec<RawRule>,
    floating_seals: Vec<FloatingSeal>,
}

/// Extract general, geometry-driven editable layout from a decrypted PDF plus optional CEB seals.
pub fn extract_document_layout(
    decrypted_pdf: &[u8],
    stamps: &[SealStamp],
    include_stamps: bool,
) -> Result<DocumentLayout> {
    extract_document_layout_impl(decrypted_pdf, stamps, include_stamps, true)
}

/// Extract plain UTF-8 text from a single page without cross-page paragraph merging
/// so copied text matches what is visually displayed on that page.
pub fn extract_page_plain_text(decrypted_pdf: &[u8], page_index_0based: usize) -> Result<String> {
    let layout = extract_document_layout_impl(decrypted_pdf, &[], false, false)?;
    Ok(layout.page_plain_text(page_index_0based))
}

fn extract_document_layout_impl(
    decrypted_pdf: &[u8],
    stamps: &[SealStamp],
    include_stamps: bool,
    merge_cross_page_paragraphs: bool,
) -> Result<DocumentLayout> {
    let (objects, page_ids) = parse_decrypted_pdf_objects(decrypted_pdf)?;

    let mut raw_pages = Vec::with_capacity(page_ids.len());
    let mut body_left_samples: Vec<f64> = Vec::new();
    let mut body_right_samples: Vec<f64> = Vec::new();
    let mut body_top_samples: Vec<f64> = Vec::new();
    let mut body_line_dy_samples: Vec<f64> = Vec::new();
    let mut body_font_size_samples: Vec<f64> = Vec::new();
    let mut body_font_counts: HashMap<String, usize> = HashMap::new();
    let mut char_pitch_ratios: Vec<f64> = Vec::new();

    let mut first_page_w = 595.0f64;
    let mut first_page_h = 842.0f64;
    let mut total_curved_paths = 0usize;

    for (idx, &page_id) in page_ids.iter().enumerate() {
        let Some((_, page_bytes)) = objects.get(&page_id) else {
            continue;
        };
        let mb = extract_media_box(page_bytes).unwrap_or([0.0, 0.0, 595.0, 842.0]);
        let page_w = (mb[2] - mb[0]).abs().max(100.0);
        let page_h = (mb[3] - mb[1]).abs().max(100.0);
        if idx == 0 {
            first_page_w = page_w;
            first_page_h = page_h;
        }

        let (fonts, xobjects) = parse_page_resources(page_bytes, &objects);
        let content_streams = collect_page_content_streams(page_bytes, &objects);

        let mut spans = Vec::new();
        let mut images = Vec::new();
        let mut segments = Vec::new();
        let mut page_curved_paths = 0usize;

        for stream in content_streams {
            interpret_content_stream(
                &stream,
                &fonts,
                &xobjects,
                &mut spans,
                &mut images,
                &mut segments,
                &mut page_curved_paths,
            );
        }
        total_curved_paths += page_curved_paths;

        // Electronic seals become floating page-anchored overlays (exact PDF coordinates).
        let mut floating_seals = Vec::new();
        if include_stamps {
            let page_no = (idx + 1) as u32;
            for stamp in stamps.iter().filter(|s| s.page == page_no) {
                if let Ok(png) = stamp.to_png_bytes() {
                    let w = (stamp.rect.right - stamp.rect.left).max(20.0);
                    let h = (stamp.rect.bottom - stamp.rect.top).max(20.0);
                    let alt = match &stamp.signer {
                        Some(s) => format!("电子签章：{}", s),
                        None => "电子签章".to_string(),
                    };
                    floating_seals.push(FloatingSeal {
                        bytes: png,
                        x_pt: stamp.rect.left,
                        y_top_pt: stamp.rect.top,
                        width_pt: w,
                        height_pt: h,
                        alt_text: alt,
                    });
                }
            }
        }

        // Extract 2D grid tables first so dense small-font table cells never skew document body
        // font size/name or margin statistics.
        let (table_elements, raw_rules) =
            extract_grid_tables(&segments, &mut spans, 16.0, "Times New Roman", 12.0);

        // Sample document-wide typographic and margin statistics from non-table, non-footer lines.
        let sample_lines = cluster_spans_into_lines(spans.clone());
        let mut prev_y: Option<f64> = None;
        let mut recorded_page_top = false;
        for line in &sample_lines {
            let text = line.plain_text();
            let trimmed = text.trim();
            if !is_page_number_line(trimmed, line.y, page_h) && !trimmed.is_empty() {
                if !recorded_page_top && (idx > 0 || page_ids.len() == 1) {
                    body_top_samples.push(page_h - (line.y + line.max_font_size));
                    recorded_page_top = true;
                }
                if trimmed.chars().count() >= 18 && line.y > 90.0 && line.y < page_h - 60.0 {
                    body_left_samples.push(line.x_min);
                    body_right_samples.push(line.x_max);
                    body_font_size_samples.push(line.max_font_size);
                    for run in &line.runs {
                        let weight = run.text.chars().filter(|c| !c.is_whitespace()).count();
                        if weight > 0 {
                            *body_font_counts.entry(run.font_name.clone()).or_insert(0) += weight;
                        }
                    }
                    let nom_w: f64 = trimmed
                        .chars()
                        .map(|c| {
                            if c.is_ascii() {
                                line.max_font_size * 0.5
                            } else {
                                line.max_font_size
                            }
                        })
                        .sum();
                    let actual_w = (line.x_max - line.x_min).max(1.0);
                    if nom_w > 120.0 {
                        let ratio = actual_w / nom_w;
                        if (0.88..=1.05).contains(&ratio) {
                            char_pitch_ratios.push(ratio);
                        }
                    }
                }
                if let Some(py) = prev_y {
                    let dy = py - line.y;
                    if dy > line.max_font_size * 1.1 && dy < line.max_font_size * 2.2 {
                        body_line_dy_samples.push(dy);
                    }
                }
                prev_y = Some(line.y);
            }
        }

        // Also seed font stats on short documents (e.g. single-page English/table docs) if empty.
        raw_pages.push(RawPageData {
            page_number: idx + 1,
            page_w,
            page_h,
            spans,
            images,
            table_elements,
            raw_rules,
            floating_seals,
        });
    }

    if body_font_size_samples.is_empty() {
        for rp in &raw_pages {
            for sp in &rp.spans {
                if !sp.text.trim().is_empty() {
                    body_font_size_samples.push(sp.font_size_pt);
                    let w = sp.text.chars().filter(|c| !c.is_whitespace()).count();
                    if w > 0 {
                        *body_font_counts.entry(sp.font_name.clone()).or_insert(0) += w;
                    }
                }
            }
        }
    }

    let body_font_size_pt = if !body_font_size_samples.is_empty() {
        body_font_size_samples.sort_by(|a, b| a.total_cmp(b));
        body_font_size_samples[body_font_size_samples.len() / 2].clamp(8.0, 24.0)
    } else {
        12.0
    };
    let body_font_name = body_font_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(name, _)| name)
        .unwrap_or_else(|| "Times New Roman".to_string());

    let body_left = if !body_left_samples.is_empty() {
        body_left_samples.sort_by(|a, b| a.total_cmp(b));
        body_left_samples[body_left_samples.len() / 5].clamp(24.0, 140.0)
    } else {
        // Fall back to minimum non-margin span X if no long lines exist.
        raw_pages
            .iter()
            .flat_map(|p| p.spans.iter())
            .map(|s| s.x)
            .fold(f64::INFINITY, f64::min)
            .clamp(24.0, 120.0)
            .max(24.0)
    };
    let body_left = if body_left.is_finite() { body_left } else { 72.0 };

    let body_right = if !body_right_samples.is_empty() {
        body_right_samples.sort_by(|a, b| a.total_cmp(b));
        body_right_samples[(body_right_samples.len() * 85) / 100]
            .clamp(first_page_w * 0.65, first_page_w - 24.0)
    } else {
        first_page_w - body_left
    };

    let top_margin = if !body_top_samples.is_empty() {
        body_top_samples.sort_by(|a, b| a.total_cmp(b));
        body_top_samples[body_top_samples.len() / 4].clamp(36.0, 112.0)
    } else {
        72.0
    };
    let right_margin = (first_page_w - body_right).clamp(24.0, 140.0);
    // Slight horizontal breathing room prevents 1-char early wraps from font metric differences.
    let docx_left = (body_left - 2.5).max(24.0);
    let docx_right = (right_margin - 2.5).max(24.0);
    let bottom_margin = (first_page_h * 0.092).clamp(50.0, 84.0);

    let char_scale_pct = if !char_pitch_ratios.is_empty() {
        char_pitch_ratios.sort_by(|a, b| a.total_cmp(b));
        let med = char_pitch_ratios[char_pitch_ratios.len() / 2];
        let pct = ((med * 100.0).floor() as i32 - 1).clamp(95, 100) as u32;
        if pct >= 99 { 100 } else { pct }
    } else {
        100
    };

    let default_line_spacing = if !body_line_dy_samples.is_empty() {
        body_line_dy_samples.sort_by(|a, b| a.total_cmp(b));
        body_line_dy_samples[body_line_dy_samples.len() / 2].clamp(14.0, 36.0)
    } else {
        (body_font_size_pt * 1.45).clamp(14.0, 32.0)
    };

    let margins = PageMargins {
        top_pt: top_margin,
        bottom_pt: bottom_margin,
        left_pt: docx_left,
        right_pt: docx_right,
    };

    let mut pages = Vec::with_capacity(raw_pages.len());
    let mut page_meta: Vec<(f64, bool)> = Vec::with_capacity(raw_pages.len());
    let mut footer_hits: Vec<FooterHit> = Vec::new();

    for rp in raw_pages {
        let (elements, footer_hit, lowest_y_bottom, last_para_full_width) =
            reconstruct_page_elements(
                rp.page_number,
                rp.page_w,
                rp.page_h,
                margins,
                body_left,
                body_right,
                default_line_spacing,
                &body_font_name,
                body_font_size_pt,
                rp.spans,
                rp.images,
                rp.table_elements,
                rp.raw_rules,
            );
        let footer_text = footer_hit.as_ref().map(|h| h.text.clone());
        if let Some(hit) = footer_hit {
            footer_hits.push(hit);
        }
        page_meta.push((lowest_y_bottom, last_para_full_width));
        pages.push(PageLayout {
            page_number: rp.page_number,
            width_pt: rp.page_w,
            height_pt: rp.page_h,
            elements,
            floating_seals: rp.floating_seals,
            footer_text,
            explicit_break_after: false,
        });
    }

    // Decide intentional page breaks vs continuous flowing body pages.
    let page_count = pages.len();
    for i in 0..page_count.saturating_sub(1) {
        let (lowest_y, _) = page_meta[i];
        let next_has_seals_or_banner = !pages[i + 1].floating_seals.is_empty()
            || matches!(pages[i + 1].elements.first(), Some(PageElement::Image(_)))
            || matches!(
                pages[i + 1].elements.first(),
                Some(PageElement::Paragraph(p)) if p.heading_level == Some(1)
            );
        let ended_early = lowest_y > margins.bottom_pt + 65.0;
        let size_changed = (pages[i].width_pt - pages[i + 1].width_pt).abs() > 20.0
            || (pages[i].height_pt - pages[i + 1].height_pt).abs() > 20.0;
        pages[i].explicit_break_after = ended_early || next_has_seals_or_banner || size_changed;
    }

    // Merge paragraphs split mid-sentence across continuous flowing page boundaries.
    if merge_cross_page_paragraphs {
    for i in 0..page_count.saturating_sub(1) {
        if pages[i].explicit_break_after {
            continue;
        }
        let (_, last_full_width) = page_meta[i];
        if !last_full_width {
            continue;
        }
        let can_merge = match (pages[i].elements.last(), pages[i + 1].elements.first()) {
            (Some(PageElement::Paragraph(prev_p)), Some(PageElement::Paragraph(next_p))) => {
                let prev_txt: String = prev_p.runs.iter().map(|r| r.text.as_str()).collect();
                let prev_ends_sentence = ends_with_terminal_punct(prev_txt.trim_end());
                let style_matches = prev_p.runs.last().zip(next_p.runs.first()).is_some_and(
                    |(pr, nr)| {
                        pr.font_name == nr.font_name
                            && (pr.font_size_pt - nr.font_size_pt).abs() < 0.8
                            && pr.bold == nr.bold
                    },
                );
                prev_p.align == TextAlign::Left
                    && prev_p.heading_level.is_none()
                    && !prev_p.has_right_tab
                    && !prev_ends_sentence
                    && next_p.align == TextAlign::Left
                    && next_p.heading_level.is_none()
                    && next_p.first_line_indent_chars == 0
                    && next_p.left_indent_pt < 10.0
                    && next_p.hanging_indent_pt == 0.0
                    && !next_p.has_right_tab
                    && style_matches
            }
            _ => false,
        };
        if can_merge {
            if let PageElement::Paragraph(next_p) = pages[i + 1].elements.remove(0) {
                if let Some(PageElement::Paragraph(prev_p)) = pages[i].elements.last_mut() {
                    append_runs(&mut prev_p.runs, next_p.runs);
                }
            }
        }
    }
    }

    // Purely geometric detection of a trailing rule-bounded block flush to the bottom page margin.
    if let Some(last_page) = pages.last_mut() {
        let last_lowest_y = page_meta.last().map(|m| m.0).unwrap_or(f64::INFINITY);
        collapse_trailing_ruled_box(last_page, margins, last_lowest_y);
    }

    let footer = analyze_footer_config(
        &footer_hits,
        page_count,
        body_left,
        body_right,
        &body_font_name,
    );
    let has_page_numbers = footer.mode != FooterMode::None;

    let diagnostics = compute_layout_diagnostics(&pages, total_curved_paths);

    Ok(DocumentLayout {
        margins,
        has_page_numbers,
        footer,
        body_font_name,
        body_font_size_pt,
        char_scale_pct,
        diagnostics,
        pages,
    })
}

fn compute_layout_diagnostics(pages: &[PageLayout], total_curved_paths: usize) -> LayoutDiagnostics {
    let mut total_chars = 0usize;
    let mut cjk_chars = 0usize;
    let mut image_pages = 0usize;

    let count_para = |p: &ParagraphBlock, tc: &mut usize, cc: &mut usize| {
        for r in &p.runs {
            for ch in r.text.chars() {
                if !ch.is_whitespace() {
                    *tc += 1;
                    if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
                        *cc += 1;
                    }
                }
            }
        }
    };

    for page in pages {
        let mut page_chars = 0usize;
        let mut page_cjk = 0usize;
        let mut has_full_image = false;

        for elem in &page.elements {
            match elem {
                PageElement::Paragraph(p) => count_para(p, &mut page_chars, &mut page_cjk),
                PageElement::Table(tbl) => {
                    for row in &tbl.rows {
                        for cell in &row.cells {
                            for p in &cell.paragraphs {
                                count_para(p, &mut page_chars, &mut page_cjk);
                            }
                        }
                    }
                }
                PageElement::BottomRuledBox(bx) => {
                    for row in &bx.rows {
                        for p in row {
                            count_para(p, &mut page_chars, &mut page_cjk);
                        }
                    }
                }
                PageElement::Image(img) => {
                    if img.width_pt >= page.width_pt * 0.65
                        && img.height_pt >= page.height_pt * 0.65
                    {
                        has_full_image = true;
                    }
                }
                PageElement::HorizontalRule(_) => {}
            }
        }

        total_chars += page_chars;
        cjk_chars += page_cjk;
        if has_full_image && page_chars < 30 {
            image_pages += 1;
        }
    }

    let total_pages = pages.len();
    let denom = total_pages.max(1) as f64;
    let avg_curved = total_curved_paths as f64 / denom;
    let avg_chars = total_chars as f64 / denom;
    let avg_cjk = cjk_chars as f64 / denom;

    let (content_kind, warning) = if total_pages > 0 && image_pages * 2 >= total_pages && avg_chars < 80.0 {
        (
            ContentKind::ScannedImages,
            Some(format!(
                "该 CEB 主要为整页扫描图片（{}/{} 页），导出 Word 以图片形式保留；如需可编辑文字请转 PDF 后使用 OCR",
                image_pages, total_pages
            )),
        )
    } else if total_pages > 0 && avg_curved >= 60.0 && avg_cjk < 15.0 && avg_chars < 120.0 {
        (
            ContentKind::VectorOutlines,
            Some(format!(
                "该 CEB 正文已矢量转曲（无中文文本层，检测到 {} 条字形轮廓路径），建议优先导出 PDF；转 Word 需借助 OCR",
                total_curved_paths
            )),
        )
    } else if total_pages > 0 && total_chars == 0 && image_pages == 0 {
        (
            ContentKind::MostlyEmpty,
            Some("未检测到可提取文本层，导出 Word 可能为空白，建议优先导出 PDF".to_string()),
        )
    } else {
        (ContentKind::Text, None)
    };

    LayoutDiagnostics {
        content_kind,
        total_chars,
        cjk_chars,
        curved_paths: total_curved_paths,
        image_pages,
        total_pages,
        warning,
    }
}

fn analyze_footer_config(
    hits: &[FooterHit],
    page_count: usize,
    body_left: f64,
    body_right: f64,
    body_font_name: &str,
) -> FooterConfig {
    if hits.is_empty() {
        return FooterConfig {
            font_name: body_font_name.to_string(),
            ..FooterConfig::default()
        };
    }

    let classify = |h: &FooterHit| -> TextAlign {
        let cx = (h.x_min + h.x_max) * 0.5;
        if cx > h.page_w * 0.62 {
            TextAlign::Right
        } else if cx < h.page_w * 0.38 {
            TextAlign::Left
        } else {
            TextAlign::Center
        }
    };

    let mut odd_left = 0usize;
    let mut odd_right = 0usize;
    let mut odd_center = 0usize;
    let mut even_left = 0usize;
    let mut even_right = 0usize;
    let mut even_center = 0usize;
    let mut side_indents = Vec::new();
    let mut y_vals = Vec::new();

    for h in hits {
        let al = classify(h);
        if h.page_number % 2 == 1 {
            match al {
                TextAlign::Left => odd_left += 1,
                TextAlign::Right => odd_right += 1,
                TextAlign::Center => odd_center += 1,
            }
        } else {
            match al {
                TextAlign::Left => even_left += 1,
                TextAlign::Right => even_right += 1,
                TextAlign::Center => even_center += 1,
            }
        }
        match al {
            TextAlign::Left => side_indents.push((h.x_min - body_left).clamp(0.0, 36.0)),
            TextAlign::Right => side_indents.push((body_right - h.x_max).clamp(0.0, 36.0)),
            TextAlign::Center => {}
        }
        y_vals.push(h.y);
    }

    let mode = if odd_right > 0 && even_left > 0 && odd_right >= odd_left && even_left >= even_right
    {
        FooterMode::AlternatingRightLeft
    } else if odd_left > 0 && even_right > 0 && odd_left >= odd_right && even_right >= even_left {
        FooterMode::AlternatingLeftRight
    } else {
        let total_l = odd_left + even_left;
        let total_r = odd_right + even_right;
        let total_c = odd_center + even_center;
        if total_r > total_c && total_r >= total_l {
            FooterMode::Uniform(TextAlign::Right)
        } else if total_l > total_c && total_l > total_r {
            FooterMode::Uniform(TextAlign::Left)
        } else {
            FooterMode::Uniform(TextAlign::Center)
        }
    };

    let suppress_first_page = page_count > 1 && !hits.iter().any(|h| h.page_number == 1);

    let first = &hits[0];
    let (prefix, suffix) = split_page_number_pattern(&first.text);
    let side_indent_pt = if !side_indents.is_empty() {
        side_indents.sort_by(|a, b| a.total_cmp(b));
        side_indents[side_indents.len() / 2]
    } else {
        0.0
    };
    let distance_from_bottom_pt = if !y_vals.is_empty() {
        y_vals.sort_by(|a, b| a.total_cmp(b));
        (y_vals[y_vals.len() / 2] - 18.0).clamp(32.0, 72.0)
    } else {
        54.0
    };

    FooterConfig {
        mode,
        suppress_first_page,
        distance_from_bottom_pt,
        side_indent_pt,
        font_name: first.font_name.clone(),
        font_size_pt: first.font_size_pt.clamp(8.0, 16.0),
        prefix,
        suffix,
    }
}

fn split_page_number_pattern(sample: &str) -> (String, String) {
    if let Some(start) = sample.find(|c: char| c.is_ascii_digit()) {
        let rest = &sample[start..];
        let digits_len = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let prefix = sample[..start].to_string();
        let suffix = sample[start + digits_len..].to_string();
        (prefix, suffix)
    } else {
        (String::new(), String::new())
    }
}

fn parse_page_resources(
    page_bytes: &[u8],
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> (HashMap<String, PdfFontInfo>, HashMap<String, PdfImageAsset>) {
    let mut fonts = HashMap::new();
    let mut images = HashMap::new();

    let res_slice: &[u8] = if let Some(res_id) = extract_indirect_ref(page_bytes, b"/Resources") {
        match objects.get(&res_id) {
            Some((_, b)) => b.as_slice(),
            None => return (fonts, images),
        }
    } else {
        page_bytes
    };

    if let Some(fpos) = find_key_value(res_slice, b"/Font") {
        let font_dict = if res_slice[fpos..].starts_with(b"<<") {
            extract_balanced_dict(&res_slice[fpos..])
        } else {
            extract_indirect_ref(res_slice, b"/Font")
                .and_then(|id| objects.get(&id).map(|(_, b)| b.clone()))
        };
        if let Some(fd) = font_dict {
            for (name, obj_id) in parse_name_ref_pairs(&fd) {
                if let Some((_, fbytes)) = objects.get(&obj_id) {
                    fonts.insert(name, parse_font_object(fbytes, objects));
                }
            }
        }
    }

    if let Some(xpos) = find_key_value(res_slice, b"/XObject") {
        let xobj_dict = if res_slice[xpos..].starts_with(b"<<") {
            extract_balanced_dict(&res_slice[xpos..])
        } else {
            extract_indirect_ref(res_slice, b"/XObject")
                .and_then(|id| objects.get(&id).map(|(_, b)| b.clone()))
        };
        if let Some(xd) = xobj_dict {
            for (name, obj_id) in parse_name_ref_pairs(&xd) {
                if name.starts_with("CebSeal") {
                    continue;
                }
                if let Some((_, xbytes)) = objects.get(&obj_id) {
                    if let Some((dict, stream)) = extract_object_stream(xbytes, objects) {
                        if !contains_token_pair(dict, b"/Subtype", b"/Image") {
                            continue;
                        }
                        if find_subslice(dict, b"/DCTDecode").is_some()
                            && stream.len() >= 4
                            && stream[0] == 0xFF
                            && stream[1] == 0xD8
                        {
                            images.insert(
                                name,
                                PdfImageAsset {
                                    format: ImageFormat::Jpeg,
                                    bytes: stream.to_vec(),
                                },
                            );
                        } else if find_subslice(dict, b"/FlateDecode").is_some() {
                            if let Some(png_bytes) = decode_flate_image_to_png(dict, stream) {
                                images.insert(
                                    name,
                                    PdfImageAsset {
                                        format: ImageFormat::Png,
                                        bytes: png_bytes,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    (fonts, images)
}

fn extract_dict_uint(dict: &[u8], key: &[u8]) -> Option<usize> {
    let pos = find_key_value(dict, key)?;
    let (v, _) = parse_uint(&dict[pos..])?;
    Some(v)
}

fn has_inverted_gray_decode(dict: &[u8]) -> bool {
    let Some(pos) = find_key_value(dict, b"/Decode") else {
        return false;
    };
    if !dict[pos..].starts_with(b"[") {
        return false;
    }
    let Some(rel_end) = dict[pos..].iter().position(|&b| b == b']') else {
        return false;
    };
    let inner = String::from_utf8_lossy(&dict[pos + 1..pos + rel_end]);
    let nums: Vec<f64> = inner
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    nums.len() >= 2 && nums[0] > nums[1]
}

fn decode_flate_image_to_png(dict: &[u8], stream: &[u8]) -> Option<Vec<u8>> {
    let width = extract_dict_uint(dict, b"/Width")?;
    let height = extract_dict_uint(dict, b"/Height")?;
    let bpc = extract_dict_uint(dict, b"/BitsPerComponent").unwrap_or(8);
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let cs = extract_name_value(dict, b"/ColorSpace")?;
    let invert = cs == "DeviceGray" && has_inverted_gray_decode(dict);

    let mut dec = ZlibDecoder::new(stream);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).ok()?;

    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    match (cs.as_str(), bpc) {
        ("DeviceRGB", 8) => {
            let expected = width.checked_mul(height)?.checked_mul(3)?;
            if raw.len() != expected {
                return None;
            }
            for px in raw.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        ("DeviceGray", 8) => {
            let expected = width.checked_mul(height)?;
            if raw.len() != expected {
                return None;
            }
            for &g in &raw {
                let v = if invert { 255 - g } else { g };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        ("DeviceGray", 4) => {
            let row_stride = (width + 1) / 2;
            let expected = row_stride.checked_mul(height)?;
            if raw.len() < expected {
                return None;
            }
            for r in 0..height {
                let row = &raw[r * row_stride..(r + 1) * row_stride];
                for x in 0..width {
                    let nib = if x % 2 == 0 {
                        row[x / 2] >> 4
                    } else {
                        row[x / 2] & 0x0F
                    };
                    let mut v = nib * 17;
                    if invert {
                        v = 255 - v;
                    }
                    rgba.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        ("DeviceGray", 1) => {
            let row_stride = (width + 7) / 8;
            let expected = row_stride.checked_mul(height)?;
            if raw.len() < expected {
                return None;
            }
            for r in 0..height {
                let row = &raw[r * row_stride..(r + 1) * row_stride];
                for x in 0..width {
                    let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                    let mut v = if bit != 0 { 255u8 } else { 0u8 };
                    if invert {
                        v = 255 - v;
                    }
                    rgba.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        _ => return None,
    }

    encode_rgba_png(width as u32, height as u32, &rgba).ok()
}

fn parse_font_object(fbytes: &[u8], objects: &BTreeMap<u32, (u16, Vec<u8>)>) -> PdfFontInfo {
    let raw_base = extract_name_value(fbytes, b"/BaseFont").unwrap_or_else(|| "SimSun".to_string());
    let decoded_name = display_font_name(raw_base.as_bytes());
    let clean_name = map_to_word_font_name(&decoded_name);
    let encoding = extract_name_value(fbytes, b"/Encoding").unwrap_or_default();
    let is_founder_eu = decoded_name.starts_with("EU-");
    let is_gbk = encoding.contains("GBK")
        || encoding.contains("GB-")
        || encoding.contains("EUC")
        || contains_token_pair(fbytes, b"/Subtype", b"/Type0");
    let is_utf16be = encoding.contains("UCS2") || encoding.contains("UTF16");
    let is_explicit_bold =
        decoded_name.contains("Bold") || decoded_name.contains("粗") || decoded_name.contains("BD");

    let to_unicode = extract_indirect_ref(fbytes, b"/ToUnicode")
        .and_then(|id| objects.get(&id))
        .and_then(|(_, b)| extract_object_stream(b, objects))
        .and_then(|(dict, raw)| {
            if find_subslice(dict, b"/FlateDecode").is_some() {
                let mut dec = ZlibDecoder::new(raw);
                let mut buf = Vec::new();
                dec.read_to_end(&mut buf).ok()?;
                Some(buf)
            } else {
                Some(raw.to_vec())
            }
        })
        .map(|cmap| parse_tounicode_cmap(&cmap))
        .unwrap_or_default();

    PdfFontInfo {
        display_name: clean_name,
        is_gbk,
        is_utf16be,
        is_explicit_bold,
        is_founder_eu,
        to_unicode,
    }
}

/// Parse a PDF `/ToUnicode` CMap stream (`beginbfchar` and `beginbfrange` sections).
fn parse_tounicode_cmap(data: &[u8]) -> HashMap<Vec<u8>, String> {
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(data);

    let parse_hex_bytes = |tok: &str| -> Option<Vec<u8>> {
        let s = tok.trim().strip_prefix('<')?.strip_suffix('>')?;
        let hex: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
        if hex.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity((hex.len() + 1) / 2);
        let mut i = 0;
        while i < hex.len() {
            let hi = hex_nibble(hex[i]);
            let lo = if i + 1 < hex.len() {
                hex_nibble(hex[i + 1])
            } else {
                0
            };
            out.push((hi << 4) | lo);
            i += 2;
        }
        Some(out)
    };

    let bytes_to_unicode = |b: &[u8]| -> Option<String> {
        if b.len() >= 2 && b.len() % 2 == 0 {
            let u16s: Vec<u16> = b
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            Some(String::from_utf16_lossy(&u16s))
        } else if b.len() == 1 {
            Some((b[0] as char).to_string())
        } else {
            None
        }
    };

    let extract_hex_tokens = |s: &str| -> Vec<String> {
        let mut toks = Vec::new();
        let mut cur = s;
        while let Some(st) = cur.find('<') {
            if let Some(en) = cur[st..].find('>') {
                toks.push(cur[st..st + en + 1].to_string());
                cur = &cur[st + en + 1..];
            } else {
                break;
            }
        }
        toks
    };

    // beginbfchar ... endbfchar
    let mut rest: &str = &text;
    while let Some(st) = rest.find("beginbfchar") {
        let after = &rest[st + "beginbfchar".len()..];
        let Some(en) = after.find("endbfchar") else {
            break;
        };
        let toks = extract_hex_tokens(&after[..en]);
        for pair in toks.chunks_exact(2) {
            if let (Some(src), Some(dst_b)) = (parse_hex_bytes(&pair[0]), parse_hex_bytes(&pair[1]))
            {
                if let Some(s) = bytes_to_unicode(&dst_b) {
                    map.insert(src, s);
                }
            }
        }
        rest = &after[en + "endbfchar".len()..];
    }

    // beginbfrange ... endbfrange
    let mut rest: &str = &text;
    while let Some(st) = rest.find("beginbfrange") {
        let after = &rest[st + "beginbfrange".len()..];
        let Some(en) = after.find("endbfrange") else {
            break;
        };
        for line in after[..en].split(|c| c == '\r' || c == '\n') {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(arr_pos) = line.find('[') {
                let head_toks = extract_hex_tokens(&line[..arr_pos]);
                let arr_end = line[arr_pos..].find(']').map(|e| arr_pos + e).unwrap_or(line.len());
                let val_toks = extract_hex_tokens(&line[arr_pos..arr_end]);
                if head_toks.len() >= 2 {
                    if let (Some(lo_b), Some(hi_b)) = (
                        parse_hex_bytes(&head_toks[0]),
                        parse_hex_bytes(&head_toks[1]),
                    ) {
                        if lo_b.len() == hi_b.len() && lo_b.len() <= 2 {
                            let lo = lo_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
                            let hi = hi_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
                            for (offset, vtok) in val_toks.iter().enumerate() {
                                let code = lo + offset as u32;
                                if code > hi {
                                    break;
                                }
                                let key = if lo_b.len() == 2 {
                                    vec![(code >> 8) as u8, code as u8]
                                } else {
                                    vec![code as u8]
                                };
                                if let Some(dst_b) = parse_hex_bytes(vtok) {
                                    if let Some(s) = bytes_to_unicode(&dst_b) {
                                        map.insert(key, s);
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let toks = extract_hex_tokens(line);
                if toks.len() >= 3 {
                    if let (Some(lo_b), Some(hi_b), Some(dst_b)) = (
                        parse_hex_bytes(&toks[0]),
                        parse_hex_bytes(&toks[1]),
                        parse_hex_bytes(&toks[2]),
                    ) {
                        if lo_b.len() == hi_b.len() && lo_b.len() <= 2 && dst_b.len() == 2 {
                            let lo = lo_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
                            let hi = hi_b.iter().fold(0u32, |acc, &x| (acc << 8) | x as u32);
                            let base_u = u16::from_be_bytes([dst_b[0], dst_b[1]]) as u32;
                            if hi >= lo && hi - lo <= 4096 {
                                for code in lo..=hi {
                                    let key = if lo_b.len() == 2 {
                                        vec![(code >> 8) as u8, code as u8]
                                    } else {
                                        vec![code as u8]
                                    };
                                    if let Some(ch) = char::from_u32(base_u + (code - lo)) {
                                        map.insert(key, ch.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        rest = &after[en + "endbfrange".len()..];
    }

    map
}

/// Normalize PDF PostScript font names to standard cross-platform desktop font names,
/// stripping private subset prefixes/suffixes and falling back for auto-generated fonts.
fn map_to_word_font_name(name: &str) -> String {
    let mut s = name.trim();

    // Strip standard 6-uppercase PDF subset prefix (e.g. "ABCDEF+SimSun" -> "SimSun").
    if s.len() > 7
        && s.as_bytes()[6] == b'+'
        && s.as_bytes()[..6].iter().all(|b| b.is_ascii_uppercase())
    {
        s = &s[7..];
    } else if let Some((prefix, _)) = s.split_once('+') {
        // Strip Founder / GDI subset suffix (e.g. "仿宋_GB2312+ZBQDNp-1", "TT3F6o00+ZBSAjh-12").
        s = prefix;
    }

    // Strip trailing style suffix after comma (e.g. ",Bold", ",Italic").
    if let Some((base, _)) = s.split_once(',') {
        s = base;
    }
    let s = s.trim();

    match s {
        "SimSun" => "宋体".to_string(),
        "NSimSun" => "新宋体".to_string(),
        "FangSong" | "FangSong_GB2312" => "仿宋_GB2312".to_string(),
        "KaiTi" | "KaiTi_GB2312" | "KTJ" => "楷体_GB2312".to_string(),
        "SimHei" => "黑体".to_string(),
        "MicrosoftYaHei" => "微软雅黑".to_string(),
        "FZXiaoBiaoSong-B05S" | "方正小标宋_GBK" => "方正小标宋简体".to_string(),
        "FZFangSong-Z02S" | "方正仿宋_GBK" => "方正仿宋简体".to_string(),
        "FZShuSong-Z01S" | "方正书宋_GBK" => "方正书宋简体".to_string(),
        "FZHei-B01S" | "方正黑体_GBK" => "方正黑体简体".to_string(),
        "FZKai-Z03S" | "方正楷体_GBK" => "方正楷体简体".to_string(),
        "FZDaBiaoSong-B06S" | "方正大标宋_GBK" => "方正大标宋简体".to_string(),
        "Times-Roman" | "TimesNewRoman" | "TimesNewRomanPSMT" | "TimesNewRomanPS-BoldMT" => {
            "Times New Roman".to_string()
        }
        other if other.starts_with("EU-") => "Times New Roman".to_string(),
        other
            if other.starts_with("TT")
                && other.len() >= 4
                && other.as_bytes()[2].is_ascii_hexdigit() =>
        {
            "Times New Roman".to_string()
        }
        other
            if other.is_empty()
                || other.starts_with("FzBookMaker")
                || other.starts_with("BookMaker")
                || other.starts_with("CIDFont") =>
        {
            "宋体".to_string()
        }
        other => other.to_string(),
    }
}

fn parse_name_ref_pairs(dict: &[u8]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < dict.len() {
        if dict[i] == b'/' {
            let start = i + 1;
            let mut end = start;
            while end < dict.len() && !is_pdf_whitespace(dict[end]) && !is_pdf_delimiter(dict[end])
            {
                end += 1;
            }
            let name = String::from_utf8_lossy(&dict[start..end]).into_owned();
            let mut p = end;
            while p < dict.len() && is_pdf_whitespace(dict[p]) {
                p += 1;
            }
            if let Some((num, l1)) = parse_uint(&dict[p..]) {
                let mut q = p + l1;
                while q < dict.len() && is_pdf_whitespace(dict[q]) {
                    q += 1;
                }
                if let Some((_gen, l2)) = parse_uint(&dict[q..]) {
                    let mut r = q + l2;
                    while r < dict.len() && is_pdf_whitespace(dict[r]) {
                        r += 1;
                    }
                    if r < dict.len() && dict[r] == b'R' {
                        out.push((name, num as u32));
                        i = r + 1;
                        continue;
                    }
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn collect_page_content_streams(
    page_bytes: &[u8],
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> Vec<Vec<u8>> {
    let mut ids = Vec::new();
    if let Some(pos) = find_key_value(page_bytes, b"/Contents") {
        if page_bytes[pos..].starts_with(b"[") {
            if let Some(rel_end) = page_bytes[pos..].iter().position(|&b| b == b']') {
                ids = parse_indirect_ref_list(&page_bytes[pos + 1..pos + rel_end]);
            }
        } else if let Some(id) = extract_indirect_ref(page_bytes, b"/Contents") {
            ids.push(id);
        }
    }

    let mut streams = Vec::new();
    for id in ids {
        let Some((_, obytes)) = objects.get(&id) else {
            continue;
        };
        let Some((dict, raw)) = extract_object_stream(obytes, objects) else {
            continue;
        };
        if find_subslice(dict, b"/FlateDecode").is_some() {
            let mut dec = ZlibDecoder::new(raw);
            let mut buf = Vec::new();
            if dec.read_to_end(&mut buf).is_ok() {
                streams.push(buf);
            }
        } else {
            streams.push(raw.to_vec());
        }
    }
    streams
}

#[derive(Debug, Clone)]
enum Token {
    Number(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<Token>),
    Op(String),
}

#[derive(Debug, Clone, Copy)]
struct Matrix([f64; 6]);

impl Matrix {
    fn identity() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }

    fn mul(&self, other: &Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = other.0;
        Self([
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ])
    }

    fn transform_point(&self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
}

#[derive(Debug, Clone, Copy)]
struct GraphicsState {
    ctm: Matrix,
    fill_rgb: [u8; 3],
    stroke_rgb: [u8; 3],
    text_render_mode: i32,
    line_width: f64,
}

#[derive(Debug, Clone, Copy)]
struct PendingRect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

fn interpret_content_stream(
    stream: &[u8],
    fonts: &HashMap<String, PdfFontInfo>,
    xobjects: &HashMap<String, PdfImageAsset>,
    spans: &mut Vec<RawSpan>,
    images: &mut Vec<RawImagePlacement>,
    segments: &mut Vec<RawSegment>,
    curved_paths: &mut usize,
) {
    let tokens = tokenize_content_stream(stream);
    let mut operands: Vec<Token> = Vec::new();
    let mut stack: Vec<GraphicsState> = Vec::new();
    let mut gs = GraphicsState {
        ctm: Matrix::identity(),
        fill_rgb: [0, 0, 0],
        stroke_rgb: [0, 0, 0],
        text_render_mode: 0,
        line_width: 1.0,
    };

    let mut tm = Matrix::identity();
    let mut tlm = Matrix::identity();
    let mut leading = 0.0f64;
    let mut cur_font: Option<PdfFontInfo> = None;
    let mut cur_font_size = 12.0f64;

    let mut path_curr: Option<(f64, f64)> = None;
    let mut subpath_start: Option<(f64, f64)> = None;
    let mut path_has_curve = false;
    let mut path_has_diagonal = false;
    let mut path_subpaths = 0usize;
    let mut path_vertices = 0usize;
    let mut path_bbox: Option<(f64, f64, f64, f64)> = None;
    let mut pending_lines: Vec<RawSegment> = Vec::new();
    let mut pending_rects: Vec<PendingRect> = Vec::new();

    let update_bbox = |bbox: &mut Option<(f64, f64, f64, f64)>, px: f64, py: f64| {
        *bbox = Some(match *bbox {
            Some((min_x, min_y, max_x, max_y)) => {
                (min_x.min(px), min_y.min(py), max_x.max(px), max_y.max(py))
            }
            None => (px, py, px, py),
        });
    };

    for tok in tokens {
        match tok {
            Token::Op(op) => {
                match op.as_str() {
                    "q" => stack.push(gs),
                    "Q" => {
                        if let Some(prev) = stack.pop() {
                            gs = prev;
                        }
                    }
                    "cm" if operands.len() >= 6 => {
                        if let Some(m) = pop_matrix(&operands) {
                            gs.ctm = m.mul(&gs.ctm);
                        }
                    }
                    "w" if !operands.is_empty() => {
                        if let Some(Token::Number(lw)) = operands.last() {
                            gs.line_width = lw.abs().clamp(0.25, 6.0);
                        }
                    }
                    "BT" => {
                        tm = Matrix::identity();
                        tlm = Matrix::identity();
                    }
                    "ET" => {}
                    "Tr" if !operands.is_empty() => {
                        if let Some(Token::Number(v)) = operands.last() {
                            gs.text_render_mode = *v as i32;
                        }
                    }
                    "Tm" if operands.len() >= 6 => {
                        if let Some(m) = pop_matrix(&operands) {
                            tm = m;
                            tlm = m;
                        }
                    }
                    "Td" if operands.len() >= 2 => {
                        let (tx, ty) = last_two_nums(&operands);
                        let tr = Matrix([1.0, 0.0, 0.0, 1.0, tx, ty]);
                        tlm = tr.mul(&tlm);
                        tm = tlm;
                    }
                    "TD" if operands.len() >= 2 => {
                        let (tx, ty) = last_two_nums(&operands);
                        leading = -ty;
                        let tr = Matrix([1.0, 0.0, 0.0, 1.0, tx, ty]);
                        tlm = tr.mul(&tlm);
                        tm = tlm;
                    }
                    "T*" => {
                        let tr = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                        tlm = tr.mul(&tlm);
                        tm = tlm;
                    }
                    "TL" if !operands.is_empty() => {
                        if let Some(Token::Number(v)) = operands.last() {
                            leading = *v;
                        }
                    }
                    "Tf" if operands.len() >= 2 => {
                        if let (Token::Name(fname), Token::Number(fsize)) =
                            (&operands[operands.len() - 2], &operands[operands.len() - 1])
                        {
                            cur_font = fonts.get(fname).cloned();
                            cur_font_size = fsize.abs();
                        }
                    }
                    "rg" if operands.len() >= 3 => {
                        gs.fill_rgb = last_rgb(&operands);
                    }
                    "RG" if operands.len() >= 3 => {
                        gs.stroke_rgb = last_rgb(&operands);
                    }
                    "g" if !operands.is_empty() => {
                        if let Some(Token::Number(v)) = operands.last() {
                            let c = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                            gs.fill_rgb = [c, c, c];
                        }
                    }
                    "Tj" | "'" | "\"" => {
                        if op == "'" || op == "\"" {
                            let tr = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                            tlm = tr.mul(&tlm);
                            tm = tlm;
                        }
                        if let Some(Token::Str(bytes)) = operands.last() {
                            let adv = emit_text_span(
                                bytes,
                                &tm,
                                &gs,
                                cur_font.as_ref(),
                                cur_font_size,
                                spans,
                            );
                            tm = Matrix([1.0, 0.0, 0.0, 1.0, adv, 0.0]).mul(&tm);
                        }
                    }
                    "TJ" => {
                        if let Some(Token::Array(arr)) = operands.last() {
                            let adv = emit_tj_array(
                                arr,
                                &tm,
                                &gs,
                                cur_font.as_ref(),
                                cur_font_size,
                                spans,
                            );
                            tm = Matrix([1.0, 0.0, 0.0, 1.0, adv, 0.0]).mul(&tm);
                        }
                    }
                    "m" if operands.len() >= 2 => {
                        let (x, y) = last_two_nums(&operands);
                        let (px, py) = gs.ctm.transform_point(x, y);
                        path_curr = Some((px, py));
                        subpath_start = Some((px, py));
                        path_subpaths += 1;
                        path_vertices += 1;
                        update_bbox(&mut path_bbox, px, py);
                    }
                    "l" if operands.len() >= 2 => {
                        let (x, y) = last_two_nums(&operands);
                        let (px, py) = gs.ctm.transform_point(x, y);
                        path_vertices += 1;
                        update_bbox(&mut path_bbox, px, py);
                        if let Some((sx, sy)) = path_curr {
                            let dx = (px - sx).abs();
                            let dy = (py - sy).abs();
                            if dx >= 2.5 && dy >= 2.5 {
                                path_has_diagonal = true;
                            } else if dy < 2.5 && dx >= 12.0 {
                                let y = (sy + py) * 0.5;
                                pending_lines.push(RawSegment {
                                    x0: sx.min(px),
                                    y0: y,
                                    x1: sx.max(px),
                                    y1: y,
                                    thickness: gs.line_width,
                                });
                            } else if dx < 2.5 && dy >= 10.0 {
                                let x = (sx + px) * 0.5;
                                pending_lines.push(RawSegment {
                                    x0: x,
                                    y0: sy.min(py),
                                    x1: x,
                                    y1: sy.max(py),
                                    thickness: gs.line_width,
                                });
                            }
                        }
                        path_curr = Some((px, py));
                    }
                    "c" if operands.len() >= 6 => {
                        path_has_curve = true;
                        let (x, y) = last_two_nums(&operands);
                        let (px, py) = gs.ctm.transform_point(x, y);
                        path_curr = Some((px, py));
                    }
                    "v" | "y" if operands.len() >= 4 => {
                        path_has_curve = true;
                        let (x, y) = last_two_nums(&operands);
                        let (px, py) = gs.ctm.transform_point(x, y);
                        path_curr = Some((px, py));
                    }
                    "h" => {
                        path_curr = subpath_start;
                    }
                    "re" if operands.len() >= 4 => {
                        let n = operands.len();
                        if let (
                            Token::Number(x),
                            Token::Number(y),
                            Token::Number(w),
                            Token::Number(h),
                        ) = (
                            &operands[n - 4],
                            &operands[n - 3],
                            &operands[n - 2],
                            &operands[n - 1],
                        ) {
                            let (ax, ay) = gs.ctm.transform_point(*x, *y);
                            let (bx, by) = gs.ctm.transform_point(*x + *w, *y + *h);
                            pending_rects.push(PendingRect {
                                x0: ax.min(bx),
                                y0: ay.min(by),
                                x1: ax.max(bx),
                                y1: ay.max(by),
                            });
                        }
                    }
                    "f" | "F" | "f*" => {
                        if path_has_curve {
                            *curved_paths += 1;
                        }
                        for r in pending_rects.drain(..) {
                            let rw = r.x1 - r.x0;
                            let rh = r.y1 - r.y0;
                            if rh > 0.1 && rh < 4.5 && rw >= 12.0 {
                                let y = (r.y0 + r.y1) * 0.5;
                                segments.push(RawSegment {
                                    x0: r.x0,
                                    y0: y,
                                    x1: r.x1,
                                    y1: y,
                                    thickness: rh,
                                });
                            } else if rw > 0.1 && rw < 4.5 && rh >= 10.0 {
                                let x = (r.x0 + r.x1) * 0.5;
                                segments.push(RawSegment {
                                    x0: x,
                                    y0: r.y0,
                                    x1: x,
                                    y1: r.y1,
                                    thickness: rw,
                                });
                            }
                        }
                        if !path_has_curve
                            && !path_has_diagonal
                            && path_subpaths == 1
                            && path_vertices <= 5
                        {
                            if let Some((min_x, min_y, max_x, max_y)) = path_bbox {
                                let bw = max_x - min_x;
                                let bh = max_y - min_y;
                                if bh > 0.05 && bh < 4.5 && bw >= 12.0 {
                                    let y = (min_y + max_y) * 0.5;
                                    segments.push(RawSegment {
                                        x0: min_x,
                                        y0: y,
                                        x1: max_x,
                                        y1: y,
                                        thickness: bh,
                                    });
                                } else if bw > 0.05 && bw < 4.5 && bh >= 10.0 {
                                    let x = (min_x + max_x) * 0.5;
                                    segments.push(RawSegment {
                                        x0: x,
                                        y0: min_y,
                                        x1: x,
                                        y1: max_y,
                                        thickness: bw,
                                    });
                                }
                            }
                        }
                        pending_lines.clear();
                        path_curr = None;
                        subpath_start = None;
                        path_has_curve = false;
                        path_has_diagonal = false;
                        path_subpaths = 0;
                        path_vertices = 0;
                        path_bbox = None;
                    }
                    "S" | "s" | "B" | "B*" => {
                        if path_has_curve {
                            *curved_paths += 1;
                        }
                        if !path_has_curve && !path_has_diagonal {
                            segments.append(&mut pending_lines);
                        } else {
                            pending_lines.clear();
                        }
                        if !path_has_curve {
                            for r in pending_rects.drain(..) {
                                let rw = r.x1 - r.x0;
                                let rh = r.y1 - r.y0;
                                if rh > 0.1 && rh < 3.5 && rw >= 12.0 {
                                    let y = (r.y0 + r.y1) * 0.5;
                                    segments.push(RawSegment {
                                        x0: r.x0,
                                        y0: y,
                                        x1: r.x1,
                                        y1: y,
                                        thickness: rh.max(gs.line_width),
                                    });
                                } else if rw > 0.1 && rw < 3.5 && rh >= 10.0 {
                                    let x = (r.x0 + r.x1) * 0.5;
                                    segments.push(RawSegment {
                                        x0: x,
                                        y0: r.y0,
                                        x1: x,
                                        y1: r.y1,
                                        thickness: rw.max(gs.line_width),
                                    });
                                } else if rw >= 12.0 && rh >= 10.0 {
                                    // True 2D stroked box -> emit all 4 borders for grid table recovery.
                                    let t = gs.line_width;
                                    segments.push(RawSegment {
                                        x0: r.x0,
                                        y0: r.y1,
                                        x1: r.x1,
                                        y1: r.y1,
                                        thickness: t,
                                    });
                                    segments.push(RawSegment {
                                        x0: r.x0,
                                        y0: r.y0,
                                        x1: r.x1,
                                        y1: r.y0,
                                        thickness: t,
                                    });
                                    segments.push(RawSegment {
                                        x0: r.x0,
                                        y0: r.y0,
                                        x1: r.x0,
                                        y1: r.y1,
                                        thickness: t,
                                    });
                                    segments.push(RawSegment {
                                        x0: r.x1,
                                        y0: r.y0,
                                        x1: r.x1,
                                        y1: r.y1,
                                        thickness: t,
                                    });
                                }
                            }
                        } else {
                            pending_rects.clear();
                        }
                        path_curr = None;
                        subpath_start = None;
                        path_has_curve = false;
                        path_has_diagonal = false;
                        path_subpaths = 0;
                        path_vertices = 0;
                        path_bbox = None;
                    }
                    "n" => {
                        pending_lines.clear();
                        pending_rects.clear();
                        path_curr = None;
                        subpath_start = None;
                        path_has_curve = false;
                        path_has_diagonal = false;
                        path_subpaths = 0;
                        path_vertices = 0;
                        path_bbox = None;
                    }
                    "Do" if !operands.is_empty() => {
                        if let Some(Token::Name(xname)) = operands.last() {
                            if let Some(asset) = xobjects.get(xname) {
                                let (x0, y0) = gs.ctm.transform_point(0.0, 0.0);
                                let (x1, y1) = gs.ctm.transform_point(1.0, 1.0);
                                let w = (x1 - x0).abs().max(10.0);
                                let h = (y1 - y0).abs().max(10.0);
                                images.push(RawImagePlacement {
                                    y_top: y0.max(y1),
                                    y_bottom: y0.min(y1),
                                    x: x0.min(x1),
                                    width_pt: w,
                                    height_pt: h,
                                    format: asset.format,
                                    bytes: asset.bytes.clone(),
                                    alt_text: format!("Image {}", xname),
                                });
                            }
                        }
                    }
                    _ => {}
                }
                operands.clear();
            }
            other => operands.push(other),
        }
    }
}

/// Emit a `Tj` text span and return horizontal advance in text-space units.
fn emit_text_span(
    bytes: &[u8],
    tm: &Matrix,
    gs: &GraphicsState,
    font: Option<&PdfFontInfo>,
    font_size: f64,
    spans: &mut Vec<RawSpan>,
) -> f64 {
    let text = decode_pdf_text_bytes(bytes, font);
    let adv_em = estimate_em_width(&text);
    if !text.trim().is_empty() {
        push_span(text, false, tm, gs, font, font_size, adv_em, spans);
    }
    adv_em * font_size
}

/// Emit a `TJ` array and return horizontal advance in text-space units.
/// Large negative kerns (`<= -2000`, >= 2 em) split into distinct positioned `RawSpan`s
/// so multi-column table numbers land in their own cells instead of merging with tabs.
fn emit_tj_array(
    arr: &[Token],
    tm: &Matrix,
    gs: &GraphicsState,
    font: Option<&PdfFontInfo>,
    font_size: f64,
    spans: &mut Vec<RawSpan>,
) -> f64 {
    let mut chunk_tm = *tm;
    let mut chunk_text = String::new();
    let mut chunk_em = 0.0f64;
    let mut total_em = 0.0f64;

    for item in arr {
        match item {
            Token::Str(bytes) => {
                let piece = decode_pdf_text_bytes(bytes, font);
                let em = estimate_em_width(&piece);
                chunk_em += em;
                total_em += em;
                chunk_text.push_str(&piece);
            }
            Token::Number(kern) => {
                let shift_em = -kern / 1000.0;
                total_em += shift_em;
                if *kern <= -2000.0 {
                    if !chunk_text.trim().is_empty() {
                        push_span(
                            std::mem::take(&mut chunk_text),
                            false,
                            &chunk_tm,
                            gs,
                            font,
                            font_size,
                            chunk_em,
                            spans,
                        );
                    } else {
                        chunk_text.clear();
                    }
                    chunk_tm =
                        Matrix([1.0, 0.0, 0.0, 1.0, (chunk_em + shift_em) * font_size, 0.0])
                            .mul(&chunk_tm);
                    chunk_em = 0.0;
                } else {
                    chunk_em += shift_em;
                    if *kern <= -800.0 {
                        let count = ((-kern) / 950.0).round().clamp(1.0, 4.0) as usize;
                        for _ in 0..count {
                            chunk_text.push('\u{3000}');
                        }
                    } else if *kern <= -175.0
                        && !chunk_text.is_empty()
                        && !chunk_text.ends_with(' ')
                    {
                        chunk_text.push(' ');
                    }
                }
            }
            _ => {}
        }
    }
    if !chunk_text.trim().is_empty() {
        push_span(
            chunk_text,
            false,
            &chunk_tm,
            gs,
            font,
            font_size,
            chunk_em,
            spans,
        );
    }
    total_em * font_size
}

fn estimate_em_width(text: &str) -> f64 {
    text.chars()
        .map(|ch| {
            if ch == '\t' {
                0.0
            } else if ch.is_ascii() {
                0.5
            } else {
                1.0
            }
        })
        .sum()
}

fn push_span(
    text: String,
    contains_tab: bool,
    tm: &Matrix,
    gs: &GraphicsState,
    font: Option<&PdfFontInfo>,
    font_size: f64,
    adv_em: f64,
    spans: &mut Vec<RawSpan>,
) {
    let combined = tm.mul(&gs.ctm);
    let x = combined.0[4];
    let y = combined.0[5];
    let scale = (combined.0[0].hypot(combined.0[1])).max(combined.0[2].hypot(combined.0[3]));
    let eff_size = (font_size * scale).clamp(4.0, 96.0);
    let est_width = adv_em * eff_size;

    let (font_name, bold) = match font {
        Some(f) => (
            f.display_name.clone(),
            f.is_explicit_bold || gs.text_render_mode == 2,
        ),
        None => ("Times New Roman".to_string(), gs.text_render_mode == 2),
    };

    spans.push(RawSpan {
        x,
        y,
        end_x: x + est_width,
        text,
        font_name,
        font_size_pt: eff_size,
        color_rgb: gs.fill_rgb,
        bold,
        contains_tab,
    });
}

fn decode_pdf_text_bytes(bytes: &[u8], font: Option<&PdfFontInfo>) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Some(f) = font {
        if !f.to_unicode.is_empty() {
            let mut out = String::with_capacity(bytes.len() * 2);
            let mut i = 0;
            while i < bytes.len() {
                if i + 2 <= bytes.len() {
                    if let Some(s) = f.to_unicode.get(&bytes[i..i + 2]) {
                        out.push_str(s);
                        i += 2;
                        continue;
                    }
                }
                if let Some(s) = f.to_unicode.get(&bytes[i..i + 1]) {
                    out.push_str(s);
                    i += 1;
                    continue;
                }
                if bytes[i] < 0x80 {
                    out.push(bytes[i] as char);
                    i += 1;
                } else if i + 2 <= bytes.len() {
                    out.push_str(&GBK.decode(&bytes[i..i + 2]).0);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            return out;
        }
        if f.is_founder_eu {
            let decoded = crate::pdf::decode_founder_eu_bytes(bytes);
            if decoded.iter().all(|&b| b < 0x80) {
                return String::from_utf8_lossy(&decoded).into_owned();
            }
            return GBK.decode(&decoded).0.into_owned();
        }
        if f.is_utf16be {
            let u16s: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            return String::from_utf16_lossy(&u16s);
        }
        if f.is_gbk {
            return GBK.decode(bytes).0.into_owned();
        }
    }
    if bytes.iter().all(|&b| b < 0x80) {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        GBK.decode(bytes).0.into_owned()
    }
}

fn cluster_spans_into_lines(mut spans: Vec<RawSpan>) -> Vec<RawLine> {
    if spans.is_empty() {
        return Vec::new();
    }
    spans.sort_by(|a, b| b.y.total_cmp(&a.y).then_with(|| a.x.total_cmp(&b.x)));

    let mut groups: Vec<Vec<RawSpan>> = Vec::new();
    for sp in spans {
        if let Some(last_group) = groups.last_mut() {
            let ref_y = last_group[0].y;
            let tol = (last_group[0].font_size_pt * 0.38).max(3.5);
            if (ref_y - sp.y).abs() <= tol {
                last_group.push(sp);
                continue;
            }
        }
        groups.push(vec![sp]);
    }

    let mut lines = Vec::with_capacity(groups.len());
    for mut g in groups {
        g.sort_by(|a, b| a.x.total_cmp(&b.x));
        let y = g.iter().map(|s| s.y).sum::<f64>() / (g.len() as f64);
        let x_min = g.first().map(|s| s.x).unwrap_or(0.0);
        let x_max = g.iter().map(|s| s.end_x).fold(x_min, f64::max);
        let max_font_size = g.iter().map(|s| s.font_size_pt).fold(10.0, f64::max);

        let mut runs: Vec<TextRun> = Vec::new();
        let mut prev_end_x: Option<f64> = None;
        let mut has_tab = false;

        for sp in g {
            if sp.contains_tab {
                has_tab = true;
            }
            let mut text = sp.text;
            if let Some(px) = prev_end_x {
                let gap = sp.x - px;
                if gap >= sp.font_size_pt * 3.5 {
                    text.insert(0, '\t');
                    has_tab = true;
                } else if gap >= sp.font_size_pt * 0.72 {
                    text.insert(0, '\u{3000}');
                } else if gap >= sp.font_size_pt * 0.22
                    && !text.starts_with(' ')
                    && !text.starts_with('\u{3000}')
                    && runs
                        .last()
                        .map(|r| !r.text.ends_with(' ') && !r.text.ends_with('\u{3000}'))
                        .unwrap_or(false)
                {
                    text.insert(0, ' ');
                }
            }
            prev_end_x = Some(sp.end_x);

            if let Some(last) = runs.last_mut() {
                if last.font_name == sp.font_name
                    && (last.font_size_pt - sp.font_size_pt).abs() < 0.6
                    && last.color_rgb == sp.color_rgb
                    && last.bold == sp.bold
                {
                    last.text.push_str(&text);
                    continue;
                }
            }
            runs.push(TextRun {
                text,
                font_name: sp.font_name,
                font_size_pt: sp.font_size_pt,
                color_rgb: sp.color_rgb,
                bold: sp.bold,
            });
        }
        lines.push(RawLine {
            y,
            x_min,
            x_max,
            max_font_size,
            has_tab,
            runs,
        });
    }
    lines
}

/// Cluster sorted or unsorted f64 coordinates within `tol` using group means.
fn cluster_coords(mut vals: Vec<f64>, tol: f64) -> Vec<f64> {
    if vals.is_empty() {
        return Vec::new();
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mut clusters: Vec<(f64, usize)> = Vec::new();
    for v in vals {
        if let Some((sum, cnt)) = clusters.last_mut() {
            if (v - *sum / (*cnt as f64)).abs() <= tol {
                *sum += v;
                *cnt += 1;
                continue;
            }
        }
        clusters.push((v, 1));
    }
    clusters.into_iter().map(|(s, c)| s / (c as f64)).collect()
}

fn segs_connect(a: &RawSegment, b: &RawSegment, tol: f64) -> bool {
    a.max_x() + tol >= b.min_x()
        && b.max_x() + tol >= a.min_x()
        && a.max_y() + tol >= b.min_y()
        && b.max_y() + tol >= a.min_y()
}

/// Reconstruct general 2D bordered grid tables (including merged col/row spans) purely from
/// connected components of horizontal & vertical PDF line segments.
fn extract_grid_tables(
    segments: &[RawSegment],
    spans: &mut Vec<RawSpan>,
    default_line_spacing: f64,
    body_font_name: &str,
    body_font_size_pt: f64,
) -> (Vec<PositionedElement>, Vec<RawRule>) {
    let tol = 3.0f64;
    let n = segments.len();
    let mut visited = vec![false; n];
    let mut tables: Vec<PositionedElement> = Vec::new();
    let mut consumed_seg = vec![false; n];

    for start in 0..n {
        if visited[start] {
            continue;
        }
        let mut comp = Vec::new();
        let mut queue = VecDeque::new();
        visited[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            comp.push(u);
            for v in 0..n {
                if !visited[v] && segs_connect(&segments[u], &segments[v], tol) {
                    visited[v] = true;
                    queue.push_back(v);
                }
            }
        }

        let h_segs: Vec<&RawSegment> = comp
            .iter()
            .map(|&i| &segments[i])
            .filter(|s| s.is_horizontal())
            .collect();
        let v_segs: Vec<&RawSegment> = comp
            .iter()
            .map(|&i| &segments[i])
            .filter(|s| s.is_vertical())
            .collect();

        if h_segs.len() < 2 || v_segs.len() < 2 {
            continue;
        }

        let mut xs = cluster_coords(v_segs.iter().map(|s| s.mid_x()).collect(), tol);
        let mut ys = cluster_coords(h_segs.iter().map(|s| s.mid_y()).collect(), tol);
        xs.sort_by(|a, b| a.total_cmp(b));
        ys.sort_by(|a, b| b.total_cmp(a)); // top-to-bottom

        if xs.len() < 2 || ys.len() < 2 {
            continue;
        }
        let x_left = xs[0];
        let x_right = *xs.last().unwrap();
        let y_top = ys[0];
        let y_bot = *ys.last().unwrap();
        if (x_right - x_left) < 40.0 || (y_top - y_bot) < 14.0 {
            continue;
        }

        for &i in &comp {
            consumed_seg[i] = true;
        }

        let h_border = |y: f64, x0: f64, x1: f64| -> f64 {
            let need = (x1 - x0).max(1.0) * 0.6;
            let mut covered = 0.0f64;
            let mut thick = 0.0f64;
            for s in &h_segs {
                if (s.mid_y() - y).abs() <= tol {
                    let ov = (s.max_x().min(x1) - s.min_x().max(x0)).max(0.0);
                    if ov > 0.0 {
                        covered += ov;
                        thick = thick.max(s.thickness);
                    }
                }
            }
            if covered >= need { thick.max(0.5) } else { 0.0 }
        };

        let v_border = |x: f64, yb: f64, yt: f64| -> f64 {
            let need = (yt - yb).max(1.0) * 0.6;
            let mut covered = 0.0f64;
            let mut thick = 0.0f64;
            for s in &v_segs {
                if (s.mid_x() - x).abs() <= tol {
                    let ov = (s.max_y().min(yt) - s.min_y().max(yb)).max(0.0);
                    if ov > 0.0 {
                        covered += ov;
                        thick = thick.max(s.thickness);
                    }
                }
            }
            if covered >= need { thick.max(0.5) } else { 0.0 }
        };

        // Partition spans belonging inside this table bounding box.
        let mut table_spans = Vec::new();
        let mut remaining_spans = Vec::with_capacity(spans.len());
        for sp in spans.drain(..) {
            let cx = (sp.x + sp.end_x) * 0.5;
            let cy = sp.y + sp.font_size_pt * 0.35;
            if cx >= x_left - tol && cx <= x_right + tol && cy >= y_bot - tol && cy <= y_top + tol {
                table_spans.push(sp);
            } else {
                remaining_spans.push(sp);
            }
        }
        *spans = remaining_spans;

        let nrows = ys.len() - 1;
        let ncols = xs.len() - 1;
        let col_widths_pt: Vec<f64> = (0..ncols).map(|c| (xs[c + 1] - xs[c]).max(8.0)).collect();

        // Build cell ownership grid considering horizontal merges (missing interior vertical line)
        // and vertical merges (missing interior horizontal line).
        let mut owner: Vec<Vec<(usize, usize)>> = vec![vec![(0, 0); ncols]; nrows];
        let mut cell_col_span: Vec<Vec<usize>> = vec![vec![1; ncols]; nrows];
        let mut cell_v_cont: Vec<Vec<bool>> = vec![vec![false; ncols]; nrows];
        let mut cell_v_restart: Vec<Vec<bool>> = vec![vec![false; ncols]; nrows];
        let mut skip = vec![vec![false; ncols]; nrows];
        let mut row_cells_meta: Vec<Vec<(usize, usize)>> = vec![Vec::new(); nrows];

        for r in 0..nrows {
            let mut c = 0;
            while c < ncols {
                if skip[r][c] {
                    c += 1;
                    continue;
                }
                let mut span = 1usize;
                while c + span < ncols && v_border(xs[c + span], ys[r + 1], ys[r]) == 0.0 {
                    span += 1;
                }
                cell_col_span[r][c] = span;

                // Vertical continuation if top border missing and previous row has exact same (c, span).
                let cont = r > 0
                    && h_border(ys[r], xs[c], xs[c + span]) == 0.0
                    && !skip[r - 1][c]
                    && cell_col_span[r - 1][c] == span;

                if cont {
                    cell_v_cont[r][c] = true;
                    let orig = owner[r - 1][c];
                    cell_v_restart[orig.0][orig.1] = true;
                    for cc in c..c + span {
                        owner[r][cc] = orig;
                        if cc > c {
                            skip[r][cc] = true;
                        }
                    }
                } else {
                    for cc in c..c + span {
                        owner[r][cc] = (r, c);
                        if cc > c {
                            skip[r][cc] = true;
                        }
                    }
                }
                row_cells_meta[r].push((c, span));
                c += span;
            }
        }

        // Assign table spans to their owning non-continued cell.
        let mut cell_spans: HashMap<(usize, usize), Vec<RawSpan>> = HashMap::new();
        for sp in table_spans {
            let cx = (sp.x + sp.end_x) * 0.5;
            let cy = sp.y + sp.font_size_pt * 0.35;
            let mut ri = nrows - 1;
            for r in 0..nrows {
                if cy >= ys[r + 1] - tol && cy <= ys[r] + tol {
                    ri = r;
                    break;
                }
            }
            let mut ci = ncols - 1;
            for c in 0..ncols {
                if cx >= xs[c] - tol && cx <= xs[c + 1] + tol {
                    ci = c;
                    break;
                }
            }
            let target = owner[ri][ci];
            cell_spans.entry(target).or_default().push(sp);
        }

        let mut rows = Vec::with_capacity(nrows);
        for r in 0..nrows {
            let height_pt = (ys[r] - ys[r + 1]).max(12.0);
            let mut cells = Vec::with_capacity(row_cells_meta[r].len());
            for &(c, span) in &row_cells_meta[r] {
                let x0 = xs[c];
                let x1 = xs[c + span];
                let yt = ys[r];
                let yb = ys[r + 1];
                let is_cont = cell_v_cont[r][c];
                let paragraphs = if is_cont {
                    Vec::new()
                } else {
                    let cs = cell_spans.remove(&(r, c)).unwrap_or_default();
                    let cell_lines = cluster_spans_into_lines(cs);
                    if cell_lines.is_empty() {
                        Vec::new()
                    } else {
                        let cw = (x1 - x0).max(20.0);
                        cell_lines
                            .into_iter()
                            .map(|l| {
                                let lg = (l.x_min - x0).max(0.0);
                                let rg = (x1 - l.x_max).max(0.0);
                                let align = if (lg - rg).abs() < 12.0 && lg > 6.0 && rg > 6.0 {
                                    TextAlign::Center
                                } else if rg < 6.0 && lg > cw * 0.35 {
                                    TextAlign::Right
                                } else {
                                    TextAlign::Left
                                };
                                ParagraphBlock {
                                    runs: l.runs,
                                    align,
                                    left_indent_pt: 0.0,
                                    hanging_indent_pt: 0.0,
                                    first_line_indent_chars: 0,
                                    heading_level: None,
                                    space_before_pt: 0.0,
                                    line_spacing_pt: default_line_spacing
                                        .min(l.max_font_size * 1.45)
                                        .max(body_font_size_pt * 1.1),
                                    has_right_tab: l.has_tab,
                                    right_tab_pos_pt: (cw - 6.0).max(10.0),
                                }
                            })
                            .collect()
                    }
                };

                // Silence unused warning if font name is only needed for fallback.
                let _ = body_font_name;

                cells.push(TableCell {
                    paragraphs,
                    col_span: span,
                    row_span: 1,
                    v_merge_restart: cell_v_restart[r][c],
                    v_merge_continue: is_cont,
                    top_border_pt: h_border(yt, x0, x1),
                    bottom_border_pt: h_border(yb, x0, x1),
                    left_border_pt: v_border(x0, yb, yt),
                    right_border_pt: v_border(x1, yb, yt),
                });
            }
            rows.push(TableRow { cells, height_pt });
        }

        tables.push(PositionedElement {
            y_top,
            y_bottom: y_bot,
            elem: PageElement::Table(TableBlock {
                col_widths_pt,
                rows,
                space_before_pt: 0.0,
            }),
        });
    }

    let mut rules = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        if !consumed_seg[i] && seg.is_horizontal() {
            rules.push(RawRule {
                y: seg.mid_y(),
                width: seg.max_x() - seg.min_x(),
                thickness: seg.thickness,
            });
        }
    }

    (tables, rules)
}

/// Pure XY-Cut vertical gutter detector for general multi-column reading order.
/// Returns ordered regions `(spans, region_left, region_right)`.
fn split_columns_xy_cut(
    spans: Vec<RawSpan>,
    page_w: f64,
    body_left: f64,
    body_right: f64,
) -> Vec<(Vec<RawSpan>, f64, f64)> {
    let body_width = (body_right - body_left).max(200.0);
    if spans.len() < 8 {
        return vec![(spans, body_left, body_right)];
    }

    // Consider only narrower spans (< 52% body width) when searching for a vertical gutter.
    let mut intervals: Vec<(f64, f64)> = spans
        .iter()
        .filter(|s| (s.end_x - s.x) < body_width * 0.52)
        .map(|s| (s.x, s.end_x))
        .collect();
    if intervals.len() < 8 {
        return vec![(spans, body_left, body_right)];
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (l, r) in intervals {
        if let Some(last) = merged.last_mut() {
            if l <= last.1 {
                last.1 = last.1.max(r);
                continue;
            }
        }
        merged.push((l, r));
    }

    // Pick the widest clear gutter inside [0.28 * page_w, 0.72 * page_w].
    let mut best_gutter: Option<(f64, f64)> = None;
    for w in merged.windows(2) {
        let g_left = w[0].1;
        let g_right = w[1].0;
        let g_w = g_right - g_left;
        let g_mid = (g_left + g_right) * 0.5;
        if g_w >= 10.0 && g_mid >= page_w * 0.28 && g_mid <= page_w * 0.72 {
            if best_gutter.map_or(true, |b| g_w > (b.1 - b.0)) {
                best_gutter = Some((g_left, g_right));
            }
        }
    }
    let Some((g_left, g_right)) = best_gutter else {
        return vec![(spans, body_left, body_right)];
    };
    let g_mid = (g_left + g_right) * 0.5;

    // Identify spans crossing the gutter vs strictly left / strictly right.
    let mut left_ys = Vec::new();
    let mut right_ys = Vec::new();
    for s in &spans {
        let crosses = s.x < g_right - 1.0 && s.end_x > g_left + 1.0;
        if crosses {
            continue;
        }
        if s.end_x <= g_left + 1.0 {
            left_ys.push(s.y);
        } else if s.x >= g_right - 1.0 {
            right_ys.push(s.y);
        }
    }
    let left_rows = cluster_coords(left_ys.clone(), 4.0);
    let right_rows = cluster_coords(right_ys.clone(), 4.0);
    if left_rows.len() < 4 || right_rows.len() < 4 {
        return vec![(spans, body_left, body_right)];
    }

    // Find vertical extent of the multi-column band (exclude crossing spans above/below).
    let mut col_band_top = left_rows
        .iter()
        .chain(right_rows.iter())
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let mut col_band_bot = left_rows
        .iter()
        .chain(right_rows.iter())
        .copied()
        .fold(f64::INFINITY, f64::min);

    // Ensure no crossing span lies inside the column band; if one does, fail safe to single-column.
    for s in &spans {
        let crosses = s.x < g_right - 1.0 && s.end_x > g_left + 1.0;
        if crosses {
            if s.y > col_band_bot - 4.0 && s.y < col_band_top + 4.0 {
                return vec![(spans, body_left, body_right)];
            }
            if s.y >= col_band_top + 4.0 {
                col_band_top = col_band_top.min(s.y - 2.0);
            }
            if s.y <= col_band_bot - 4.0 {
                col_band_bot = col_band_bot.max(s.y + 2.0);
            }
        }
    }

    let mut top = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut bot = Vec::new();

    for s in spans {
        if s.y > col_band_top + 2.0 {
            top.push(s);
        } else if s.y < col_band_bot - 2.0 {
            bot.push(s);
        } else if (s.x + s.end_x) * 0.5 < g_mid {
            left.push(s);
        } else {
            right.push(s);
        }
    }

    let mut regions = Vec::new();
    if !top.is_empty() {
        regions.push((top, body_left, body_right));
    }
    if !left.is_empty() {
        regions.push((left, body_left, g_left));
    }
    if !right.is_empty() {
        regions.push((right, g_right, body_right));
    }
    if !bot.is_empty() {
        regions.push((bot, body_left, body_right));
    }
    regions
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_page_elements(
    page_number: usize,
    page_w: f64,
    page_h: f64,
    margins: PageMargins,
    pdf_body_left: f64,
    body_right: f64,
    default_line_spacing: f64,
    body_font_name: &str,
    body_font_size_pt: f64,
    spans: Vec<RawSpan>,
    images: Vec<RawImagePlacement>,
    table_elements: Vec<PositionedElement>,
    raw_rules: Vec<RawRule>,
) -> (Vec<PageElement>, Option<FooterHit>, f64, bool) {
    let body_width = (body_right - pdf_body_left).max(200.0);

    // 1. Deduplicate standalone full-width horizontal divider rules (tables already extracted).
    let mut dedup_rules: Vec<RawRule> = Vec::new();
    for r in raw_rules {
        if r.width > body_width * 0.55 && !dedup_rules.iter().any(|e| (e.y - r.y).abs() < 4.0) {
            dedup_rules.push(r);
        }
    }

    // 3. Filter page-number footer spans inside top/bottom margin strips WITHOUT merging
    //    across horizontal column gutters (so XY-Cut sees true per-column spans).
    let mut footer_hit: Option<FooterHit> = None;
    let mut margin_spans: Vec<RawSpan> = Vec::new();
    let mut body_spans: Vec<RawSpan> = Vec::with_capacity(spans.len());
    for sp in spans {
        if sp.y <= 96.0 || sp.y >= page_h - 55.0 {
            margin_spans.push(sp);
        } else {
            body_spans.push(sp);
        }
    }
    for line in cluster_spans_into_lines(margin_spans) {
        let plain = line.plain_text();
        let trimmed = plain.trim();
        if is_page_number_line(trimmed, line.y, page_h) {
            let (fn_name, fs) = line
                .runs
                .first()
                .map(|r| (r.font_name.clone(), r.font_size_pt))
                .unwrap_or_else(|| (body_font_name.to_string(), body_font_size_pt));
            footer_hit = Some(FooterHit {
                page_number,
                page_w,
                text: trimmed.to_string(),
                x_min: line.x_min,
                x_max: line.x_max,
                y: line.y,
                font_name: fn_name,
                font_size_pt: fs,
            });
        } else if !trimmed.is_empty() {
            let mut cursor_x = line.x_min;
            for run in line.runs {
                let w = estimate_em_width(&run.text) * run.font_size_pt;
                body_spans.push(RawSpan {
                    x: cursor_x,
                    y: line.y,
                    end_x: cursor_x + w,
                    contains_tab: run.text.contains('\t'),
                    font_name: run.font_name,
                    font_size_pt: run.font_size_pt,
                    color_rgb: run.color_rgb,
                    bold: run.bold,
                    text: run.text,
                });
                cursor_x += w;
            }
        }
    }

    // 4. General XY-Cut multi-column ordering (single-column docs return 1 region untouched).
    let regions = split_columns_xy_cut(body_spans, page_w, pdf_body_left, body_right);
    let is_multi_column = regions.len() > 1;

    let mut positioned: Vec<PositionedElement> = Vec::new();
    let mut last_para_full_width = false;

    for (region_spans, r_left, r_right) in regions {
        let lines = cluster_spans_into_lines(region_spans);
        if let Some(last) = lines.last() {
            last_para_full_width = last.x_max >= r_right - last.max_font_size * 3.5;
        }
        let region_elems = assemble_region_paragraphs(
            lines,
            r_left,
            r_right,
            pdf_body_left,
            default_line_spacing,
            body_font_name,
            body_font_size_pt,
            &dedup_rules,
        );
        positioned.extend(region_elems);
    }

    // If multi-column, keep reading order across columns while anchoring images/tables/rules by Y.
    for img in images {
        let center_x = img.x + img.width_pt * 0.5;
        let align = if (center_x - page_w * 0.5).abs() < 36.0 {
            TextAlign::Center
        } else {
            TextAlign::Left
        };
        positioned.push(PositionedElement {
            y_top: img.y_top,
            y_bottom: img.y_bottom,
            elem: PageElement::Image(ImageBlock {
                format: img.format,
                bytes: img.bytes,
                width_pt: img.width_pt,
                height_pt: img.height_pt,
                align,
                left_indent_pt: if align == TextAlign::Left {
                    (img.x - pdf_body_left).max(0.0)
                } else {
                    0.0
                },
                space_before_pt: 0.0,
                alt_text: img.alt_text,
            }),
        });
    }

    positioned.extend(table_elements);

    for r in dedup_rules {
        positioned.push(PositionedElement {
            y_top: r.y + r.thickness * 0.5,
            y_bottom: r.y - r.thickness * 0.5,
            elem: PageElement::HorizontalRule(HorizontalRuleBlock {
                space_before_pt: 0.0,
                thickness_pt: r.thickness,
            }),
        });
    }

    // Only sort purely by Y on single-column pages; multi-column pages preserve XY-Cut column order!
    if !is_multi_column {
        positioned.sort_by(|a, b| b.y_top.total_cmp(&a.y_top));
    }

    let lowest_y_bottom = positioned
        .iter()
        .map(|p| p.y_bottom)
        .fold(page_h, f64::min);

    let mut prev_bottom = page_h - margins.top_pt;
    let mut elements = Vec::with_capacity(positioned.len());

    for (idx, mut item) in positioned.into_iter().enumerate() {
        let raw_gap = (prev_bottom - item.y_top).max(0.0);
        let is_rule = matches!(item.elem, PageElement::HorizontalRule(_));
        let space_before = if is_multi_column {
            if raw_gap > 18.0 && idx > 0 && item.y_top < prev_bottom {
                (raw_gap - 14.0).min(120.0)
            } else {
                0.0
            }
        } else if idx == 0 {
            if raw_gap > 16.0 {
                (raw_gap - 6.0).min(220.0)
            } else {
                0.0
            }
        } else if is_rule && raw_gap > 80.0 {
            (raw_gap - 60.0).clamp(24.0, 115.0)
        } else if raw_gap > 18.0 {
            (raw_gap - 14.0).min(220.0)
        } else {
            0.0
        };

        match &mut item.elem {
            PageElement::Paragraph(p) => p.space_before_pt = space_before,
            PageElement::Image(im) => im.space_before_pt = space_before,
            PageElement::HorizontalRule(hr) => hr.space_before_pt = space_before,
            PageElement::Table(tbl) => tbl.space_before_pt = space_before,
            PageElement::BottomRuledBox(_) => {}
        }
        prev_bottom = item.y_bottom;
        elements.push(item.elem);
    }

    (elements, footer_hit, lowest_y_bottom, last_para_full_width)
}

#[allow(clippy::too_many_arguments)]
fn assemble_region_paragraphs(
    lines: Vec<RawLine>,
    region_left: f64,
    region_right: f64,
    doc_body_left: f64,
    default_line_spacing: f64,
    body_font_name: &str,
    body_font_size_pt: f64,
    dedup_rules: &[RawRule],
) -> Vec<PositionedElement> {
    let mut positioned = Vec::new();

    struct ActivePara {
        first_y_top: f64,
        last_y_baseline: f64,
        first_x_min: f64,
        last_x_max: f64,
        last_fs: f64,
        line_dy_sum: f64,
        line_dy_cnt: usize,
        hang_x: Option<f64>,
        last_ends_terminal_punct: bool,
        last_run_style: Option<(String, f64, bool)>,
        block: ParagraphBlock,
    }

    let mut cur: Option<ActivePara> = None;

    let flush_cur = |cur: &mut Option<ActivePara>, out: &mut Vec<PositionedElement>| {
        if let Some(mut ap) = cur.take() {
            if ap.line_dy_cnt > 0 {
                ap.block.line_spacing_pt = (ap.line_dy_sum / ap.line_dy_cnt as f64).clamp(12.0, 44.0);
            }
            let total_chars: usize = ap
                .block
                .runs
                .iter()
                .map(|r| r.text.chars().filter(|c| !c.is_whitespace()).count())
                .sum();
            if ap.line_dy_cnt >= 2 || total_chars > 50 {
                ap.block.heading_level = None;
            }
            out.push(PositionedElement {
                y_top: ap.first_y_top,
                y_bottom: ap.last_y_baseline,
                elem: PageElement::Paragraph(ap.block),
            });
        }
    };

    for line in lines {
        let plain = line.plain_text();
        let trimmed = plain.trim();
        let left_gap = (line.x_min - region_left).max(0.0);
        let right_gap = (region_right - line.x_max).max(0.0);
        let ends_sentence = ends_with_terminal_punct(trimmed);
        let is_standard_2char_indent = (left_gap - 2.0 * line.max_font_size).abs() < 6.0
            && (line.max_font_size - body_font_size_pt).abs() < 1.5;

        let line_w = (line.x_max - line.x_min).max(1.0);
        let region_w = (region_right - region_left).max(1.0);
        // Pure symmetry geometry — zero language keywords.
        // Inset full-width lines (e.g. >= 78% of column width) are not centered titles.
        let is_centered = !line.has_tab
            && line_w < region_w * 0.78
            && (left_gap - right_gap).abs() < 22.0
            && left_gap > line.max_font_size * 1.2
            && right_gap > line.max_font_size * 1.2
            && !(is_standard_2char_indent && ends_sentence)
            && !trimmed.ends_with('：')
            && !trimmed.ends_with(':');

        let indent_pt = (line.x_min - region_left).max(0.0);
        let has_2char_indent = !is_centered
            && !line.has_tab
            && indent_pt >= line.max_font_size * 1.55
            && indent_pt <= line.max_font_size * 2.65;
        let has_large_left_offset =
            !is_centered && !line.has_tab && indent_pt > line.max_font_size * 2.65;

        let heading_level = detect_heading_level(
            trimmed,
            &line,
            is_centered,
            body_font_name,
            body_font_size_pt,
        );

        let cur_line_ends_punct = ends_sentence;
        let cur_first_style = line
            .runs
            .first()
            .map(|r| (r.font_name.clone(), r.font_size_pt, r.bold));
        let cur_last_style = line
            .runs
            .last()
            .map(|r| (r.font_name.clone(), r.font_size_pt, r.bold));

        // Pure geometric continuation decision: normal prose wrap OR hanging-indent continuation.
        let merge_mode = if let Some(ref ap) = cur {
            let dy = ap.last_y_baseline - line.y;
            let normal_gap = dy > 0.0 && dy <= ap.last_fs * 2.25;
            let no_rule_between = !dedup_rules
                .iter()
                .any(|r| r.y < ap.last_y_baseline && r.y > line.y);
            let filled_line = ap.last_x_max >= region_right - ap.last_fs * 3.5;

            let common_ok = normal_gap
                && no_rule_between
                && !line.has_tab
                && !ap.block.has_right_tab
                && ap.block.align == TextAlign::Left
                && !is_centered
                && heading_level.is_none()
                && ap.block.heading_level.is_none()
                && filled_line;

            let is_hanging_cont = common_ok
                && !ap.last_ends_terminal_punct
                && match ap.hang_x {
                    Some(hx) => (line.x_min - hx).abs() <= 6.0,
                    None => {
                        line.x_min >= ap.first_x_min + line.max_font_size * 1.3
                            && line.x_min <= ap.first_x_min + line.max_font_size * 5.5
                    }
                };

            let style_changed_at_start = match (&ap.last_run_style, &cur_first_style) {
                (Some((pf, pfs, pb)), Some((cf, cfs, cb))) => {
                    pf != cf || (pfs - cfs).abs() >= 1.0 || pb != cb
                }
                _ => false,
            };

            let is_normal_cont = common_ok
                && ap.hang_x.is_none()
                && !has_2char_indent
                && !has_large_left_offset
                && !style_changed_at_start;

            if is_hanging_cont {
                Some(2u8)
            } else if is_normal_cont {
                Some(1u8)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(mode) = merge_mode {
            if let Some(ref mut ap) = cur {
                let dy = ap.last_y_baseline - line.y;
                ap.line_dy_sum += dy;
                ap.line_dy_cnt += 1;
                if mode == 2 && ap.hang_x.is_none() {
                    ap.hang_x = Some(line.x_min);
                    let hang = (line.x_min - ap.first_x_min).max(0.0);
                    ap.block.left_indent_pt = (ap.first_x_min - doc_body_left).max(0.0) + hang;
                    ap.block.hanging_indent_pt = hang;
                    ap.block.first_line_indent_chars = 0;
                }
                append_runs(&mut ap.block.runs, line.runs);
                ap.last_y_baseline = line.y;
                ap.last_x_max = line.x_max;
                ap.last_fs = line.max_font_size;
                ap.last_ends_terminal_punct = cur_line_ends_punct;
                ap.last_run_style = cur_last_style;
            }
        } else {
            flush_cur(&mut cur, &mut positioned);

            let align = if is_centered {
                TextAlign::Center
            } else {
                TextAlign::Left
            };

            let (left_indent_pt, first_line_indent_chars) = if is_centered {
                (0.0, 0)
            } else if line.has_tab {
                ((line.x_min - doc_body_left).max(0.0), 0)
            } else if has_large_left_offset {
                (indent_pt, 0)
            } else if has_2char_indent {
                (0.0, 2)
            } else {
                ((line.x_min - region_left).clamp(0.0, line.max_font_size * 2.2), 0)
            };

            let block = ParagraphBlock {
                runs: line.runs,
                align,
                left_indent_pt,
                hanging_indent_pt: 0.0,
                first_line_indent_chars,
                heading_level,
                space_before_pt: 0.0,
                line_spacing_pt: default_line_spacing,
                has_right_tab: line.has_tab,
                right_tab_pos_pt: (region_right - region_left).max(200.0),
            };
            cur = Some(ActivePara {
                first_y_top: line.y + line.max_font_size,
                last_y_baseline: line.y,
                first_x_min: line.x_min,
                last_x_max: line.x_max,
                last_fs: line.max_font_size,
                line_dy_sum: 0.0,
                line_dy_cnt: 0,
                hang_x: None,
                last_ends_terminal_punct: cur_line_ends_punct,
                last_run_style: cur_last_style,
                block,
            });
        }
    }
    flush_cur(&mut cur, &mut positioned);
    positioned
}

/// Purely geometric detection of a trailing rule-bounded block flush to the bottom page margin.
/// Zero language or document-type keywords.
fn collapse_trailing_ruled_box(page: &mut PageLayout, margins: PageMargins, lowest_y_bottom: f64) {
    if !matches!(page.elements.last(), Some(PageElement::HorizontalRule(_))) {
        return;
    }

    let mut start_idx: Option<usize> = None;
    for i in (0..page.elements.len()).rev() {
        match &page.elements[i] {
            PageElement::HorizontalRule(_) => start_idx = Some(i),
            PageElement::Paragraph(_) => {}
            _ => break,
        }
    }
    let Some(start_idx) = start_idx else {
        return;
    };

    let tail = &page.elements[start_idx..];
    let mut rule_count = 0usize;
    let mut para_count = 0usize;
    let mut opening_gap = 0.0f64;

    for (idx, elem) in tail.iter().enumerate() {
        match elem {
            PageElement::HorizontalRule(hr) => {
                if idx == 0 {
                    opening_gap = hr.space_before_pt;
                }
                rule_count += 1;
            }
            PageElement::Paragraph(_) => {
                para_count += 1;
            }
            _ => return,
        }
    }

    let near_bottom = start_idx > 0 && lowest_y_bottom <= margins.bottom_pt + 45.0;
    if rule_count < 2 || para_count == 0 || (opening_gap < 24.0 && !near_bottom) {
        return;
    }

    let drained: Vec<PageElement> = page.elements.drain(start_idx..).collect();
    let mut rule_thicknesses = Vec::with_capacity(rule_count);
    let mut rows: Vec<Vec<ParagraphBlock>> = Vec::new();
    let mut current_row: Vec<ParagraphBlock> = Vec::new();

    for elem in drained {
        match elem {
            PageElement::HorizontalRule(hr) => {
                rule_thicknesses.push(hr.thickness_pt);
                if !current_row.is_empty() {
                    rows.push(std::mem::take(&mut current_row));
                }
            }
            PageElement::Paragraph(mut p) => {
                p.space_before_pt = 0.0;
                current_row.push(p);
            }
            _ => {}
        }
    }
    if !current_row.is_empty() {
        rows.push(current_row);
    }
    if rows.is_empty() {
        return;
    }

    let top_rule_pt = rule_thicknesses.first().copied().unwrap_or(1.0);
    let bottom_rule_pt = rule_thicknesses.last().copied().unwrap_or(1.0);
    let middle_rule_pt = if rule_thicknesses.len() >= 3 {
        rule_thicknesses[1]
    } else {
        0.75
    };

    page.elements.push(PageElement::BottomRuledBox(RuledBoxBlock {
        top_rule_pt,
        middle_rule_pt,
        bottom_rule_pt,
        rows,
    }));
}

fn append_runs(dst: &mut Vec<TextRun>, src: Vec<TextRun>) {
    for run in src {
        if let Some(last) = dst.last_mut() {
            if last.font_name == run.font_name
                && (last.font_size_pt - run.font_size_pt).abs() < 0.6
                && last.color_rgb == run.color_rgb
                && last.bold == run.bold
            {
                last.text.push_str(&run.text);
                continue;
            }
        }
        dst.push(run);
    }
}

fn ends_with_terminal_punct(trimmed: &str) -> bool {
    trimmed
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '。' | '！' | '？' | '；' | '.' | '!' | '?'))
}

/// Detect universal page numbers in top/bottom margin strips (e.g. `— 1 —`, `- 2 -`, `Page 3`, `1/10`).
fn is_page_number_line(trimmed: &str, y: f64, page_h: f64) -> bool {
    if y > 96.0 && y < page_h - 55.0 {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() || compact.len() > 18 {
        return false;
    }
    let mut s = compact.as_str();
    for prefix in ["Page", "page", "PAGE", "P.", "p.", "第"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    if let Some(rest) = s.strip_suffix('页') {
        s = rest;
    }
    let stripped = s.trim_matches(|c| {
        matches!(c, '—' | '-' | '–' | '|' | '[' | ']' | '(' | ')')
    });
    if stripped.is_empty() {
        return false;
    }
    if let Some((num, den)) = stripped.split_once('/') {
        return !num.is_empty()
            && !den.is_empty()
            && num.len() <= 5
            && den.len() <= 5
            && num.chars().all(|c| c.is_ascii_digit())
            && den.chars().all(|c| c.is_ascii_digit());
    }
    stripped.len() <= 6 && stripped.chars().all(|c| c.is_ascii_digit())
}

/// Pure document-relative typographic heading detection (zero keywords or hardcoded font names).
fn detect_heading_level(
    trimmed: &str,
    line: &RawLine,
    is_centered: bool,
    body_font_name: &str,
    body_font_size_pt: f64,
) -> Option<u8> {
    let char_count = trimmed.chars().count();
    if trimmed.is_empty()
        || char_count > 36
        || ends_with_terminal_punct(trimmed)
        || trimmed.ends_with('：')
        || trimmed.ends_with(':')
        || line.has_tab
    {
        return None;
    }
    let (primary_font, primary_bold) = line
        .runs
        .first()
        .map(|r| (r.font_name.as_str(), r.bold))
        .unwrap_or(("", false));

    if (is_centered && line.max_font_size >= body_font_size_pt * 1.25)
        || line.max_font_size >= body_font_size_pt * 1.45
    {
        return Some(1);
    }
    if line.max_font_size >= body_font_size_pt * 1.15
        || (is_centered
            && line.max_font_size >= body_font_size_pt * 0.98
            && char_count >= 3
            && (primary_bold || primary_font != body_font_name))
    {
        return Some(2);
    }
    if !is_centered
        && line.max_font_size >= body_font_size_pt * 1.08
        && primary_bold
        && char_count <= 28
    {
        return Some(3);
    }
    None
}

fn pop_matrix(operands: &[Token]) -> Option<Matrix> {
    let n = operands.len();
    if n < 6 {
        return None;
    }
    let mut m = [0.0f64; 6];
    for i in 0..6 {
        if let Token::Number(v) = operands[n - 6 + i] {
            m[i] = v;
        } else {
            return None;
        }
    }
    Some(Matrix(m))
}

fn last_two_nums(operands: &[Token]) -> (f64, f64) {
    let n = operands.len();
    let a = match operands.get(n.wrapping_sub(2)) {
        Some(Token::Number(v)) => *v,
        _ => 0.0,
    };
    let b = match operands.get(n.wrapping_sub(1)) {
        Some(Token::Number(v)) => *v,
        _ => 0.0,
    };
    (a, b)
}

fn last_rgb(operands: &[Token]) -> [u8; 3] {
    let n = operands.len();
    let mut rgb = [0u8; 3];
    for i in 0..3 {
        if let Some(Token::Number(v)) = operands.get(n - 3 + i) {
            rgb[i] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    rgb
}

fn tokenize_content_stream(src: &[u8]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < src.len() {
        while i < src.len() && is_pdf_whitespace(src[i]) {
            i += 1;
        }
        if i >= src.len() {
            break;
        }
        match src[i] {
            b'%' => {
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let (s, next) = read_literal_string(src, i);
                out.push(Token::Str(s));
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                let mut depth = 1usize;
                i += 2;
                while i + 1 < src.len() && depth > 0 {
                    if src[i] == b'<' && src[i + 1] == b'<' {
                        depth += 1;
                        i += 2;
                    } else if src[i] == b'>' && src[i + 1] == b'>' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'<' => {
                let (s, next) = read_hex_string(src, i);
                out.push(Token::Str(s));
                i = next;
            }
            b'[' => {
                let (arr, next) = read_array(src, i);
                out.push(Token::Array(arr));
                i = next;
            }
            b'/' => {
                i += 1;
                let start = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                out.push(Token::Name(
                    String::from_utf8_lossy(&src[start..i]).into_owned(),
                ));
            }
            _ => {
                let start = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                if i == start {
                    i += 1;
                    continue;
                }
                let word = String::from_utf8_lossy(&src[start..i]);
                if let Ok(num) = word.parse::<f64>() {
                    out.push(Token::Number(num));
                } else {
                    out.push(Token::Op(word.into_owned()));
                }
            }
        }
    }
    out
}

fn read_literal_string(src: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < src.len() && depth > 0 {
        let b = src[i];
        if b == b'\\' && i + 1 < src.len() {
            i += 1;
            match src[i] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'(' => out.push(b'('),
                b')' => out.push(b')'),
                b'\\' => out.push(b'\\'),
                b'\r' => {
                    if i + 1 < src.len() && src[i + 1] == b'\n' {
                        i += 1;
                    }
                }
                b'\n' => {}
                d if (b'0'..=b'7').contains(&d) => {
                    let mut val = (d - b'0') as u32;
                    for _ in 0..2 {
                        if i + 1 < src.len() && (b'0'..=b'7').contains(&src[i + 1]) {
                            i += 1;
                            val = val * 8 + (src[i] - b'0') as u32;
                        } else {
                            break;
                        }
                    }
                    out.push((val & 0xFF) as u8);
                }
                other => out.push(other),
            }
            i += 1;
        } else if b == b'(' {
            depth += 1;
            out.push(b);
            i += 1;
        } else if b == b')' {
            depth -= 1;
            if depth > 0 {
                out.push(b);
            }
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    (out, i)
}

fn read_hex_string(src: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut hex = Vec::new();
    let mut i = start + 1;
    while i < src.len() && src[i] != b'>' {
        let b = src[i];
        if b.is_ascii_hexdigit() {
            hex.push(b);
        }
        i += 1;
    }
    if i < src.len() && src[i] == b'>' {
        i += 1;
    }
    let mut out = Vec::with_capacity((hex.len() + 1) / 2);
    let mut j = 0;
    while j < hex.len() {
        let hi = hex_nibble(hex[j]);
        let lo = if j + 1 < hex.len() {
            hex_nibble(hex[j + 1])
        } else {
            0
        };
        out.push((hi << 4) | lo);
        j += 2;
    }
    (out, i)
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn read_array(src: &[u8], start: usize) -> (Vec<Token>, usize) {
    let mut items = Vec::new();
    let mut i = start + 1;
    while i < src.len() {
        while i < src.len() && is_pdf_whitespace(src[i]) {
            i += 1;
        }
        if i >= src.len() {
            break;
        }
        if src[i] == b']' {
            i += 1;
            break;
        }
        match src[i] {
            b'(' => {
                let (s, next) = read_literal_string(src, i);
                items.push(Token::Str(s));
                i = next;
            }
            b'<' => {
                let (s, next) = read_hex_string(src, i);
                items.push(Token::Str(s));
                i = next;
            }
            _ => {
                let s = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                if i == s {
                    i += 1;
                    continue;
                }
                if let Ok(num) = String::from_utf8_lossy(&src[s..i]).parse::<f64>() {
                    items.push(Token::Number(num));
                }
            }
        }
    }
    (items, i)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid uncompressed single-page PDF with given content stream and fonts.
    fn build_minimal_pdf(content: &str, fonts_dict: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = vec![0usize; 5];

        offsets[1] = out.len();
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        offsets[2] = out.len();
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

        offsets[3] = out.len();
        let page_obj = format!(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << {fonts_dict} >> >> /Contents 4 0 R >>\nendobj\n"
        );
        out.extend_from_slice(page_obj.as_bytes());

        offsets[4] = out.len();
        let stream_obj = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{content}\nendstream\nendobj\n",
            content.len()
        );
        out.extend_from_slice(stream_obj.as_bytes());

        let xref_off = out.len();
        out.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        for off in &offsets[1..] {
            out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn general_grid_table_with_merged_cells() {
        // 2-row x 2-col table at x=[72, 272, 472], y=[700, 670, 640]; Row 0 has NO center divider (col_span=2).
        let content = "\
1 w
72 700 m 472 700 l S
72 670 m 472 670 l S
72 640 m 472 640 l S
72 640 m 72 700 l S
472 640 m 472 700 l S
272 640 m 272 670 l S
BT /F1 12 Tf 1 0 0 1 200 680 Tm (Merged Header) Tj ET
BT /F1 12 Tf 1 0 0 1 100 650 Tm (Cell A) Tj ET
BT /F1 12 Tf 1 0 0 1 300 650 Tm (Cell B) Tj ET";
        let pdf = build_minimal_pdf(content, "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        assert_eq!(layout.pages.len(), 1);
        let tbl = layout.pages[0].elements.iter().find_map(|e| match e {
            PageElement::Table(t) => Some(t),
            _ => None,
        }).expect("expected Table element");
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0].cells.len(), 1);
        assert_eq!(tbl.rows[0].cells[0].col_span, 2);
        assert_eq!(tbl.rows[1].cells.len(), 2);

        let docx = crate::docx::build_docx(&layout, &crate::docx::DocxOptions::default()).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(docx)).unwrap();
        let mut doc_xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut doc_xml)
            .unwrap();
        assert!(doc_xml.contains("<w:gridSpan w:val=\"2\"/>"));
        assert!(doc_xml.contains("Merged Header"));

        let md = crate::docx::export_markdown(&layout);
        assert!(md.contains("| Merged Header |"));
        assert!(md.contains("| Cell A | Cell B |"));
    }

    #[test]
    fn general_two_column_xy_cut_reading_order() {
        let content = "\
BT /F1 12 Tf 1 0 0 1 72 700 Tm (Left line one A1) Tj ET
BT /F1 12 Tf 1 0 0 1 72 680 Tm (Left line two A2) Tj ET
BT /F1 12 Tf 1 0 0 1 72 660 Tm (Left line three A3) Tj ET
BT /F1 12 Tf 1 0 0 1 72 640 Tm (Left line four A4) Tj ET
BT /F1 12 Tf 1 0 0 1 72 620 Tm (Left line five A5) Tj ET
BT /F1 12 Tf 1 0 0 1 320 700 Tm (Right line one B1) Tj ET
BT /F1 12 Tf 1 0 0 1 320 680 Tm (Right line two B2) Tj ET
BT /F1 12 Tf 1 0 0 1 320 660 Tm (Right line three B3) Tj ET
BT /F1 12 Tf 1 0 0 1 320 640 Tm (Right line four B4) Tj ET
BT /F1 12 Tf 1 0 0 1 320 620 Tm (Right line five B5) Tj ET";
        let pdf = build_minimal_pdf(content, "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        let md = crate::docx::export_markdown(&layout);
        let pos_a5 = md.find("A5").expect("A5 missing");
        let pos_b1 = md.find("B1").expect("B1 missing");
        assert!(
            pos_a5 < pos_b1,
            "Expected left column (A1..A5) before right column (B1..B5), got:\n{}",
            md
        );
    }

    #[test]
    fn general_english_hanging_indent_and_headings() {
        let content = "\
BT /F1 24 Tf 1 0 0 1 220 760 Tm (Annual Report) Tj ET
BT /F1 12 Tf 1 0 0 1 72 700 Tm (This is a normal body paragraph with enough words to establish full page width cleanly right here.) Tj ET
BT /F1 12 Tf 1 0 0 1 72 680 Tm (It wraps naturally to a second line that terminates properly with a period.) Tj ET
BT /F1 12 Tf 1 0 0 1 72 650 Tm (Note: Here is an English hanging-indent remark spanning well past the right margin boundary today) Tj ET
BT /F1 12 Tf 1 0 0 1 108 632 Tm (and continuing cleanly aligned underneath the remark body.) Tj ET";
        let pdf = build_minimal_pdf(
            content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Times-Roman >>",
        );
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        assert_eq!(layout.body_font_name, "Times New Roman");

        let paras: Vec<&ParagraphBlock> = layout.pages[0]
            .elements
            .iter()
            .filter_map(|e| match e {
                PageElement::Paragraph(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(paras[0].heading_level, Some(1), "title should be Heading 1");
        let note = paras
            .iter()
            .find(|p| {
                p.runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<String>()
                    .starts_with("Note:")
            })
            .expect("Note paragraph missing");
        assert!(
            note.hanging_indent_pt > 15.0,
            "expected hanging indent > 15pt, got {}",
            note.hanging_indent_pt
        );

        let docx = crate::docx::build_docx(&layout, &crate::docx::DocxOptions::default()).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(docx)).unwrap();
        let mut styles_xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/styles.xml").unwrap(), &mut styles_xml)
            .unwrap();
        assert!(styles_xml.contains("Times New Roman"));
        assert!(!styles_xml.contains("仿宋_GB2312"));
    }

    #[test]
    fn tounicode_cmap_decoding() {
        let cmap = b"\
1 beginbfchar
<21> <3014>
endbfchar
2 beginbfrange
<22> <23> <3015>
<24> <25> [<300a> <300b>]
endbfrange";
        let map = parse_tounicode_cmap(cmap);
        assert_eq!(map.get(&vec![0x21]).map(String::as_str), Some("〔"));
        assert_eq!(map.get(&vec![0x22]).map(String::as_str), Some("〕"));
        assert_eq!(map.get(&vec![0x24]).map(String::as_str), Some("《"));
        assert_eq!(map.get(&vec![0x25]).map(String::as_str), Some("》"));
    }

    #[test]
    fn founder_eu_decoding() {
        let raw = [0xD4, 0xB2, 0xD4, 0xB0, 0xD4, 0xB1, 0xD4, 0xB5, 0xD2, 0xA1, 0xDB, 0xB1];
        assert_eq!(crate::pdf::decode_founder_eu_bytes(&raw), b"2015 .");
    }

    #[test]
    fn flate_1bpp_monochrome_scan_to_png() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        // 8x2 monochrome bitmap: row 0 = 0xAA, row 1 = 0x55
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[0xAA, 0x55]).unwrap();
        let z = enc.finish().unwrap();
        let dict = b"<< /Type /XObject /Subtype /Image /Width 8 /Height 2 /BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /FlateDecode >>";
        let png = decode_flate_image_to_png(dict, &z).expect("1-bpp scan PNG should decode");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn mixed_portrait_landscape_docx_sections() {
        let layout = DocumentLayout {
            margins: PageMargins {
                top_pt: 72.0,
                bottom_pt: 72.0,
                left_pt: 72.0,
                right_pt: 72.0,
            },
            has_page_numbers: false,
            footer: FooterConfig::default(),
            body_font_name: "Times New Roman".to_string(),
            body_font_size_pt: 12.0,
            char_scale_pct: 100,
            diagnostics: LayoutDiagnostics::default(),
            pages: vec![
                PageLayout {
                    page_number: 1,
                    width_pt: 595.0,
                    height_pt: 842.0,
                    elements: Vec::new(),
                    floating_seals: Vec::new(),
                    footer_text: None,
                    explicit_break_after: true,
                },
                PageLayout {
                    page_number: 2,
                    width_pt: 842.0,
                    height_pt: 595.0,
                    elements: Vec::new(),
                    floating_seals: Vec::new(),
                    footer_text: None,
                    explicit_break_after: false,
                },
            ],
        };
        let docx = crate::docx::build_docx(&layout, &crate::docx::DocxOptions::default()).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(docx)).unwrap();
        let mut doc_xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut doc_xml)
            .unwrap();
        assert_eq!(doc_xml.matches("<w:sectPr>").count(), 2);
        assert!(doc_xml.contains("w:orient=\"landscape\""));
    }

    #[test]
    fn glyph_curves_do_not_pollute_grid_table() {
        // 2x2 table built from thin filled quads (m l l l h f), plus curved glyph outlines
        // with straight vertical strokes inside the cells (both f and S).
        let content = "\
72 700 m 472 700 l 472 699.2 l 72 699.2 l h f
72 670 m 472 670 l 472 669.2 l 72 669.2 l h f
72 640 m 472 640 l 472 639.2 l 72 639.2 l h f
72 639.2 m 72.8 639.2 l 72.8 700 l 72 700 l h f
272 639.2 m 272.8 639.2 l 272.8 700 l 272 700 l h f
471.2 639.2 m 472 639.2 l 472 700 l 471.2 700 l h f
140 672 m 140 698 l 141 698 142 697 142 695 c 142 672 l h f
340 642 m 340 668 l 341 668 342 667 342 665 c h S
BT /F1 12 Tf 1 0 0 1 100 680 Tm (A) Tj ET
BT /F1 12 Tf 1 0 0 1 300 680 Tm (B) Tj ET
BT /F1 12 Tf 1 0 0 1 100 650 Tm (C) Tj ET
BT /F1 12 Tf 1 0 0 1 300 650 Tm (D) Tj ET";
        let pdf = build_minimal_pdf(
            content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        );
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        let tbl = layout.pages[0]
            .elements
            .iter()
            .find_map(|e| match e {
                PageElement::Table(t) => Some(t),
                _ => None,
            })
            .expect("expected Table element");
        assert_eq!(tbl.rows.len(), 2, "expected 2 rows");
        assert_eq!(tbl.col_widths_pt.len(), 2, "expected strictly 2 columns with no glyph noise");
        assert_eq!(tbl.rows[0].cells.len(), 2);
        assert_eq!(tbl.rows[1].cells.len(), 2);
    }

    #[test]
    fn tj_large_kern_splits_table_columns() {
        let content = "\
1 w
100 700 m 400 700 l S
100 670 m 400 670 l S
100 670 m 100 700 l S
250 670 m 250 700 l S
400 670 m 400 700 l S
BT /F1 12 Tf 1 0 0 1 180 680 Tm [(3.0)-11000(1.0)] TJ ET";
        let pdf = build_minimal_pdf(
            content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Times-Roman >>",
        );
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        let tbl = layout.pages[0]
            .elements
            .iter()
            .find_map(|e| match e {
                PageElement::Table(t) => Some(t),
                _ => None,
            })
            .expect("expected Table element");
        assert_eq!(tbl.rows.len(), 1);
        assert_eq!(tbl.rows[0].cells.len(), 2);
        let c0: String = tbl.rows[0].cells[0]
            .paragraphs
            .iter()
            .flat_map(|p| p.runs.iter().map(|r| r.text.as_str()))
            .collect();
        let c1: String = tbl.rows[0].cells[1]
            .paragraphs
            .iter()
            .flat_map(|p| p.runs.iter().map(|r| r.text.as_str()))
            .collect();
        assert_eq!(c0.trim(), "3.0");
        assert_eq!(c1.trim(), "1.0");
        assert!(!c0.contains('\t') && !c1.contains('\t'));
    }

    #[test]
    fn subset_and_gdi_font_names_sanitized() {
        assert_eq!(map_to_word_font_name("TT3F6o00+ZBSAjh-12"), "Times New Roman");
        assert_eq!(map_to_word_font_name("仿宋_GB2312+ZBQDNp-1"), "仿宋_GB2312");
        assert_eq!(map_to_word_font_name("TimesNewRoman,Bold"), "Times New Roman");
        assert_eq!(map_to_word_font_name("FzBookMaker0DlFont00+ZGVBFA-1"), "宋体");
        assert_eq!(map_to_word_font_name("ABCDEF+SimSun"), "宋体");
        assert_eq!(map_to_word_font_name("KTJ+ZIFD5W-1"), "楷体_GB2312");
    }

    #[test]
    fn vector_outline_document_triggers_warning() {
        let mut content = String::new();
        for i in 0..80 {
            let x = 72 + (i % 20) * 18;
            let y = 700 - (i / 20) * 20;
            content.push_str(&format!(
                "{x} {y} m {} {} {} {} {} {} c h f\n",
                x + 2,
                y + 5,
                x + 6,
                y + 5,
                x + 8,
                y
            ));
        }
        let pdf = build_minimal_pdf(
            &content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Times-Roman >>",
        );
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        assert_eq!(layout.diagnostics.content_kind, ContentKind::VectorOutlines);
        assert!(layout.diagnostics.curved_paths >= 80);
        assert!(layout.diagnostics.warning.is_some());
    }

    #[test]
    fn page_plain_text_extracts_paragraphs_tables_and_handles_oob() {
        let layout = DocumentLayout {
            margins: PageMargins {
                top_pt: 72.0,
                bottom_pt: 72.0,
                left_pt: 72.0,
                right_pt: 72.0,
            },
            has_page_numbers: false,
            footer: FooterConfig::default(),
            body_font_name: "SimSun".to_string(),
            body_font_size_pt: 12.0,
            char_scale_pct: 100,
            diagnostics: LayoutDiagnostics::default(),
            pages: vec![PageLayout {
                page_number: 1,
                width_pt: 595.0,
                height_pt: 842.0,
                elements: vec![
                    PageElement::Paragraph(ParagraphBlock {
                        runs: vec![TextRun {
                            text: "  标题一\t副标题  ".to_string(),
                            font_name: "SimHei".to_string(),
                            font_size_pt: 16.0,
                            color_rgb: [0, 0, 0],
                            bold: true,
                        }],
                        align: TextAlign::Center,
                        left_indent_pt: 0.0,
                        hanging_indent_pt: 0.0,
                        first_line_indent_chars: 0,
                        heading_level: Some(1),
                        space_before_pt: 0.0,
                        line_spacing_pt: 20.0,
                        has_right_tab: false,
                        right_tab_pos_pt: 0.0,
                    }),
                    PageElement::Table(TableBlock {
                        col_widths_pt: vec![100.0, 100.0],
                        rows: vec![TableRow {
                            cells: vec![
                                TableCell {
                                    paragraphs: vec![ParagraphBlock {
                                        runs: vec![TextRun {
                                            text: "项目".to_string(),
                                            font_name: "SimSun".to_string(),
                                            font_size_pt: 12.0,
                                            color_rgb: [0, 0, 0],
                                            bold: false,
                                        }],
                                        align: TextAlign::Left,
                                        left_indent_pt: 0.0,
                                        hanging_indent_pt: 0.0,
                                        first_line_indent_chars: 0,
                                        heading_level: None,
                                        space_before_pt: 0.0,
                                        line_spacing_pt: 14.0,
                                        has_right_tab: false,
                                        right_tab_pos_pt: 0.0,
                                    }],
                                    col_span: 1,
                                    row_span: 1,
                                    v_merge_restart: false,
                                    v_merge_continue: false,
                                    top_border_pt: 0.5,
                                    bottom_border_pt: 0.5,
                                    left_border_pt: 0.5,
                                    right_border_pt: 0.5,
                                },
                                TableCell {
                                    paragraphs: vec![ParagraphBlock {
                                        runs: vec![TextRun {
                                            text: "数值".to_string(),
                                            font_name: "SimSun".to_string(),
                                            font_size_pt: 12.0,
                                            color_rgb: [0, 0, 0],
                                            bold: false,
                                        }],
                                        align: TextAlign::Left,
                                        left_indent_pt: 0.0,
                                        hanging_indent_pt: 0.0,
                                        first_line_indent_chars: 0,
                                        heading_level: None,
                                        space_before_pt: 0.0,
                                        line_spacing_pt: 14.0,
                                        has_right_tab: false,
                                        right_tab_pos_pt: 0.0,
                                    }],
                                    col_span: 1,
                                    row_span: 1,
                                    v_merge_restart: false,
                                    v_merge_continue: false,
                                    top_border_pt: 0.5,
                                    bottom_border_pt: 0.5,
                                    left_border_pt: 0.5,
                                    right_border_pt: 0.5,
                                },
                            ],
                            height_pt: 20.0,
                        }],
                        space_before_pt: 8.0,
                    }),
                ],
                floating_seals: Vec::new(),
                footer_text: None,
                explicit_break_after: false,
            }],
        };

        assert_eq!(layout.page_plain_text(0), "标题一    副标题\n项目\t数值");
        assert_eq!(layout.page_plain_text(1), "");
    }

    #[test]
    fn extract_page_plain_text_preserves_page_boundary() {
        let p1 = b"BT /F1 12 Tf 90 100 Td (First page line) Tj ET";
        let p2 = b"BT /F1 12 Tf 90 740 Td (Second page line) Tj ET";
        let pdf = format!(
            "%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >> endobj\n\
5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n\
6 0 obj << /Length {} >> stream\n{}\nendstream endobj\n\
7 0 obj << /Length {} >> stream\n{}\nendstream endobj\n\
%%EOF\n",
            p1.len(),
            std::str::from_utf8(p1).unwrap(),
            p2.len(),
            std::str::from_utf8(p2).unwrap(),
        );
        let t0 = extract_page_plain_text(pdf.as_bytes(), 0).unwrap();
        let t1 = extract_page_plain_text(pdf.as_bytes(), 1).unwrap();
        assert!(t0.contains("First page line"), "page 0 was: {t0:?}");
        assert!(!t0.contains("Second page line"), "page 0 stole page 1: {t0:?}");
        assert!(t1.contains("Second page line"), "page 1 lost its line: {t1:?}");
    }
}
