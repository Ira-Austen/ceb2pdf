use std::collections::{HashMap, VecDeque};

use super::columns::cluster_spans_into_lines;
use super::{
    PageElement, ParagraphBlock, PositionedElement, RawRule, RawSegment, RawSpan, TableBlock,
    TableCell, TableRow, TextAlign,
};

pub(super) fn cluster_coords(mut vals: Vec<f64>, tol: f64) -> Vec<f64> {
    if vals.is_empty() {
        return Vec::new();
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mut clusters: Vec<(f64, usize)> = Vec::new();
    for v in vals {
        if let Some((sum, cnt)) = clusters.last_mut()
            && (v - *sum / (*cnt as f64)).abs() <= tol
        {
            *sum += v;
            *cnt += 1;
            continue;
        }
        clusters.push((v, 1));
    }
    clusters.into_iter().map(|(s, c)| s / (c as f64)).collect()
}

pub(super) fn segs_connect(a: &RawSegment, b: &RawSegment, tol: f64) -> bool {
    a.max_x() + tol >= b.min_x()
        && b.max_x() + tol >= a.min_x()
        && a.max_y() + tol >= b.min_y()
        && b.max_y() + tol >= a.min_y()
}

pub(super) fn merged_overlap_coverage(intervals: &mut [(f64, f64)], lo: f64, hi: f64) -> f64 {
    if intervals.is_empty() || hi <= lo {
        return 0.0;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut covered = 0.0f64;
    let mut cur_s = lo;
    let mut cur_e = lo;
    let mut started = false;
    for &(s, e) in intervals.iter() {
        let cs = s.max(lo);
        let ce = e.min(hi);
        if ce <= cs {
            continue;
        }
        if !started {
            cur_s = cs;
            cur_e = ce;
            started = true;
        } else if cs <= cur_e {
            cur_e = cur_e.max(ce);
        } else {
            covered += cur_e - cur_s;
            cur_s = cs;
            cur_e = ce;
        }
    }
    if started {
        covered += cur_e - cur_s;
    }
    covered
}

/// Reconstruct general 2D bordered grid tables (including merged col/row spans) purely from
/// connected components of horizontal & vertical PDF line segments.
pub(super) fn extract_grid_tables(
    segments: &[RawSegment],
    spans: &mut Vec<RawSpan>,
    default_line_spacing: f64,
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
            let mut ivs: Vec<(f64, f64)> = Vec::new();
            let mut thick = 0.0f64;
            for s in &h_segs {
                if (s.mid_y() - y).abs() <= tol {
                    let cs = s.min_x().max(x0);
                    let ce = s.max_x().min(x1);
                    if ce > cs {
                        ivs.push((cs, ce));
                        thick = thick.max(s.thickness);
                    }
                }
            }
            if merged_overlap_coverage(&mut ivs, x0, x1) >= need {
                thick.max(0.5)
            } else {
                0.0
            }
        };

        let v_border = |x: f64, yb: f64, yt: f64| -> f64 {
            let need = (yt - yb).max(1.0) * 0.6;
            let mut ivs: Vec<(f64, f64)> = Vec::new();
            let mut thick = 0.0f64;
            for s in &v_segs {
                if (s.mid_x() - x).abs() <= tol {
                    let cs = s.min_y().max(yb);
                    let ce = s.max_y().min(yt);
                    if ce > cs {
                        ivs.push((cs, ce));
                        thick = thick.max(s.thickness);
                    }
                }
            }
            if merged_overlap_coverage(&mut ivs, yb, yt) >= need {
                thick.max(0.5)
            } else {
                0.0
            }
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

                cells.push(TableCell {
                    paragraphs,
                    col_span: span,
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
