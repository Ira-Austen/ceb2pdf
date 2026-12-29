use std::fmt::Write as _;

use anyhow::Result;

use crate::ceb::decode_c_string;

const MAX_TOC_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocFitMode {
    Fit,
    Xyz,
    FitH,
    FitV,
    FitR,
}

#[derive(Debug, Clone)]
pub struct TocEntry {
    pub level: u16,
    pub title: String,
    pub flags: u16,
    pub link_type: u8,
    /// 1-based page number (normalized from CEB's page index).
    pub page: u32,
    pub fit_mode: TocFitMode,
    pub coords: [f64; 4],
}

#[derive(Debug, Clone)]
pub struct TocNode {
    pub entry: TocEntry,
    pub children: Vec<TocNode>,
}

fn sanitize_coord(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

/// Parse CEB Section 8 (Catalog/TOC) matching CEBFileEngine.dll (sub_10008780 / sub_10008BB0 / sub_10008C10).
pub fn parse_toc_section(data: &[u8], charset: u16) -> Result<Vec<TocEntry>> {
    if data.len() < 6 {
        return Ok(Vec::new());
    }
    let version = u16::from_le_bytes(data[0..2].try_into().unwrap());
    let count = u32::from_le_bytes(data[2..6].try_into().unwrap()) as usize;
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    match version {
        1 => {
            let v1_end = 6usize.saturating_add(count.saturating_mul(81));
            if v1_end < data.len() && v1_end + 6 <= data.len() {
                let ver2 = u16::from_le_bytes(data[v1_end..v1_end + 2].try_into().unwrap());
                let cnt2 =
                    u32::from_le_bytes(data[v1_end + 2..v1_end + 6].try_into().unwrap()) as usize;
                if ver2 == 2 {
                    parse_v2_records(&data[v1_end + 6..], cnt2, charset, &mut entries);
                    return Ok(entries);
                }
            }
            parse_v1_records(&data[6..], count, charset, &mut entries);
        }
        2 => {
            parse_v2_records(&data[6..], count, charset, &mut entries);
        }
        3 => {
            parse_v3_records(&data[6..], count, charset, &mut entries);
        }
        _ => {}
    }

    Ok(entries)
}

fn parse_v1_records(slice: &[u8], count: usize, charset: u16, out: &mut Vec<TocEntry>) {
    let max_items = count.min(slice.len() / 81);
    out.reserve(max_items);
    for i in 0..max_items {
        let rec = &slice[i * 81..(i + 1) * 81];
        let level = u16::from_le_bytes(rec[0..2].try_into().unwrap());
        let title = decode_c_string(&rec[2..66], charset);
        let flags = u16::from_le_bytes(rec[66..68].try_into().unwrap());
        let link_type = rec[68];
        let page = u32::from_le_bytes(rec[69..73].try_into().unwrap());
        out.push(TocEntry {
            level,
            title,
            flags,
            link_type,
            page,
            fit_mode: TocFitMode::Fit,
            coords: [0.0; 4],
        });
    }
}

fn parse_v2_records(slice: &[u8], count: usize, charset: u16, out: &mut Vec<TocEntry>) {
    let max_items = count.min(slice.len() / 273);
    out.reserve(max_items);
    for i in 0..max_items {
        let rec = &slice[i * 273..(i + 1) * 273];
        let level = u16::from_le_bytes(rec[0..2].try_into().unwrap());
        let title = decode_c_string(&rec[2..258], charset);
        let flags = u16::from_le_bytes(rec[258..260].try_into().unwrap());
        let link_type = rec[260];
        let page = u32::from_le_bytes(rec[261..265].try_into().unwrap());
        out.push(TocEntry {
            level,
            title,
            flags,
            link_type,
            page,
            fit_mode: TocFitMode::Fit,
            coords: [0.0; 4],
        });
    }
}

fn parse_v3_records(slice: &[u8], count: usize, charset: u16, out: &mut Vec<TocEntry>) {
    let max_items = count.min(slice.len() / 298);
    out.reserve(max_items);
    for i in 0..max_items {
        let rec = &slice[i * 298..(i + 1) * 298];
        let level = u16::from_le_bytes(rec[0..2].try_into().unwrap());
        let title = decode_c_string(&rec[2..258], charset);
        let flags = u16::from_le_bytes(rec[258..260].try_into().unwrap());
        let link_type = rec[260];
        let page = u32::from_le_bytes(rec[261..265].try_into().unwrap());
        let raw_fit = match rec[265] {
            1 => TocFitMode::Xyz,
            3 => TocFitMode::FitH,
            4 => TocFitMode::FitV,
            5 => TocFitMode::FitR,
            _ => TocFitMode::Fit,
        };
        let c = [
            f64::from_le_bytes(rec[266..274].try_into().unwrap()),
            f64::from_le_bytes(rec[274..282].try_into().unwrap()),
            f64::from_le_bytes(rec[282..290].try_into().unwrap()),
            f64::from_le_bytes(rec[290..298].try_into().unwrap()),
        ];
        let (fit_mode, coords) = if c.iter().all(|v| v.is_finite()) {
            (raw_fit, c)
        } else {
            (TocFitMode::Fit, [0.0; 4])
        };
        out.push(TocEntry {
            level,
            title,
            flags,
            link_type,
            page,
            fit_mode,
            coords,
        });
    }
}

/// Convert flat `level`-tagged TOC records into a hierarchical tree in O(N) time and O(depth) space,
/// capping nesting depth at `MAX_TOC_DEPTH` to avoid stack overflows on corrupt inputs.
pub fn build_toc_tree(entries: &[TocEntry]) -> Vec<TocNode> {
    let mut roots: Vec<TocNode> = Vec::new();
    let mut stack: Vec<(u16, TocNode)> = Vec::new();

    for entry in entries {
        // Flush any open nodes at or deeper than `entry.level`.
        while let Some(&(top_level, _)) = stack.last() {
            if top_level >= entry.level {
                let (_, finished) = stack.pop().unwrap();
                if let Some((_, parent)) = stack.last_mut() {
                    parent.children.push(finished);
                } else {
                    roots.push(finished);
                }
            } else {
                break;
            }
        }

        let node = TocNode {
            entry: entry.clone(),
            children: Vec::new(),
        };
        if stack.len() >= MAX_TOC_DEPTH {
            // Clamp deeper entries as siblings under the deepest open parent.
            if let Some((_, top)) = stack.last_mut() {
                top.children.push(node);
            } else {
                roots.push(node);
            }
        } else {
            stack.push((entry.level, node));
        }
    }

    while let Some((_, finished)) = stack.pop() {
        if let Some((_, parent)) = stack.last_mut() {
            parent.children.push(finished);
        } else {
            roots.push(finished);
        }
    }
    roots
}

/// Encode a UTF-8 string as a PDF UTF-16BE hex string with BOM (`<FEFF...>`).
pub fn pdf_utf16be_hex_string(text: &str) -> String {
    let mut hex = String::with_capacity(text.len() * 4 + 6);
    hex.push_str("<FEFF");
    for unit in text.encode_utf16() {
        let _ = write!(&mut hex, "{:04X}", unit);
    }
    hex.push('>');
    hex
}

pub type PdfOutlineObjects = (u32, Vec<(u32, Vec<u8>)>);

/// Serialize a TOC tree into PDF `/Outlines` indirect objects (`N 0 obj\n<< ... >>\nendobj\n`).
/// Returns `(outlines_root_obj_num, Vec<(obj_num, obj_bytes)>)`.
pub fn build_pdf_outlines(
    nodes: &[TocNode],
    page_obj_nums: &[u32],
    page_heights: &[f64],
    next_obj_num: &mut u32,
) -> Option<PdfOutlineObjects> {
    let (root_id, dicts) =
        build_pdf_outline_dicts(nodes, page_obj_nums, page_heights, next_obj_num)?;
    let objs = dicts
        .into_iter()
        .map(|(id, body)| {
            use std::io::Write as _;
            let mut full = Vec::with_capacity(body.len() + 32);
            let _ = writeln!(&mut full, "{id} 0 obj");
            full.extend_from_slice(&body);
            full.extend_from_slice(b"\nendobj\n");
            (id, full)
        })
        .collect();
    Some((root_id, objs))
}

/// Serialize a TOC tree into raw PDF `/Outlines` dictionary bodies (`<< ... >>`).
/// Returns `(outlines_root_obj_num, Vec<(obj_num, dict_bytes)>)`.
pub(crate) fn build_pdf_outline_dicts(
    nodes: &[TocNode],
    page_obj_nums: &[u32],
    page_heights: &[f64],
    next_obj_num: &mut u32,
) -> Option<PdfOutlineObjects> {
    if nodes.is_empty() || page_obj_nums.is_empty() {
        return None;
    }

    let root_id = *next_obj_num;
    *next_obj_num += 1;

    // Pre-reserve index 0 for root dict to avoid O(N) `insert(0, ...)`.
    let mut objs: Vec<(u32, Vec<u8>)> = vec![(root_id, Vec::new())];
    let (first_id, last_id, total_open) = emit_outline_siblings(
        nodes,
        root_id,
        page_obj_nums,
        page_heights,
        next_obj_num,
        &mut objs,
    );

    objs[0].1 = format!(
        "<< /Type /Outlines /First {first_id} 0 R /Last {last_id} 0 R /Count {total_open} >>"
    )
    .into_bytes();
    Some((root_id, objs))
}

fn emit_outline_siblings(
    nodes: &[TocNode],
    parent_id: u32,
    page_obj_nums: &[u32],
    page_heights: &[f64],
    next_obj_num: &mut u32,
    out: &mut Vec<(u32, Vec<u8>)>,
) -> (u32, u32, usize) {
    let ids: Vec<u32> = nodes
        .iter()
        .map(|_| {
            let id = *next_obj_num;
            *next_obj_num += 1;
            id
        })
        .collect();

    let mut total_count = nodes.len();

    for (i, node) in nodes.iter().enumerate() {
        let my_id = ids[i];
        let prev = if i > 0 { Some(ids[i - 1]) } else { None };
        let next = if i + 1 < ids.len() {
            Some(ids[i + 1])
        } else {
            None
        };

        let child_info = if !node.children.is_empty() {
            let (cf, cl, cc) = emit_outline_siblings(
                &node.children,
                my_id,
                page_obj_nums,
                page_heights,
                next_obj_num,
                out,
            );
            total_count += cc;
            Some((cf, cl, cc))
        } else {
            None
        };

        let page_idx = node
            .entry
            .page
            .saturating_sub(1)
            .min((page_obj_nums.len() - 1) as u32) as usize;
        let page_obj = page_obj_nums[page_idx];
        let page_h = page_heights
            .get(page_idx)
            .copied()
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(842.0);

        let mut dict = String::with_capacity(128);
        let _ = write!(
            &mut dict,
            "<< /Title {} /Parent {parent_id} 0 R /Dest ",
            pdf_utf16be_hex_string(&node.entry.title)
        );
        match node.entry.fit_mode {
            TocFitMode::Xyz => {
                let x = sanitize_coord(node.entry.coords[0]);
                let y = (page_h - sanitize_coord(node.entry.coords[1])).clamp(0.0, page_h);
                let zoom = sanitize_coord(node.entry.coords[2]);
                let _ = write!(&mut dict, "[{page_obj} 0 R /XYZ {x:.2} {y:.2} {zoom:.2}]");
            }
            TocFitMode::FitH => {
                let top = (page_h - sanitize_coord(node.entry.coords[0])).clamp(0.0, page_h);
                let _ = write!(&mut dict, "[{page_obj} 0 R /FitH {top:.2}]");
            }
            TocFitMode::FitV => {
                let left = sanitize_coord(node.entry.coords[0]).max(0.0);
                let _ = write!(&mut dict, "[{page_obj} 0 R /FitV {left:.2}]");
            }
            TocFitMode::FitR => {
                let l = sanitize_coord(node.entry.coords[0]);
                let t = (page_h - sanitize_coord(node.entry.coords[1])).clamp(0.0, page_h);
                let r = sanitize_coord(node.entry.coords[2]);
                let b = (page_h - sanitize_coord(node.entry.coords[3])).clamp(0.0, page_h);
                let _ = write!(
                    &mut dict,
                    "[{page_obj} 0 R /FitR {l:.2} {b:.2} {r:.2} {t:.2}]"
                );
            }
            TocFitMode::Fit => {
                let _ = write!(&mut dict, "[{page_obj} 0 R /Fit]");
            }
        }
        if let Some(p) = prev {
            let _ = write!(&mut dict, " /Prev {p} 0 R");
        }
        if let Some(n) = next {
            let _ = write!(&mut dict, " /Next {n} 0 R");
        }
        if let Some((cf, cl, cc)) = child_info {
            let _ = write!(&mut dict, " /First {cf} 0 R /Last {cl} 0 R /Count {cc}");
        }
        dict.push_str(" >>");
        out.push((my_id, dict.into_bytes()));
    }

    (ids[0], *ids.last().unwrap(), total_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_v3_and_build_outlines() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&3u16.to_le_bytes()); // version 3
        buf.extend_from_slice(&2u32.to_le_bytes()); // 2 entries

        let mut rec1 = [0u8; 298];
        rec1[0..2].copy_from_slice(&0u16.to_le_bytes());
        let (gbk1, _, _) = encoding_rs::GBK.encode("第一章 总则");
        rec1[2..2 + gbk1.len()].copy_from_slice(&gbk1);
        rec1[261..265].copy_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&rec1);

        let mut rec2 = [0u8; 298];
        rec2[0..2].copy_from_slice(&1u16.to_le_bytes());
        let (gbk2, _, _) = encoding_rs::GBK.encode("第一条");
        rec2[2..2 + gbk2.len()].copy_from_slice(&gbk2);
        rec2[261..265].copy_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&rec2);

        let entries = parse_toc_section(&buf, 0).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "第一章 总则");
        assert_eq!(entries[1].title, "第一条");

        let tree = build_toc_tree(&entries);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].children.len(), 1);

        let mut next_id = 100u32;
        let (root_id, objs) =
            build_pdf_outlines(&tree, &[3, 12], &[842.0, 842.0], &mut next_id).unwrap();
        assert_eq!(root_id, 100);
        assert_eq!(objs.len(), 3);
        let root_str = String::from_utf8_lossy(&objs[0].1);
        assert!(root_str.contains("/Type /Outlines"));
        assert!(root_str.contains("/Count 2"));
    }

    #[test]
    fn deep_toc_capped_and_non_finite_coords_sanitized() {
        let entries: Vec<TocEntry> = (0..500)
            .map(|i| TocEntry {
                level: i as u16,
                title: format!("Item {i}"),
                flags: 0,
                link_type: 0,
                page: 1,
                fit_mode: TocFitMode::Xyz,
                coords: [f64::NAN, f64::INFINITY, -f64::INFINITY, 0.0],
            })
            .collect();
        let tree = build_toc_tree(&entries);
        let mut next_id = 10u32;
        let (_root, objs) = build_pdf_outline_dicts(&tree, &[1], &[842.0], &mut next_id).unwrap();
        assert_eq!(objs.len(), 501);
        for (_, body) in &objs {
            let s = std::str::from_utf8(body).unwrap();
            assert!(!s.contains("NaN"));
            assert!(!s.contains("inf"));
        }
    }
}
