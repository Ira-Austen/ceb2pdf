use std::f64::consts::PI;
use std::fmt::Write as FmtWrite;

use super::super::xml::XmlNode;

#[derive(Debug, Clone, Copy)]
pub(super) struct Matrix {
    pub(super) a: f64,
    pub(super) b: f64,
    pub(super) c: f64,
    pub(super) d: f64,
    pub(super) e: f64,
    pub(super) f: f64,
}

impl Matrix {
    pub(super) fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    pub(super) fn parse(s: Option<&str>) -> Self {
        let Some(raw) = s else {
            return Self::identity();
        };
        let cleaned = raw.trim().trim_start_matches('[').trim_end_matches(']');
        let nums: Vec<f64> = cleaned
            .split_whitespace()
            .filter_map(|t| t.parse::<f64>().ok())
            .collect();
        if nums.len() >= 6 {
            Self {
                a: nums[0],
                b: nums[1],
                c: nums[2],
                d: nums[3],
                e: nums[4],
                f: nums[5],
            }
        } else {
            Self::identity()
        }
    }

    /// `self * parent` (apply `self` first, then `parent`).
    pub(super) fn then(&self, parent: &Matrix) -> Matrix {
        Matrix {
            a: self.a * parent.a + self.b * parent.c,
            b: self.a * parent.b + self.b * parent.d,
            c: self.c * parent.a + self.d * parent.c,
            d: self.c * parent.b + self.d * parent.d,
            e: self.e * parent.a + self.f * parent.c + parent.e,
            f: self.e * parent.b + self.f * parent.d + parent.f,
        }
    }

    pub(super) fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    pub(super) fn scale_approx(&self) -> f64 {
        let sx = (self.a * self.a + self.b * self.b).sqrt();
        let sy = (self.c * self.c + self.d * self.d).sqrt();
        0.5 * (sx + sy)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum PdfColor {
    Gray(f64),
    Rgb(f64, f64, f64),
    Cmyk(f64, f64, f64, f64),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ColorWithAlpha {
    pub(super) color: PdfColor,
    pub(super) alpha: f64,
}

pub(super) fn parse_color_component(tok: &str) -> Option<f64> {
    let t = tok.trim();
    if let Some(hex) = t.strip_prefix('#') {
        let v = u32::from_str_radix(hex, 16).ok()?;
        let denom = if hex.len() <= 2 { 255.0 } else { 65535.0 };
        Some((v as f64 / denom).clamp(0.0, 1.0))
    } else if t.contains('.') {
        t.parse::<f64>().ok().map(|v| {
            if v > 1.0 {
                (v / 255.0).clamp(0.0, 1.0)
            } else {
                v.clamp(0.0, 1.0)
            }
        })
    } else {
        t.parse::<f64>().ok().map(|v| (v / 255.0).clamp(0.0, 1.0))
    }
}

pub(super) fn parse_cebx_color(val: &str) -> Option<ColorWithAlpha> {
    let cleaned = val.trim().trim_start_matches('[').trim_end_matches(']');
    let toks: Vec<&str> = cleaned.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }
    let tag = toks[0].to_ascii_uppercase();
    let vals: Vec<f64> = toks[1..]
        .iter()
        .filter_map(|t| parse_color_component(t))
        .collect();
    match tag.as_str() {
        "R" | "RGB" if vals.len() >= 3 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[0], vals[1], vals[2]),
            alpha: 1.0,
        }),
        "AR" | "ARGB" if vals.len() >= 4 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[1], vals[2], vals[3]),
            alpha: vals[0],
        }),
        "G" | "GRAY" if !vals.is_empty() => Some(ColorWithAlpha {
            color: PdfColor::Gray(vals[0]),
            alpha: 1.0,
        }),
        "AG" | "AGRAY" if vals.len() >= 2 => Some(ColorWithAlpha {
            color: PdfColor::Gray(vals[1]),
            alpha: vals[0],
        }),
        "C" | "CMYK" if vals.len() >= 4 => Some(ColorWithAlpha {
            color: PdfColor::Cmyk(vals[0], vals[1], vals[2], vals[3]),
            alpha: 1.0,
        }),
        "AC" | "ACMYK" if vals.len() >= 5 => Some(ColorWithAlpha {
            color: PdfColor::Cmyk(vals[1], vals[2], vals[3], vals[4]),
            alpha: vals[0],
        }),
        _ if vals.len() == 3 => Some(ColorWithAlpha {
            color: PdfColor::Rgb(vals[0], vals[1], vals[2]),
            alpha: 1.0,
        }),
        _ => None,
    }
}

pub(super) fn is_true(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("true") | Some("1")
    )
}

pub(super) fn is_false_str(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0")
}

pub(super) fn emit_color_op(out: &mut String, color: PdfColor, stroke: bool) {
    match (color, stroke) {
        (PdfColor::Gray(g), false) => {
            let _ = writeln!(out, "{:.4} g", g);
        }
        (PdfColor::Gray(g), true) => {
            let _ = writeln!(out, "{:.4} G", g);
        }
        (PdfColor::Rgb(r, g, b), false) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} rg", r, g, b);
        }
        (PdfColor::Rgb(r, g, b), true) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} RG", r, g, b);
        }
        (PdfColor::Cmyk(c, m, y, k), false) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} {:.4} k", c, m, y, k);
        }
        (PdfColor::Cmyk(c, m, y, k), true) => {
            let _ = writeln!(out, "{:.4} {:.4} {:.4} {:.4} K", c, m, y, k);
        }
    }
}

pub(super) fn emit_path_geometry(
    path_node: &XmlNode,
    ctm: &Matrix,
    scale: f64,
    page_h_pt: f64,
) -> String {
    let mut out = String::new();
    let to_pdf = |x: f64, y: f64| -> (f64, f64) {
        let (gx, gy) = ctm.apply(x, y);
        (gx * scale, page_h_pt - gy * scale)
    };

    if let Some(abbr) = path_node.child("AbbreviatedData") {
        let toks: Vec<&str> = abbr.text.split_whitespace().collect();
        let mut i = 0usize;
        let mut cur_x = 0.0f64;
        let mut cur_y = 0.0f64;
        while i < toks.len() {
            let cmd = toks[i];
            i += 1;
            match cmd {
                "S" | "M" => {
                    if i + 2 <= toks.len() {
                        if let (Ok(x), Ok(y)) = (toks[i].parse::<f64>(), toks[i + 1].parse::<f64>())
                        {
                            let (px, py) = to_pdf(x, y);
                            let _ = writeln!(out, "{:.3} {:.3} m", px, py);
                            cur_x = x;
                            cur_y = y;
                        }
                        i += 2;
                    }
                }
                "L" => {
                    if i + 2 <= toks.len() {
                        if let (Ok(x), Ok(y)) = (toks[i].parse::<f64>(), toks[i + 1].parse::<f64>())
                        {
                            let (px, py) = to_pdf(x, y);
                            let _ = writeln!(out, "{:.3} {:.3} l", px, py);
                            cur_x = x;
                            cur_y = y;
                        }
                        i += 2;
                    }
                }
                "B" => {
                    if i + 6 <= toks.len() {
                        if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2), Ok(x3), Ok(y3)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<f64>(),
                            toks[i + 4].parse::<f64>(),
                            toks[i + 5].parse::<f64>(),
                        ) {
                            let (p1x, p1y) = to_pdf(x1, y1);
                            let (p2x, p2y) = to_pdf(x2, y2);
                            let (p3x, p3y) = to_pdf(x3, y3);
                            let _ = writeln!(
                                out,
                                "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                p1x, p1y, p2x, p2y, p3x, p3y
                            );
                            cur_x = x3;
                            cur_y = y3;
                        }
                        i += 6;
                    }
                }
                "Q" => {
                    if i + 4 <= toks.len() {
                        if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<f64>(),
                        ) {
                            // Elevate quadratic Bezier to cubic
                            let c1x = cur_x + (2.0 / 3.0) * (x1 - cur_x);
                            let c1y = cur_y + (2.0 / 3.0) * (y1 - cur_y);
                            let c2x = x2 + (2.0 / 3.0) * (x1 - x2);
                            let c2y = y2 + (2.0 / 3.0) * (y1 - y2);
                            let (p1x, p1y) = to_pdf(c1x, c1y);
                            let (p2x, p2y) = to_pdf(c2x, c2y);
                            let (p3x, p3y) = to_pdf(x2, y2);
                            let _ = writeln!(
                                out,
                                "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                p1x, p1y, p2x, p2y, p3x, p3y
                            );
                            cur_x = x2;
                            cur_y = y2;
                        }
                        i += 4;
                    }
                }
                "A" => {
                    // A rx ry rotation largeArc sweep x y
                    if i + 7 <= toks.len() {
                        if let (Ok(rx), Ok(ry), Ok(rot), Ok(large), Ok(sweep), Ok(ex), Ok(ey)) = (
                            toks[i].parse::<f64>(),
                            toks[i + 1].parse::<f64>(),
                            toks[i + 2].parse::<f64>(),
                            toks[i + 3].parse::<i32>(),
                            toks[i + 4].parse::<i32>(),
                            toks[i + 5].parse::<f64>(),
                            toks[i + 6].parse::<f64>(),
                        ) {
                            for seg in arc_to_cubics(
                                cur_x,
                                cur_y,
                                rx,
                                ry,
                                rot,
                                large != 0,
                                sweep != 0,
                                ex,
                                ey,
                            ) {
                                let (p1x, p1y) = to_pdf(seg[0], seg[1]);
                                let (p2x, p2y) = to_pdf(seg[2], seg[3]);
                                let (p3x, p3y) = to_pdf(seg[4], seg[5]);
                                let _ = writeln!(
                                    out,
                                    "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                                    p1x, p1y, p2x, p2y, p3x, p3y
                                );
                            }
                            cur_x = ex;
                            cur_y = ey;
                        }
                        i += 7;
                    }
                }
                "C" => {
                    out.push_str("h\n");
                }
                _ => {}
            }
        }
        return out;
    }

    // Structured XML path elements
    let mut cur_x = 0.0f64;
    let mut cur_y = 0.0f64;
    for ch in &path_node.children {
        match ch.name.as_str() {
            "Start" => {
                if let Some((x, y)) = parse_point(&ch.text) {
                    let (px, py) = to_pdf(x, y);
                    let _ = writeln!(out, "{:.3} {:.3} m", px, py);
                    cur_x = x;
                    cur_y = y;
                }
            }
            "Line" => {
                if let Some((x, y)) = parse_point(&ch.text) {
                    let (px, py) = to_pdf(x, y);
                    let _ = writeln!(out, "{:.3} {:.3} l", px, py);
                    cur_x = x;
                    cur_y = y;
                }
            }
            "QuadraticBezier" => {
                if let (Some((x1, y1)), Some((x2, y2))) = (
                    ch.attr("Point1").and_then(parse_point),
                    ch.attr("Point2").and_then(parse_point),
                ) {
                    let c1x = cur_x + (2.0 / 3.0) * (x1 - cur_x);
                    let c1y = cur_y + (2.0 / 3.0) * (y1 - cur_y);
                    let c2x = x2 + (2.0 / 3.0) * (x1 - x2);
                    let c2y = y2 + (2.0 / 3.0) * (y1 - y2);
                    let (p1x, p1y) = to_pdf(c1x, c1y);
                    let (p2x, p2y) = to_pdf(c2x, c2y);
                    let (p3x, p3y) = to_pdf(x2, y2);
                    let _ = writeln!(
                        out,
                        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                        p1x, p1y, p2x, p2y, p3x, p3y
                    );
                    cur_x = x2;
                    cur_y = y2;
                }
            }
            "CubicBezier" => {
                if let Some((x3, y3)) = ch.attr("Point3").and_then(parse_point) {
                    let (x1, y1) = ch
                        .attr("Point1")
                        .and_then(parse_point)
                        .unwrap_or((cur_x, cur_y));
                    let (x2, y2) = ch.attr("Point2").and_then(parse_point).unwrap_or((x3, y3));
                    let (p1x, p1y) = to_pdf(x1, y1);
                    let (p2x, p2y) = to_pdf(x2, y2);
                    let (p3x, p3y) = to_pdf(x3, y3);
                    let _ = writeln!(
                        out,
                        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                        p1x, p1y, p2x, p2y, p3x, p3y
                    );
                    cur_x = x3;
                    cur_y = y3;
                }
            }
            "Arc" => {
                if let (Some((ex, ey)), Some((rx, ry))) = (
                    ch.attr("EndPoint").and_then(parse_point),
                    ch.attr("EllipseSize").and_then(parse_point),
                ) {
                    let rot = ch
                        .attr("RotationAngle")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let large = is_true(ch.attr("LargeArc"));
                    let sweep = is_true(ch.attr("SweepDirection"));
                    for seg in arc_to_cubics(cur_x, cur_y, rx, ry, rot, large, sweep, ex, ey) {
                        let (p1x, p1y) = to_pdf(seg[0], seg[1]);
                        let (p2x, p2y) = to_pdf(seg[2], seg[3]);
                        let (p3x, p3y) = to_pdf(seg[4], seg[5]);
                        let _ = writeln!(
                            out,
                            "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c",
                            p1x, p1y, p2x, p2y, p3x, p3y
                        );
                    }
                    cur_x = ex;
                    cur_y = ey;
                }
            }
            "Close" => {
                out.push_str("h\n");
            }
            _ => {}
        }
    }
    out
}

pub(super) fn parse_point(s: &str) -> Option<(f64, f64)> {
    let mut it = s.split_whitespace().filter_map(|t| t.parse::<f64>().ok());
    Some((it.next()?, it.next()?))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn arc_to_cubics(
    x1: f64,
    y1: f64,
    rx_in: f64,
    ry_in: f64,
    phi_deg: f64,
    large_arc: bool,
    sweep: bool,
    x2: f64,
    y2: f64,
) -> Vec<[f64; 6]> {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-6 || ry < 1e-6 || ((x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6) {
        return vec![[x1, y1, x2, y2, x2, y2]];
    }
    let phi = phi_deg * PI / 180.0;
    let cos_p = phi.cos();
    let sin_p = phi.sin();
    let dx = (x1 - x2) * 0.5;
    let dy = (y1 - y2) * 0.5;
    let x1p = cos_p * dx + sin_p * dy;
    let y1p = -sin_p * dx + cos_p * dy;

    let lam = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-12);
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign * (num / den).sqrt();
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);

    let cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5;

    let theta1 = ((y1p - cyp) / ry).atan2((x1p - cxp) / rx);
    let theta2 = ((-y1p - cyp) / ry).atan2((-x1p - cxp) / rx);
    let mut dtheta = theta2 - theta1;
    if sweep && dtheta < 0.0 {
        dtheta += 2.0 * PI;
    } else if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * PI;
    }

    let segs = (dtheta.abs() / (PI * 0.5)).ceil().max(1.0) as usize;
    let step = dtheta / segs as f64;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();
    let mut out = Vec::with_capacity(segs);

    let mut t = theta1;
    for _ in 0..segs {
        let t_next = t + step;
        let (st, ct) = t.sin_cos();
        let (sn, cn) = t_next.sin_cos();
        let p0x = rx * ct;
        let p0y = ry * st;
        let p3x = rx * cn;
        let p3y = ry * sn;
        let p1x = p0x - alpha * rx * st;
        let p1y = p0y + alpha * ry * ct;
        let p2x = p3x + alpha * rx * sn;
        let p2y = p3y - alpha * ry * cn;

        let map = |px: f64, py: f64| -> (f64, f64) {
            (cx + cos_p * px - sin_p * py, cy + sin_p * px + cos_p * py)
        };
        let (c1x, c1y) = map(p1x, p1y);
        let (c2x, c2y) = map(p2x, p2y);
        let (ex, ey) = map(p3x, p3y);
        out.push([c1x, c1y, c2x, c2y, ex, ey]);
        t = t_next;
    }
    out
}
