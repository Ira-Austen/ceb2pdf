use super::stream::estimate_em_width;
use super::table::cluster_coords;
use super::{
    FooterConfig, FooterHit, FooterMode, HorizontalRuleBlock, ImageBlock, PageElement, PageLayout,
    PageMargins, ParagraphBlock, PositionedElement, RawImagePlacement, RawLine, RawRule, RawSpan,
    RuledBoxBlock, TextAlign, TextRun,
};

pub(super) fn analyze_footer_config(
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

pub(super) fn split_page_number_pattern(sample: &str) -> (String, String) {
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

pub(super) fn cluster_spans_into_lines(mut spans: Vec<RawSpan>) -> Vec<RawLine> {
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

            if let Some(last) = runs.last_mut()
                && last.font_name == sp.font_name
                && (last.font_size_pt - sp.font_size_pt).abs() < 0.6
                && last.color_rgb == sp.color_rgb
                && last.bold == sp.bold
            {
                last.text.push_str(&text);
                continue;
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

/// Pure XY-Cut vertical gutter detector for general multi-column reading order.
/// Returns ordered regions `(spans, region_left, region_right)`.
pub(super) fn split_columns_xy_cut(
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
        if let Some(last) = merged.last_mut()
            && l <= last.1
        {
            last.1 = last.1.max(r);
            continue;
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
        if g_w >= 10.0
            && g_mid >= page_w * 0.28
            && g_mid <= page_w * 0.72
            && best_gutter.is_none_or(|b| g_w > (b.1 - b.0))
        {
            best_gutter = Some((g_left, g_right));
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
    let left_rows = cluster_coords(left_ys, 4.0);
    let right_rows = cluster_coords(right_ys, 4.0);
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
pub(super) fn reconstruct_page_elements(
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

    // If multi-column, keep reading order across columns while interleaving non-text
    // elements (images/tables/rules) above/below the column band by vertical position.
    let mut non_text: Vec<PositionedElement> = Vec::new();
    for img in images {
        let center_x = img.x + img.width_pt * 0.5;
        let align = if (center_x - page_w * 0.5).abs() < 36.0 {
            TextAlign::Center
        } else {
            TextAlign::Left
        };
        non_text.push(PositionedElement {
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

    non_text.extend(table_elements);

    for r in dedup_rules {
        non_text.push(PositionedElement {
            y_top: r.y + r.thickness * 0.5,
            y_bottom: r.y - r.thickness * 0.5,
            elem: PageElement::HorizontalRule(HorizontalRuleBlock {
                space_before_pt: 0.0,
                thickness_pt: r.thickness,
            }),
        });
    }

    if !is_multi_column {
        positioned.extend(non_text);
        positioned.sort_by(|a, b| b.y_top.total_cmp(&a.y_top));
    } else {
        let col_top = positioned
            .iter()
            .map(|p| p.y_top)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut above = Vec::new();
        let mut below = Vec::new();
        for nt in non_text {
            if nt.y_bottom >= col_top - 4.0 {
                above.push(nt);
            } else {
                below.push(nt);
            }
        }
        above.sort_by(|a, b| b.y_top.total_cmp(&a.y_top));
        below.sort_by(|a, b| b.y_top.total_cmp(&a.y_top));
        above.append(&mut positioned);
        above.append(&mut below);
        positioned = above;
    }

    let lowest_y_bottom = positioned.iter().map(|p| p.y_bottom).fold(page_h, f64::min);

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
pub(super) fn assemble_region_paragraphs(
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
                ap.block.line_spacing_pt =
                    (ap.line_dy_sum / ap.line_dy_cnt as f64).clamp(12.0, 44.0);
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
                (
                    (line.x_min - region_left).clamp(0.0, line.max_font_size * 2.2),
                    0,
                )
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
pub(super) fn collapse_trailing_ruled_box(
    page: &mut PageLayout,
    margins: PageMargins,
    lowest_y_bottom: f64,
) {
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

    page.elements
        .push(PageElement::BottomRuledBox(RuledBoxBlock {
            top_rule_pt,
            middle_rule_pt,
            bottom_rule_pt,
            rows,
        }));
}

pub(super) fn append_runs(dst: &mut Vec<TextRun>, src: Vec<TextRun>) {
    for run in src {
        if let Some(last) = dst.last_mut()
            && last.font_name == run.font_name
            && (last.font_size_pt - run.font_size_pt).abs() < 0.6
            && last.color_rgb == run.color_rgb
            && last.bold == run.bold
        {
            last.text.push_str(&run.text);
            continue;
        }
        dst.push(run);
    }
}

pub(super) fn ends_with_terminal_punct(trimmed: &str) -> bool {
    trimmed
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '。' | '！' | '？' | '；' | '.' | '!' | '?'))
}

/// Detect universal page numbers in top/bottom margin strips (e.g. `— 1 —`, `- 2 -`, `Page 3`, `1/10`).
pub(super) fn is_page_number_line(trimmed: &str, y: f64, page_h: f64) -> bool {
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
    let stripped = s.trim_matches(|c| matches!(c, '—' | '-' | '–' | '|' | '[' | ']' | '(' | ')'));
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
pub(super) fn detect_heading_level(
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
