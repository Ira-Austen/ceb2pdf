mod cmap;
mod columns;
mod page_text;
mod resources;
mod stream;
mod table;
mod text_decode;

use cmap::ToUnicodeMap;

pub use page_text::{PdfPageTextIndex, extract_page_plain_text};

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;

use crate::pdf::{parse_decrypted_pdf_objects, resolve_page_media_box};
use crate::stamp::SealStamp;

use columns::{
    analyze_footer_config, append_runs, cluster_spans_into_lines, collapse_trailing_ruled_box,
    ends_with_terminal_punct, is_page_number_line, reconstruct_page_elements,
};
use resources::{collect_page_content_streams, parse_page_resources};
use stream::interpret_content_stream;
use table::extract_grid_tables;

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

#[derive(Debug, Clone)]
pub(super) struct FooterHit {
    pub(super) page_number: usize,
    pub(super) page_w: f64,
    pub(super) text: String,
    pub(super) x_min: f64,
    pub(super) x_max: f64,
    pub(super) y: f64,
    pub(super) font_name: String,
    pub(super) font_size_pt: f64,
}

#[derive(Debug, Clone)]
pub(super) struct PdfFontInfo {
    pub(super) display_name: Arc<str>,
    pub(super) is_identity: bool,
    pub(super) is_utf16be: bool,
    pub(super) is_explicit_bold: bool,
    pub(super) is_founder_eu: bool,
    to_unicode: ToUnicodeMap,
}

#[derive(Debug, Clone)]
pub(super) struct PdfImageAsset {
    pub(super) format: ImageFormat,
    pub(super) bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(super) struct RawSpan {
    pub(super) x: f64,
    pub(super) y: f64, // baseline in bottom-up PDF points
    pub(super) end_x: f64,
    pub(super) text: String,
    pub(super) font_name: String,
    pub(super) font_size_pt: f64,
    pub(super) color_rgb: [u8; 3],
    pub(super) bold: bool,
    pub(super) contains_tab: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RawImagePlacement {
    pub(super) y_top: f64,    // bottom-up PDF Y of top edge
    pub(super) y_bottom: f64, // bottom-up PDF Y of bottom edge
    pub(super) x: f64,
    pub(super) width_pt: f64,
    pub(super) height_pt: f64,
    pub(super) format: ImageFormat,
    pub(super) bytes: Vec<u8>,
    pub(super) alt_text: String,
}

/// Axis-aligned horizontal or vertical vector line segment extracted from PDF content streams.
#[derive(Debug, Clone, Copy)]
pub(super) struct RawSegment {
    pub(super) x0: f64,
    pub(super) y0: f64,
    pub(super) x1: f64,
    pub(super) y1: f64,
    pub(super) thickness: f64,
}

impl RawSegment {
    pub(super) fn is_horizontal(&self) -> bool {
        (self.y1 - self.y0).abs() < 2.5
    }

    pub(super) fn is_vertical(&self) -> bool {
        (self.x1 - self.x0).abs() < 2.5
    }

    pub(super) fn min_x(&self) -> f64 {
        self.x0.min(self.x1)
    }

    pub(super) fn max_x(&self) -> f64 {
        self.x0.max(self.x1)
    }

    pub(super) fn min_y(&self) -> f64 {
        self.y0.min(self.y1)
    }

    pub(super) fn max_y(&self) -> f64 {
        self.y0.max(self.y1)
    }

    pub(super) fn mid_x(&self) -> f64 {
        (self.x0 + self.x1) * 0.5
    }

    pub(super) fn mid_y(&self) -> f64 {
        (self.y0 + self.y1) * 0.5
    }
}

#[derive(Debug, Clone)]
pub(super) struct RawRule {
    pub(super) y: f64,
    pub(super) width: f64,
    pub(super) thickness: f64,
}

#[derive(Debug, Clone)]
pub(super) struct RawLine {
    pub(super) y: f64,
    pub(super) x_min: f64,
    pub(super) x_max: f64,
    pub(super) max_font_size: f64,
    pub(super) has_tab: bool,
    pub(super) runs: Vec<TextRun>,
}

impl RawLine {
    pub(super) fn plain_text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

#[derive(Debug)]
pub(super) struct PositionedElement {
    pub(super) y_top: f64,
    pub(super) y_bottom: f64,
    pub(super) elem: PageElement,
}

pub(super) struct RawPageData {
    pub(super) page_number: usize,
    pub(super) page_w: f64,
    pub(super) page_h: f64,
    pub(super) spans: Vec<RawSpan>,
    pub(super) images: Vec<RawImagePlacement>,
    pub(super) table_elements: Vec<PositionedElement>,
    pub(super) raw_rules: Vec<RawRule>,
    pub(super) floating_seals: Vec<FloatingSeal>,
}

/// Extract general, geometry-driven editable layout from a decrypted PDF plus optional CEB seals.
pub fn extract_document_layout(
    decrypted_pdf: &[u8],
    stamps: &[SealStamp],
    include_stamps: bool,
) -> Result<DocumentLayout> {
    extract_document_layout_impl(decrypted_pdf, stamps, include_stamps, LayoutScope::Document)
}

#[derive(Clone, Copy)]
pub(super) enum LayoutScope {
    Document,
    PageText(usize),
}

pub(super) fn extract_document_layout_impl(
    decrypted_pdf: &[u8],
    stamps: &[SealStamp],
    include_stamps: bool,
    scope: LayoutScope,
) -> Result<DocumentLayout> {
    let (objects, all_pages) = parse_decrypted_pdf_objects(decrypted_pdf)?;
    let mut font_cache: HashMap<u32, Rc<PdfFontInfo>> = HashMap::new();
    let mut image_cache: HashMap<u32, Rc<PdfImageAsset>> = HashMap::new();
    extract_document_layout_from_objects(
        &objects,
        &all_pages,
        stamps,
        include_stamps,
        scope,
        &mut font_cache,
        &mut image_cache,
    )
}

pub(super) fn extract_document_layout_from_objects(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    all_pages: &[u32],
    stamps: &[SealStamp],
    include_stamps: bool,
    scope: LayoutScope,
    font_cache: &mut HashMap<u32, Rc<PdfFontInfo>>,
    image_cache: &mut HashMap<u32, Rc<PdfImageAsset>>,
) -> Result<DocumentLayout> {
    // Select before reading fonts, decompressing content or building any page layouts.
    let (first_index, page_ids) = match scope {
        LayoutScope::Document => (0, all_pages),
        LayoutScope::PageText(i) => (i, all_pages.get(i..=i).unwrap_or_default()),
    };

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
        let mb = resolve_page_media_box(objects, page_id);
        let page_w = (mb[2] - mb[0]).abs().max(100.0);
        let page_h = (mb[3] - mb[1]).abs().max(100.0);
        if idx == 0 {
            first_page_w = page_w;
            first_page_h = page_h;
        }

        let (fonts, xobjects) =
            parse_page_resources(page_id, objects, scope, font_cache, image_cache);
        let content_streams = collect_page_content_streams(page_bytes, objects);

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
            let page_no = (first_index + idx + 1) as u32;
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
        let (table_elements, raw_rules) = extract_grid_tables(&segments, &mut spans, 16.0, 12.0);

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
            page_number: first_index + idx + 1,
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
        // Check finiteness before clamping so empty/scanned docs default to 72 pt, not 120 pt.
        let min_x = raw_pages
            .iter()
            .flat_map(|p| p.spans.iter())
            .map(|s| s.x)
            .fold(f64::INFINITY, f64::min);
        if min_x.is_finite() {
            min_x.clamp(24.0, 120.0)
        } else {
            72.0
        }
    };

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
                let style_matches =
                    prev_p
                        .runs
                        .last()
                        .zip(next_p.runs.first())
                        .is_some_and(|(pr, nr)| {
                            pr.font_name == nr.font_name
                                && (pr.font_size_pt - nr.font_size_pt).abs() < 0.8
                                && pr.bold == nr.bold
                        });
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
        if can_merge
            && let PageElement::Paragraph(next_p) = pages[i + 1].elements.remove(0)
            && let Some(PageElement::Paragraph(prev_p)) = pages[i].elements.last_mut()
        {
            append_runs(&mut prev_p.runs, next_p.runs);
        }
    }

    // Purely geometric detection of a trailing rule-bounded block flush to the bottom page margin.
    if let Some(last_page) = pages.last_mut().filter(|page| {
        matches!(scope, LayoutScope::Document) || page.page_number == all_pages.len()
    }) {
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

    let diagnostics = compute_layout_diagnostics(&pages, total_curved_paths);

    Ok(DocumentLayout {
        margins,
        footer,
        body_font_name,
        body_font_size_pt,
        char_scale_pct,
        diagnostics,
        pages,
    })
}

pub(super) fn compute_layout_diagnostics(
    pages: &[PageLayout],
    total_curved_paths: usize,
) -> LayoutDiagnostics {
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

    let (content_kind, warning) = if total_pages > 0
        && image_pages * 2 >= total_pages
        && avg_chars < 80.0
    {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid uncompressed single-page PDF with given content stream and fonts.
    pub(super) fn build_minimal_pdf(content: &str, fonts_dict: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = [0usize; 5];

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
            format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );
        out
    }

    #[test]
    pub(super) fn general_grid_table_with_merged_cells() {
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
        let pdf = build_minimal_pdf(
            content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        );
        let layout = extract_document_layout(&pdf, &[], false).unwrap();
        assert_eq!(layout.pages.len(), 1);
        let tbl = layout.pages[0]
            .elements
            .iter()
            .find_map(|e| match e {
                PageElement::Table(t) => Some(t),
                _ => None,
            })
            .expect("expected Table element");
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0].cells.len(), 1);
        assert_eq!(tbl.rows[0].cells[0].col_span, 2);
        assert_eq!(tbl.rows[1].cells.len(), 2);

        let docx = crate::docx::build_docx(&layout, &crate::docx::DocxOptions::default()).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(docx)).unwrap();
        let mut doc_xml = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/document.xml").unwrap(),
            &mut doc_xml,
        )
        .unwrap();
        assert!(doc_xml.contains("<w:gridSpan w:val=\"2\"/>"));
        assert!(doc_xml.contains("Merged Header"));

        let md = crate::docx::export_markdown(&layout);
        assert!(md.contains("| Merged Header |"));
        assert!(md.contains("| Cell A | Cell B |"));
    }

    #[test]
    pub(super) fn general_two_column_xy_cut_reading_order() {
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
        let pdf = build_minimal_pdf(
            content,
            "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        );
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
    pub(super) fn general_english_hanging_indent_and_headings() {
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
        std::io::Read::read_to_string(
            &mut archive.by_name("word/styles.xml").unwrap(),
            &mut styles_xml,
        )
        .unwrap();
        assert!(styles_xml.contains("Times New Roman"));
        assert!(!styles_xml.contains("仿宋_GB2312"));
    }

    #[test]
    pub(super) fn tounicode_cmap_decoding() {
        let cmap = b"\
1 beginbfchar
<21> <3014>
endbfchar
2 beginbfrange
<22> <23> <3015>
<24> <25> [<300a> <300b>]
endbfrange";
        let map = cmap::parse_tounicode_cmap(cmap);
        assert_eq!(map.get_one(0x21), Some("〔"));
        assert_eq!(map.get_one(0x22), Some("〕"));
        assert_eq!(map.get_one(0x24), Some("《"));
        assert_eq!(map.get_one(0x25), Some("》"));
    }

    #[test]
    pub(super) fn founder_eu_decoding() {
        let raw = [
            0xD4, 0xB2, 0xD4, 0xB0, 0xD4, 0xB1, 0xD4, 0xB5, 0xD2, 0xA1, 0xDB, 0xB1,
        ];
        assert_eq!(crate::pdf::decode_founder_eu_bytes(&raw), b"2015 .");
    }

    #[test]
    pub(super) fn flate_1bpp_monochrome_scan_to_png() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        // 8x2 monochrome bitmap: row 0 = 0xAA, row 1 = 0x55
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[0xAA, 0x55]).unwrap();
        let z = enc.finish().unwrap();
        let dict = b"<< /Type /XObject /Subtype /Image /Width 8 /Height 2 /BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /FlateDecode >>";
        let png =
            resources::decode_flate_image_to_png(dict, &z).expect("1-bpp scan PNG should decode");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    pub(super) fn mixed_portrait_landscape_docx_sections() {
        let layout = DocumentLayout {
            margins: PageMargins {
                top_pt: 72.0,
                bottom_pt: 72.0,
                left_pt: 72.0,
                right_pt: 72.0,
            },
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
        std::io::Read::read_to_string(
            &mut archive.by_name("word/document.xml").unwrap(),
            &mut doc_xml,
        )
        .unwrap();
        assert_eq!(doc_xml.matches("<w:sectPr>").count(), 2);
        assert!(doc_xml.contains("w:orient=\"landscape\""));
    }

    #[test]
    pub(super) fn glyph_curves_do_not_pollute_grid_table() {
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
        assert_eq!(
            tbl.col_widths_pt.len(),
            2,
            "expected strictly 2 columns with no glyph noise"
        );
        assert_eq!(tbl.rows[0].cells.len(), 2);
        assert_eq!(tbl.rows[1].cells.len(), 2);
    }

    #[test]
    pub(super) fn tj_large_kern_splits_table_columns() {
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
    pub(super) fn subset_and_gdi_font_names_sanitized() {
        assert_eq!(
            resources::map_to_word_font_name("TT3F6o00+ZBSAjh-12"),
            "Times New Roman"
        );
        assert_eq!(
            resources::map_to_word_font_name("仿宋_GB2312+ZBQDNp-1"),
            "仿宋_GB2312"
        );
        assert_eq!(
            resources::map_to_word_font_name("TimesNewRoman,Bold"),
            "Times New Roman"
        );
        assert_eq!(
            resources::map_to_word_font_name("FzBookMaker0DlFont00+ZGVBFA-1"),
            "宋体"
        );
        assert_eq!(resources::map_to_word_font_name("ABCDEF+SimSun"), "宋体");
        assert_eq!(
            resources::map_to_word_font_name("KTJ+ZIFD5W-1"),
            "楷体_GB2312"
        );
    }

    #[test]
    pub(super) fn vector_outline_document_triggers_warning() {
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
    pub(super) fn page_plain_text_extracts_paragraphs_tables_and_handles_oob() {
        let layout = DocumentLayout {
            margins: PageMargins {
                top_pt: 72.0,
                bottom_pt: 72.0,
                left_pt: 72.0,
                right_pt: 72.0,
            },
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
    pub(super) fn extract_page_plain_text_preserves_page_boundary() {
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
        assert!(
            !t0.contains("Second page line"),
            "page 0 stole page 1: {t0:?}"
        );
        assert!(
            t1.contains("Second page line"),
            "page 1 lost its line: {t1:?}"
        );
    }
}
