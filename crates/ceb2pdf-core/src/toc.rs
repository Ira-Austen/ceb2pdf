use anyhow::Result;

use crate::ceb::decode_c_string;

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
                // Combined v1 + v2 block: sub_10008780 jumps to v1_end and parses v2 entries if ver2 == 2.
                let ver2 = u16::from_le_bytes(data[v1_end..v1_end + 2].try_into().unwrap());
                let cnt2 = u32::from_le_bytes(data[v1_end + 2..v1_end + 6].try_into().unwrap()) as usize;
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
    for i in 0..count {
        let base = i * 81;
        if base + 81 > slice.len() {
            break;
        }
        let rec = &slice[base..base + 81];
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
    for i in 0..count {
        let base = i * 273;
        if base + 273 > slice.len() {
            break;
        }
        let rec = &slice[base..base + 273];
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
    for i in 0..count {
        let base = i * 298;
        if base + 298 > slice.len() {
            break;
        }
        let rec = &slice[base..base + 298];
        let level = u16::from_le_bytes(rec[0..2].try_into().unwrap());
        let title = decode_c_string(&rec[2..258], charset);
        let flags = u16::from_le_bytes(rec[258..260].try_into().unwrap());
        let link_type = rec[260];
        let page = u32::from_le_bytes(rec[261..265].try_into().unwrap());
        let fit_mode = match rec[265] {
            1 => TocFitMode::Xyz,
            3 => TocFitMode::FitH,
            4 => TocFitMode::FitV,
            5 => TocFitMode::FitR,
            _ => TocFitMode::Fit,
        };
        let c0 = f64::from_le_bytes(rec[266..274].try_into().unwrap());
        let c1 = f64::from_le_bytes(rec[274..282].try_into().unwrap());
        let c2 = f64::from_le_bytes(rec[282..290].try_into().unwrap());
        let c3 = f64::from_le_bytes(rec[290..298].try_into().unwrap());
        out.push(TocEntry {
            level,
            title,
            flags,
            link_type,
            page,
            fit_mode,
            coords: [c0, c1, c2, c3],
        });
    }
}

/// Convert flat `level`-tagged TOC records into a hierarchical tree.
pub fn build_toc_tree(entries: &[TocEntry]) -> Vec<TocNode> {
    let mut roots: Vec<TocNode> = Vec::new();
    // Stack of (level, index path into `roots`)
    let mut stack: Vec<(u16, Vec<usize>)> = Vec::new();

    for entry in entries {
        while let Some(&(top_level, _)) = stack.last() {
            if top_level >= entry.level {
                stack.pop();
            } else {
                break;
            }
        }
        let node = TocNode {
            entry: entry.clone(),
            children: Vec::new(),
        };
        if let Some((_, parent_path)) = stack.last().cloned() {
            let parent = get_node_mut(&mut roots, &parent_path);
            let idx = parent.children.len();
            parent.children.push(node);
            let mut new_path = parent_path;
            new_path.push(idx);
            stack.push((entry.level, new_path));
        } else {
            let idx = roots.len();
            roots.push(node);
            stack.push((entry.level, vec![idx]));
        }
    }
    roots
}

fn get_node_mut<'a>(roots: &'a mut [TocNode], path: &[usize]) -> &'a mut TocNode {
    let mut cur = &mut roots[path[0]];
    for &idx in &path[1..] {
        cur = &mut cur.children[idx];
    }
    cur
}

/// Encode a UTF-8 string as a PDF UTF-16BE hex string with BOM (`<FEFF...>`).
pub fn pdf_utf16be_hex_string(text: &str) -> String {
    let mut hex = String::with_capacity(text.len() * 4 + 6);
    hex.push_str("<FEFF");
    for unit in text.encode_utf16() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:04X}", unit);
    }
    hex.push('>');
    hex
}

/// Serialize a TOC tree into PDF `/Outlines` indirect objects.
/// Returns `(outlines_root_obj_num, Vec<(obj_num, obj_bytes)>)`.
pub fn build_pdf_outlines(
    nodes: &[TocNode],
    page_obj_nums: &[u32],
    page_heights: &[f64],
    next_obj_num: &mut u32,
) -> Option<(u32, Vec<(u32, Vec<u8>)>)> {
    if nodes.is_empty() || page_obj_nums.is_empty() {
        return None;
    }

    let root_id = *next_obj_num;
    *next_obj_num += 1;

    let mut objs: Vec<(u32, Vec<u8>)> = Vec::new();
    let (first_id, last_id, total_open) = emit_outline_siblings(
        nodes,
        root_id,
        page_obj_nums,
        page_heights,
        next_obj_num,
        &mut objs,
    );

    let root_dict = format!(
        "{root_id} 0 obj\n<< /Type /Outlines /First {first_id} 0 R /Last {last_id} 0 R /Count {total_open} >>\nendobj\n"
    );
    objs.insert(0, (root_id, root_dict.into_bytes()));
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

        // CEB page numbers are usually 1-based (sometimes 0-based); clamp safely.
        let page_idx = node
            .entry
            .page
            .saturating_sub(1)
            .min((page_obj_nums.len() - 1) as u32) as usize;
        let page_obj = page_obj_nums[page_idx];
        let page_h = page_heights.get(page_idx).copied().unwrap_or(842.0);

        let dest = match node.entry.fit_mode {
            TocFitMode::Xyz => {
                let x = node.entry.coords[0];
                let y = (page_h - node.entry.coords[1]).clamp(0.0, page_h);
                let zoom = node.entry.coords[2];
                format!("[{page_obj} 0 R /XYZ {x:.2} {y:.2} {zoom:.2}]")
            }
            TocFitMode::FitH => {
                let top = (page_h - node.entry.coords[0]).clamp(0.0, page_h);
                format!("[{page_obj} 0 R /FitH {top:.2}]")
            }
            TocFitMode::FitV => {
                let left = node.entry.coords[0].max(0.0);
                format!("[{page_obj} 0 R /FitV {left:.2}]")
            }
            TocFitMode::FitR => {
                let l = node.entry.coords[0];
                let t = (page_h - node.entry.coords[1]).clamp(0.0, page_h);
                let r = node.entry.coords[2];
                let b = (page_h - node.entry.coords[3]).clamp(0.0, page_h);
                format!("[{page_obj} 0 R /FitR {l:.2} {b:.2} {r:.2} {t:.2}]")
            }
            TocFitMode::Fit => format!("[{page_obj} 0 R /Fit]"),
        };

        let mut dict = format!(
            "{my_id} 0 obj\n<< /Title {} /Parent {parent_id} 0 R /Dest {dest}",
            pdf_utf16be_hex_string(&node.entry.title)
        );
        if let Some(p) = prev {
            dict.push_str(&format!(" /Prev {p} 0 R"));
        }
        if let Some(n) = next {
            dict.push_str(&format!(" /Next {n} 0 R"));
        }
        if let Some((cf, cl, cc)) = child_info {
            dict.push_str(&format!(" /First {cf} 0 R /Last {cl} 0 R /Count {cc}"));
        }
        dict.push_str(" >>\nendobj\n");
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

        // Entry 1: level 0, "第一章 总则", page 2
        let mut rec1 = [0u8; 298];
        rec1[0..2].copy_from_slice(&0u16.to_le_bytes());
        let (gbk1, _, _) = encoding_rs::GBK.encode("第一章 总则");
        rec1[2..2 + gbk1.len()].copy_from_slice(&gbk1);
        rec1[261..265].copy_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&rec1);

        // Entry 2: level 1, "第一条", page 2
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
        let (root_id, objs) = build_pdf_outlines(&tree, &[3, 12], &[842.0, 842.0], &mut next_id).unwrap();
        assert_eq!(root_id, 100);
        assert_eq!(objs.len(), 3);
        let root_str = String::from_utf8_lossy(&objs[0].1);
        assert!(root_str.contains("/Type /Outlines"));
        assert!(root_str.contains("/Count 2"));
    }
}
