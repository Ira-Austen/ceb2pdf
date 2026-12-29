use std::collections::HashMap;
use std::rc::Rc;

use super::text_decode::decode_pdf_text_bytes;
use super::{PdfFontInfo, PdfImageAsset, RawImagePlacement, RawSegment, RawSpan};
use crate::fonts::{is_pdf_delimiter, is_pdf_whitespace};

pub(super) enum Token {
    Number(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<Token>),
    Op(String),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Matrix([f64; 6]);

impl Matrix {
    pub(super) fn identity() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }

    pub(super) fn mul(&self, other: &Self) -> Self {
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

    pub(super) fn transform_point(&self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct GraphicsState<'a> {
    ctm: Matrix,
    fill_rgb: [u8; 3],
    stroke_rgb: [u8; 3],
    text_render_mode: i32,
    line_width: f64,
    leading: f64,
    cur_font: Option<&'a PdfFontInfo>,
    cur_font_size: f64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingRect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

pub(super) fn interpret_content_stream(
    stream: &[u8],
    fonts: &HashMap<String, Rc<PdfFontInfo>>,
    xobjects: &HashMap<String, Rc<PdfImageAsset>>,
    spans: &mut Vec<RawSpan>,
    images: &mut Vec<RawImagePlacement>,
    segments: &mut Vec<RawSegment>,
    curved_paths: &mut usize,
) {
    let tokens = tokenize_content_stream(stream);
    let mut operands: Vec<Token> = Vec::new();
    let mut stack: Vec<GraphicsState<'_>> = Vec::new();
    let mut gs = GraphicsState {
        ctm: Matrix::identity(),
        fill_rgb: [0, 0, 0],
        stroke_rgb: [0, 0, 0],
        text_render_mode: 0,
        line_width: 1.0,
        leading: 0.0,
        cur_font: None,
        cur_font_size: 12.0,
    };

    let mut tm = Matrix::identity();
    let mut tlm = Matrix::identity();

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

    let push_closing_seg = |curr: Option<(f64, f64)>,
                            start: Option<(f64, f64)>,
                            lw: f64,
                            lines: &mut Vec<RawSegment>,
                            has_diag: &mut bool| {
        if let (Some((sx, sy)), Some((px, py))) = (curr, start) {
            let dx = (px - sx).abs();
            let dy = (py - sy).abs();
            if dx >= 2.5 && dy >= 2.5 {
                *has_diag = true;
            } else if dy < 2.5 && dx >= 12.0 {
                let y = (sy + py) * 0.5;
                lines.push(RawSegment {
                    x0: sx.min(px),
                    y0: y,
                    x1: sx.max(px),
                    y1: y,
                    thickness: lw,
                });
            } else if dx < 2.5 && dy >= 10.0 {
                let x = (sx + px) * 0.5;
                lines.push(RawSegment {
                    x0: x,
                    y0: sy.min(py),
                    x1: x,
                    y1: sy.max(py),
                    thickness: lw,
                });
            }
        }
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
                        gs.leading = -ty;
                        let tr = Matrix([1.0, 0.0, 0.0, 1.0, tx, ty]);
                        tlm = tr.mul(&tlm);
                        tm = tlm;
                    }
                    "T*" => {
                        let tr = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading]);
                        tlm = tr.mul(&tlm);
                        tm = tlm;
                    }
                    "TL" if !operands.is_empty() => {
                        if let Some(Token::Number(v)) = operands.last() {
                            gs.leading = *v;
                        }
                    }
                    "Tf" if operands.len() >= 2 => {
                        if let (Token::Name(fname), Token::Number(fsize)) =
                            (&operands[operands.len() - 2], &operands[operands.len() - 1])
                        {
                            gs.cur_font = fonts.get(fname).map(Rc::as_ref);
                            gs.cur_font_size = fsize.abs();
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
                            let tr = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading]);
                            tlm = tr.mul(&tlm);
                            tm = tlm;
                        }
                        if let Some(Token::Str(bytes)) = operands.last() {
                            let adv = emit_text_span(
                                bytes,
                                &tm,
                                &gs,
                                gs.cur_font,
                                gs.cur_font_size,
                                spans,
                            );
                            tm = Matrix([1.0, 0.0, 0.0, 1.0, adv, 0.0]).mul(&tm);
                        }
                    }
                    "TJ" => {
                        if let Some(Token::Array(arr)) = operands.last() {
                            let adv =
                                emit_tj_array(arr, &tm, &gs, gs.cur_font, gs.cur_font_size, spans);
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
                        push_closing_seg(
                            path_curr,
                            subpath_start,
                            gs.line_width,
                            &mut pending_lines,
                            &mut path_has_diagonal,
                        );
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
                            && let Some((min_x, min_y, max_x, max_y)) = path_bbox
                        {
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
                        pending_lines.clear();
                        path_curr = None;
                        subpath_start = None;
                        path_has_curve = false;
                        path_has_diagonal = false;
                        path_subpaths = 0;
                        path_vertices = 0;
                        path_bbox = None;
                    }
                    "S" | "s" | "B" | "B*" | "b" | "b*" => {
                        if matches!(op.as_str(), "s" | "b" | "b*") {
                            push_closing_seg(
                                path_curr,
                                subpath_start,
                                gs.line_width,
                                &mut pending_lines,
                                &mut path_has_diagonal,
                            );
                        }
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
                        if let Some(Token::Name(xname)) = operands.last()
                            && let Some(asset) = xobjects.get(xname)
                        {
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
                    _ => {}
                }
                operands.clear();
            }
            other => operands.push(other),
        }
    }
}

/// Emit a `Tj` text span and return horizontal advance in text-space units.
pub(super) fn emit_text_span(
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
        push_span(
            SpanRun {
                text,
                contains_tab: false,
                adv_em,
            },
            tm,
            gs,
            font,
            font_size,
            spans,
        );
    }
    adv_em * font_size
}

/// Emit a `TJ` array and return horizontal advance in text-space units.
/// Large negative kerns (`<= -2000`, >= 2 em) split into distinct positioned `RawSpan`s
/// so multi-column table numbers land in their own cells instead of merging with tabs.
pub(super) fn emit_tj_array(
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
                            SpanRun {
                                text: std::mem::take(&mut chunk_text),
                                contains_tab: false,
                                adv_em: chunk_em,
                            },
                            &chunk_tm,
                            gs,
                            font,
                            font_size,
                            spans,
                        );
                    } else {
                        chunk_text.clear();
                    }
                    chunk_tm = Matrix([1.0, 0.0, 0.0, 1.0, (chunk_em + shift_em) * font_size, 0.0])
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
            SpanRun {
                text: chunk_text,
                contains_tab: false,
                adv_em: chunk_em,
            },
            &chunk_tm,
            gs,
            font,
            font_size,
            spans,
        );
    }
    total_em * font_size
}

pub(super) fn estimate_em_width(text: &str) -> f64 {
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

pub(super) struct SpanRun {
    text: String,
    contains_tab: bool,
    adv_em: f64,
}

pub(super) fn push_span(
    run: SpanRun,
    tm: &Matrix,
    gs: &GraphicsState,
    font: Option<&PdfFontInfo>,
    font_size: f64,
    spans: &mut Vec<RawSpan>,
) {
    let combined = tm.mul(&gs.ctm);
    let x = combined.0[4];
    let y = combined.0[5];
    let scale = (combined.0[0].hypot(combined.0[1])).max(combined.0[2].hypot(combined.0[3]));
    let eff_size = (font_size * scale).clamp(4.0, 96.0);
    let est_width = run.adv_em * eff_size;

    let (font_name, bold) = match font {
        Some(f) => (
            f.display_name.to_string(),
            f.is_explicit_bold || gs.text_render_mode == 2,
        ),
        None => ("Times New Roman".to_string(), gs.text_render_mode == 2),
    };

    spans.push(RawSpan {
        x,
        y,
        end_x: x + est_width,
        text: run.text,
        font_name,
        font_size_pt: eff_size,
        color_rgb: gs.fill_rgb,
        bold,
        contains_tab: run.contains_tab,
    });
}

pub(super) fn pop_matrix(operands: &[Token]) -> Option<Matrix> {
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

pub(super) fn last_two_nums(operands: &[Token]) -> (f64, f64) {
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

pub(super) fn last_rgb(operands: &[Token]) -> [u8; 3] {
    let n = operands.len();
    let mut rgb = [0u8; 3];
    for (i, ch) in rgb.iter_mut().enumerate() {
        if let Some(Token::Number(v)) = operands.get(n - 3 + i) {
            *ch = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    rgb
}

pub(super) fn tokenize_content_stream(src: &[u8]) -> Vec<Token> {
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
                while i < src.len() && depth > 0 {
                    if src[i] == b'(' {
                        let (_, next) = read_literal_string(src, i);
                        i = next;
                    } else if src[i] == b'%' {
                        while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                            i += 1;
                        }
                    } else if i + 1 < src.len() && src[i] == b'<' && src[i + 1] == b'<' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < src.len() && src[i] == b'>' && src[i + 1] == b'>' {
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

pub(super) fn read_literal_string(src: &[u8], start: usize) -> (Vec<u8>, usize) {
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

pub(super) fn read_hex_string(src: &[u8], start: usize) -> (Vec<u8>, usize) {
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
    let mut out = Vec::with_capacity(hex.len().div_ceil(2));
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

pub(super) fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

pub(super) fn read_array(src: &[u8], start: usize) -> (Vec<Token>, usize) {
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
            b'%' => {
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let (s, next) = read_literal_string(src, i);
                items.push(Token::Str(s));
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                let mut depth = 1usize;
                i += 2;
                while i < src.len() && depth > 0 {
                    if src[i] == b'(' {
                        let (_, next) = read_literal_string(src, i);
                        i = next;
                    } else if i + 1 < src.len() && src[i] == b'<' && src[i + 1] == b'<' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < src.len() && src[i] == b'>' && src[i + 1] == b'>' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'<' => {
                let (s, next) = read_hex_string(src, i);
                items.push(Token::Str(s));
                i = next;
            }
            b'[' => {
                let (nested, next) = read_array(src, i);
                items.push(Token::Array(nested));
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
