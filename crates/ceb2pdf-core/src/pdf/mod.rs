mod encrypt;
mod eu_fonts;
mod parser;
mod resources;
mod stamps;

pub(crate) use eu_fonts::decode_founder_eu_bytes;
pub(crate) use parser::{
    collect_ordered_pages, contains_token_pair, extract_balanced_dict, extract_indirect_ref,
    extract_name_value, extract_object_stream, find_key_value, find_stream_keyword, find_subslice,
    parse_decrypted_pdf_objects, parse_indirect_ref_list, parse_uint, resolve_page_media_box,
};
pub(crate) use resources::{page_resources, resource_dict};

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, bail};

use crate::crypto::ContentCipher;
use crate::fonts::normalize_font_names_in_object;
use crate::pdf_crypto::StandardSecurityHandler;
use crate::stamp::SealStamp;
use crate::toc::{TocNode, build_pdf_outlines};
use crate::zlib_util::zlib_compress;

use encrypt::{
    decrypt_strings_in_pdf_slice, extract_trailer_id0, parse_standard_encrypt_dict,
    verify_security_ceb_password,
};
use eu_fonts::rewrite_founder_eu_fonts;
use parser::{
    blank_encrypt_in_place, build_object_ranges, clean_trailer_dict, collect_font_names,
    detect_encrypt_filter, detect_encrypt_filter_global, is_page_object, parse_classic_xref_chain,
    replace_int_entry, resolve_stream_length, scan_indirect_objects, skip_stream_eol,
    trim_to_endobj, verify_single_stream,
};
use stamps::{
    add_seal_resources, build_stream_object, inject_outlines_into_catalog, wrap_page_contents,
};

#[derive(Clone)]
pub struct PdfOptions {
    pub normalize_fonts: bool,
    pub verify_streams: bool,
    pub embed_stamps: bool,
    pub embed_toc: bool,
    pub password: Option<String>,
}

impl std::fmt::Debug for PdfOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfOptions")
            .field("normalize_fonts", &self.normalize_fonts)
            .field("verify_streams", &self.verify_streams)
            .field("embed_stamps", &self.embed_stamps)
            .field("embed_toc", &self.embed_toc)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            normalize_fonts: true,
            verify_streams: false,
            embed_stamps: true,
            embed_toc: true,
            password: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StampPlacement {
    pub page: u32,
    pub signer: Option<String>,
    pub bmp_width: u32,
    pub bmp_height: u32,
    pub rect_left: f64,
    pub rect_top: f64,
    pub rect_right: f64,
    pub rect_bottom: f64,
    pub media_box: [f64; 4],
    pub pdf_x: f64,
    pub pdf_y: f64,
    pub pdf_w: f64,
    pub pdf_h: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PdfStats {
    pub pdf_version: String,
    pub encrypt_filter: Option<String>,
    pub object_count: usize,
    pub stream_count: usize,
    pub page_count: usize,
    pub flate_verified: usize,
    pub jpeg_verified: usize,
    pub stamps_embedded: usize,
    pub stamp_placements: Vec<StampPlacement>,
    pub toc_entries_embedded: usize,
    pub fonts: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct XrefEntry {
    pub offset: usize,
    pub generation: u16,
}

#[derive(Debug)]
struct ParsedClassicXref {
    entries: BTreeMap<u32, XrefEntry>,
    trailer_dict: Vec<u8>,
}

/// Find `%PDF-` within the first 1024 bytes (matching DFEParserKernel.dll sub_1025D470).
pub fn find_pdf_header(raw: &[u8]) -> Result<(usize, String)> {
    let limit = raw.len().min(1024);
    let pos = find_subslice(&raw[..limit], b"%PDF-")
        .context("Decoded CEB Section 1 does not contain a %PDF- header")?;
    let ver_end = raw[pos..]
        .iter()
        .position(|&b| b == b'\r' || b == b'\n' || b == b' ')
        .map(|o| pos + o)
        .unwrap_or((pos + 12).min(raw.len()));
    let ver = String::from_utf8_lossy(&raw[pos..ver_end]).into_owned();
    Ok((pos, ver))
}

/// Inspect embedded PDF without modifying it.
pub fn inspect_pdf(raw: &[u8]) -> Result<PdfStats> {
    let (pdf_start, pdf_version) = find_pdf_header(raw)?;
    let pdf = &raw[pdf_start..];
    let mut stats = PdfStats {
        pdf_version,
        ..Default::default()
    };

    let (entries, trailer_dict) = match parse_classic_xref_chain(pdf)? {
        Some(parsed) => (parsed.entries, Some(parsed.trailer_dict)),
        None => (scan_indirect_objects(pdf), None),
    };
    stats.object_count = entries.len();

    if let Some(ref tr) = trailer_dict {
        stats.encrypt_filter = detect_encrypt_filter(pdf, tr, &entries);
    } else {
        stats.encrypt_filter = detect_encrypt_filter_global(pdf);
    }

    let ordered = build_object_ranges(pdf, &entries);
    for &(_obj_num, start, end) in &ordered {
        let obj = trim_to_endobj(&pdf[start..end]);
        if find_stream_keyword(obj).is_some() {
            stats.stream_count += 1;
        } else {
            if is_page_object(obj) {
                stats.page_count += 1;
            }
            collect_font_names(obj, &mut stats.fonts);
        }
    }
    stats.fonts.sort();
    stats.fonts.dedup();
    Ok(stats)
}

/// Decrypt embedded PDF streams, remove `/Encrypt`, optionally composite Section 255 stamps,
/// inject Section 8 `/Outlines`, normalize GBK font names, and rebuild a clean PDF.
pub fn transform_pdf(
    raw: &[u8],
    cipher: Option<&ContentCipher>,
    stamps: &[SealStamp],
    toc_tree: &[TocNode],
    opts: &PdfOptions,
) -> Result<(Vec<u8>, PdfStats)> {
    let (pdf_start, pdf_version) = find_pdf_header(raw)?;
    let pdf = &raw[pdf_start..];

    let mut stats = PdfStats {
        pdf_version: pdf_version.clone(),
        ..Default::default()
    };

    let classic = parse_classic_xref_chain(pdf)?;
    let entries = match &classic {
        Some(c) => c.entries.clone(),
        None => scan_indirect_objects(pdf),
    };
    if entries.is_empty() {
        bail!("Could not locate any PDF objects in decoded CEB body");
    }
    stats.object_count = entries.len();

    let encrypt_filter = match &classic {
        Some(c) => detect_encrypt_filter(pdf, &c.trailer_dict, &entries),
        None => detect_encrypt_filter_global(pdf),
    };
    stats.encrypt_filter = encrypt_filter.clone();

    if let Some(ref filt) = encrypt_filter
        && filt != "EBX_FOUNDER"
        && filt != "SECURITY_CEB"
        && filt != "Standard"
    {
        bail!("This CEB file uses unsupported /Encrypt filter /{}", filt);
    }

    enum ActiveDecrypt<'a> {
        None,
        Founder(&'a ContentCipher),
        Standard(StandardSecurityHandler),
    }

    let enc_dict_bytes: Option<Vec<u8>> = classic.as_ref().and_then(|c| {
        let pos = find_key_value(&c.trailer_dict, b"/Encrypt")?;
        let rest = &c.trailer_dict[pos..];
        if rest.starts_with(b"<<") {
            extract_balanced_dict(rest)
        } else {
            let (obj_num, _) = parse_uint(rest)?;
            let ent = entries.get(&(obj_num as u32))?;
            let end = (ent.offset + 2048).min(pdf.len());
            let slice = trim_to_endobj(&pdf[ent.offset..end]);
            extract_balanced_dict(slice)
        }
    });

    let active_decrypt = match encrypt_filter.as_deref() {
        None => ActiveDecrypt::None,
        Some("Standard") => {
            let Some(ref enc_dict) = enc_dict_bytes else {
                bail!(
                    "Embedded PDF has /Filter /Standard, but /Encrypt dictionary could not be parsed"
                );
            };
            let id0 = classic
                .as_ref()
                .and_then(|c| extract_trailer_id0(&c.trailer_dict))
                .unwrap_or_default();
            let parsed = parse_standard_encrypt_dict(enc_dict, id0)?;
            let handler = StandardSecurityHandler::authenticate(&parsed, opts.password.as_deref())?;
            ActiveDecrypt::Standard(handler)
        }
        Some("SECURITY_CEB") => {
            if cipher.is_none() {
                bail!("Embedded PDF has /Filter /SECURITY_CEB, but CEB Section 4/5 key is missing");
            }
            if let Some(ref enc_dict) = enc_dict_bytes {
                verify_security_ceb_password(enc_dict, opts.password.as_deref())?;
            } else if opts.password.as_deref().is_none_or(str::is_empty) {
                return Err(crate::PasswordError::Required(
                    "该 CEB 文件受口令保护（SECURITY_CEB），请通过 -p/--password 或界面口令框提供打开口令"
                        .to_string(),
                )
                .into());
            }
            ActiveDecrypt::Founder(cipher.unwrap())
        }
        Some(other) => {
            if cipher.is_none() {
                bail!(
                    "Embedded PDF has /Encrypt ({:?}), but CEB Section 4/5 key is missing",
                    other
                );
            }
            ActiveDecrypt::Founder(cipher.unwrap())
        }
    };

    let encrypt_obj_num = classic
        .as_ref()
        .and_then(|c| extract_indirect_ref(&c.trailer_dict, b"/Encrypt"));
    let root_obj_num = classic
        .as_ref()
        .and_then(|c| extract_indirect_ref(&c.trailer_dict, b"/Root"));

    let ordered = build_object_ranges(pdf, &entries);

    if let Some(classic_xref) = classic {
        // Step 1: Decrypt streams & collect object map by object number.
        let mut objects: BTreeMap<u32, (u16, Vec<u8>)> = BTreeMap::new();

        for &(obj_num, start, end) in &ordered {
            if Some(obj_num) == encrypt_obj_num {
                continue;
            }
            let gen_num = entries[&obj_num].generation;
            let trimmed = trim_to_endobj(&pdf[start..end]);

            let new_obj = if let Some(stream_kw_pos) = find_stream_keyword(trimmed) {
                stats.stream_count += 1;
                let dict_part = &trimmed[..stream_kw_pos];
                let is_xref_stream = contains_token_pair(dict_part, b"/Type", b"/XRef");
                let is_metadata = contains_token_pair(dict_part, b"/Type", b"/Metadata");
                let data_start = skip_stream_eol(trimmed, stream_kw_pos + 6);
                let stream_len =
                    resolve_stream_length(pdf, dict_part, trimmed, data_start, &entries)?;
                if data_start + stream_len > trimmed.len() {
                    bail!(
                        "Stream length {} in object {} exceeds object bounds",
                        stream_len,
                        obj_num
                    );
                }
                let raw_stream = &trimmed[data_start..data_start + stream_len];
                let final_stream = if !is_xref_stream && !raw_stream.is_empty() {
                    match &active_decrypt {
                        ActiveDecrypt::None => raw_stream.to_vec(),
                        ActiveDecrypt::Founder(c) => c.decrypt_pdf_stream(raw_stream),
                        ActiveDecrypt::Standard(h) => {
                            h.decrypt_stream(obj_num, gen_num, raw_stream, is_metadata)?
                        }
                    }
                } else {
                    raw_stream.to_vec()
                };

                if opts.verify_streams {
                    verify_single_stream(obj_num, dict_part, &final_stream, &mut stats)?;
                }

                let mut new_dict = match &active_decrypt {
                    ActiveDecrypt::Standard(h) => {
                        decrypt_strings_in_pdf_slice(dict_part, obj_num, gen_num, h)?
                    }
                    _ => dict_part.to_vec(),
                };
                if final_stream.len() != raw_stream.len() {
                    new_dict = replace_int_entry(&new_dict, b"/Length", final_stream.len());
                }

                let mut rebuilt = Vec::with_capacity(new_dict.len() + final_stream.len() + 48);
                rebuilt.extend_from_slice(&new_dict);
                rebuilt.extend_from_slice(&trimmed[stream_kw_pos..data_start]);
                rebuilt.extend_from_slice(&final_stream);
                rebuilt.extend_from_slice(&trimmed[data_start + stream_len..]);
                rebuilt
            } else {
                let mut obj_buf = match &active_decrypt {
                    ActiveDecrypt::Standard(h) => {
                        decrypt_strings_in_pdf_slice(trimmed, obj_num, gen_num, h)?
                    }
                    _ => trimmed.to_vec(),
                };
                if is_page_object(&obj_buf) {
                    stats.page_count += 1;
                }
                collect_font_names(&obj_buf, &mut stats.fonts);
                if opts.normalize_fonts {
                    obj_buf = normalize_font_names_in_object(&obj_buf);
                }
                obj_buf
            };

            objects.insert(obj_num, (gen_num, new_obj));
        }

        // Step 2: Determine ordered Page objects and their MediaBoxes (walking /Parent if inherited).
        let page_obj_nums = collect_ordered_pages(&objects, root_obj_num);
        if stats.page_count == 0 {
            stats.page_count = page_obj_nums.len();
        }
        let page_boxes: Vec<[f64; 4]> = page_obj_nums
            .iter()
            .map(|&pid| resolve_page_media_box(&objects, pid))
            .collect();
        let page_heights: Vec<f64> = page_boxes.iter().map(|mb| (mb[3] - mb[1]).abs()).collect();

        let mut next_obj_num = objects.keys().copied().max().unwrap_or(0) + 1;

        // Step 2b: Repair unembedded Founder EU-* private Latin fonts (e.g. EU-BZ encoding digits
        // as 0xD4B0..0xD4B9 -> "圆园员缘") into clean standard Type1 fonts + ASCII strings.
        if opts.normalize_fonts {
            rewrite_founder_eu_fonts(&mut objects, &page_obj_nums);
        }

        // Step 3: Composite electronic seals (Section 255) onto target pages with transparent /SMask.
        // Each stamped page's original /Contents is wrapped in `q ... Q` so residual CTM scaling
        // or clipping paths cannot enlarge or clip the overlaid seals.
        if opts.embed_stamps && !stamps.is_empty() && !page_obj_nums.is_empty() {
            struct PreparedSeal {
                name: String,
                img_id: u32,
                x: f64,
                y: f64,
                w: f64,
                h: f64,
            }
            let mut page_seals: HashMap<u32, Vec<PreparedSeal>> = HashMap::new();
            for (idx, stamp) in stamps.iter().enumerate() {
                let page_idx = stamp
                    .page
                    .saturating_sub(1)
                    .min((page_obj_nums.len() - 1) as u32) as usize;
                let page_obj = page_obj_nums[page_idx];
                let mb = page_boxes[page_idx];

                let (rgb, alpha) = stamp.split_rgb_alpha();
                let rgb_z = zlib_compress(&rgb)?;
                let alpha_z = zlib_compress(&alpha)?;

                let smask_id = next_obj_num;
                next_obj_num += 1;
                let img_id = next_obj_num;
                next_obj_num += 1;

                let smask_obj = build_stream_object(
                    smask_id,
                    &format!(
                        "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                        stamp.width,
                        stamp.height,
                        alpha_z.len()
                    ),
                    &alpha_z,
                );
                let img_obj = build_stream_object(
                    img_id,
                    &format!(
                        "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask {} 0 R /Filter /FlateDecode /Length {} >>",
                        stamp.width,
                        stamp.height,
                        smask_id,
                        rgb_z.len()
                    ),
                    &rgb_z,
                );

                let x = mb[0] + stamp.rect.left;
                let w = (stamp.rect.right - stamp.rect.left).max(1.0);
                let h = (stamp.rect.bottom - stamp.rect.top).max(1.0);
                let y = (mb[3] - stamp.rect.bottom).max(mb[1]);
                let seal_name = format!("CebSeal{}", idx);

                stats.stamp_placements.push(StampPlacement {
                    page: (page_idx + 1) as u32,
                    signer: stamp.signer.clone(),
                    bmp_width: stamp.width,
                    bmp_height: stamp.height,
                    rect_left: stamp.rect.left,
                    rect_top: stamp.rect.top,
                    rect_right: stamp.rect.right,
                    rect_bottom: stamp.rect.bottom,
                    media_box: mb,
                    pdf_x: x,
                    pdf_y: y,
                    pdf_w: w,
                    pdf_h: h,
                });

                objects.insert(smask_id, (0, smask_obj));
                objects.insert(img_id, (0, img_obj));

                page_seals.entry(page_obj).or_default().push(PreparedSeal {
                    name: seal_name,
                    img_id,
                    x,
                    y,
                    w,
                    h,
                });
                stats.stamps_embedded += 1;
            }

            for (page_obj_id, mut seals) in page_seals {
                add_seal_resources(
                    &mut objects,
                    page_obj_id,
                    seals.iter_mut().map(|seal| (&mut seal.name, seal.img_id)),
                );

                let prefix_q_id = next_obj_num;
                next_obj_num += 1;
                let suffix_draw_id = next_obj_num;
                next_obj_num += 1;

                let prefix_q_obj = build_stream_object(prefix_q_id, "<< /Length 2 >>", b"q\n");

                let mut draw_ops = String::from("Q\n");
                for seal in &seals {
                    draw_ops.push_str(&format!(
                        "q\n{:.3} 0 0 {:.3} {:.3} {:.3} cm\n/{} Do\nQ\n",
                        seal.w, seal.h, seal.x, seal.y, seal.name
                    ));
                }
                let draw_z = zlib_compress(draw_ops.as_bytes())?;
                let suffix_draw_obj = build_stream_object(
                    suffix_draw_id,
                    &format!("<< /Filter /FlateDecode /Length {} >>", draw_z.len()),
                    &draw_z,
                );

                objects.insert(prefix_q_id, (0, prefix_q_obj));
                objects.insert(suffix_draw_id, (0, suffix_draw_obj));

                if let Some((_, page_bytes)) = objects.get_mut(&page_obj_id) {
                    *page_bytes = wrap_page_contents(page_bytes, prefix_q_id, suffix_draw_id);
                }
            }
        }

        // Step 4: Inject Section 8 TOC bookmarks into /Catalog -> /Outlines.
        if opts.embed_toc
            && !toc_tree.is_empty()
            && !page_obj_nums.is_empty()
            && let Some((outlines_root_id, outline_objs)) =
                build_pdf_outlines(toc_tree, &page_obj_nums, &page_heights, &mut next_obj_num)
        {
            let count = outline_objs.len().saturating_sub(1);
            for (oid, obytes) in outline_objs {
                objects.insert(oid, (0, obytes));
            }
            let catalog_id = root_obj_num.or_else(|| {
                objects
                    .iter()
                    .find(|(_, (_, b))| contains_token_pair(b, b"/Type", b"/Catalog"))
                    .map(|(&id, _)| id)
            });
            if let Some(cid) = catalog_id
                && let Some((_, cat_bytes)) = objects.get_mut(&cid)
            {
                *cat_bytes = inject_outlines_into_catalog(cat_bytes, outlines_root_id);
                stats.toc_entries_embedded = count;
            }
        }

        // Step 5: Emit clean PDF + xref table.
        let mut out = Vec::with_capacity(pdf.len() + 8192);
        out.extend_from_slice(pdf_version.as_bytes());
        out.push(b'\n');

        let mut new_offsets: BTreeMap<u32, (usize, u16)> = BTreeMap::new();
        for (&obj_num, (gen_num, bytes)) in &objects {
            let off = out.len();
            out.extend_from_slice(bytes);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            new_offsets.insert(obj_num, (off, *gen_num));
        }

        let xref_offset = out.len();
        let max_obj = new_offsets.keys().copied().max().unwrap_or(0);
        let size = max_obj.saturating_add(1);

        // Emit multi-subsection classic xref table so sparse high object IDs never OOM.
        out.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        let sorted_nums: Vec<u32> = new_offsets.keys().copied().collect();
        let mut idx = 0usize;
        while idx < sorted_nums.len() {
            let first = sorted_nums[idx];
            let mut count = 1usize;
            while idx + count < sorted_nums.len()
                && sorted_nums[idx + count] == first.saturating_add(count as u32)
            {
                count += 1;
            }
            out.extend_from_slice(format!("{first} {count}\n").as_bytes());
            for &num in &sorted_nums[idx..idx + count] {
                let (off, gen_num) = new_offsets[&num];
                out.extend_from_slice(format!("{:010} {:05} n \n", off, gen_num).as_bytes());
            }
            idx += count;
        }

        let cleaned_trailer = clean_trailer_dict(&classic_xref.trailer_dict, size);
        out.extend_from_slice(b"trailer\n");
        out.extend_from_slice(&cleaned_trailer);
        out.extend_from_slice(format!("\nstartxref\n{}\n%%EOF\n", xref_offset).as_bytes());

        stats.object_count = objects.len();
        stats.fonts.sort();
        stats.fonts.dedup();
        Ok((out, stats))
    } else {
        // Fallback for PDF 1.5+ cross-reference streams: decrypt streams in-place.
        let mut out = pdf.to_vec();
        for &(obj_num, start, end) in &ordered {
            let trimmed = trim_to_endobj(&pdf[start..end]);
            if let Some(stream_kw_pos) = find_stream_keyword(trimmed) {
                stats.stream_count += 1;
                let dict_part = &trimmed[..stream_kw_pos];
                let is_xref_stream = contains_token_pair(dict_part, b"/Type", b"/XRef");
                let data_start = skip_stream_eol(trimmed, stream_kw_pos + 6);
                let stream_len =
                    resolve_stream_length(pdf, dict_part, trimmed, data_start, &entries)?;
                if data_start + stream_len > trimmed.len() {
                    bail!(
                        "Stream length {} in object {} exceeds object bounds",
                        stream_len,
                        obj_num
                    );
                }
                if !is_xref_stream && stream_len > 0 {
                    let abs_start = start + data_start;
                    let dec = match &active_decrypt {
                        ActiveDecrypt::None => pdf[abs_start..abs_start + stream_len].to_vec(),
                        ActiveDecrypt::Founder(c) => {
                            c.decrypt_pdf_stream(&pdf[abs_start..abs_start + stream_len])
                        }
                        ActiveDecrypt::Standard(h) => {
                            let is_meta = contains_token_pair(dict_part, b"/Type", b"/Metadata");
                            let d = h.decrypt_stream(
                                obj_num,
                                entries[&obj_num].generation,
                                &pdf[abs_start..abs_start + stream_len],
                                is_meta,
                            )?;
                            if d.len() != stream_len {
                                bail!(
                                    "PDF 1.5+ XRef-stream AES decryption requires xref rebuild (object {} length changed {} -> {})",
                                    obj_num,
                                    stream_len,
                                    d.len()
                                );
                            }
                            d
                        }
                    };
                    if opts.verify_streams {
                        verify_single_stream(obj_num, dict_part, &dec, &mut stats)?;
                    }
                    out[abs_start..abs_start + stream_len].copy_from_slice(&dec);
                } else if is_xref_stream {
                    blank_encrypt_in_place(&mut out[start..start + stream_kw_pos]);
                }
            } else {
                if is_page_object(trimmed) {
                    stats.page_count += 1;
                }
                collect_font_names(trimmed, &mut stats.fonts);
            }
        }
        stats.fonts.sort();
        stats.fonts.dedup();
        Ok((out, stats))
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;
    use crate::stamp::StampRect;
    use crate::zlib_util::{DEFAULT_MAX_STREAM_BYTES, read_zlib_bounded};

    #[test]
    fn stamp_injection_isolates_unclosed_ctm_and_inherits_mediabox() {
        let mut pdf = Vec::new();
        let mut offsets: Vec<(u32, usize)> = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");

        let mut push_obj = |id: u32, body: &[u8]| {
            offsets.push((id, pdf.len()));
            pdf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        };

        push_obj(1, b"<< /Type /Catalog /Pages 2 0 R >>");
        push_obj(
            2,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 595 842] >>",
        );
        push_obj(
            3,
            b"<< /Type /Page /Parent 2 0 R /Resources << >> /Contents 4 0 R >>",
        );
        let content = b"10 0 0 10 0 0 cm\n";
        let stream_obj = format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            content.len(),
            std::str::from_utf8(content).unwrap()
        );
        push_obj(4, stream_obj.as_bytes());

        let xref_off = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
        );
        for (_, off) in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
                offsets.len() + 1
            )
            .as_bytes(),
        );

        let stamp = SealStamp {
            page: 1,
            rect: StampRect {
                left: 100.0,
                top: 200.0,
                right: 219.0,
                bottom: 319.0,
            },
            signer: Some("测试印章".to_string()),
            seal_id: None,
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
            ],
        };

        let opts = PdfOptions {
            normalize_fonts: false,
            verify_streams: false,
            embed_stamps: true,
            embed_toc: false,
            password: None,
        };
        let (out_pdf, stats) = transform_pdf(&pdf, None, &[stamp], &[], &opts).unwrap();
        assert_eq!(stats.stamps_embedded, 1);
        assert_eq!(stats.stamp_placements.len(), 1);
        let pl = &stats.stamp_placements[0];
        assert_eq!(pl.media_box, [0.0, 0.0, 595.0, 842.0]);
        assert!((pl.pdf_x - 100.0).abs() < 0.01);
        assert!((pl.pdf_y - (842.0 - 319.0)).abs() < 0.01);
        assert!((pl.pdf_w - 119.0).abs() < 0.01);
        assert!((pl.pdf_h - 119.0).abs() < 0.01);

        let (objs, pages) = parse_decrypted_pdf_objects(&out_pdf).unwrap();
        assert_eq!(pages.len(), 1);
        let page_bytes = &objs[&pages[0]].1;
        let cpos = find_key_value(page_bytes, b"/Contents").unwrap();
        assert!(page_bytes[cpos..].starts_with(b"["));
        let cend = page_bytes[cpos..].iter().position(|&b| b == b']').unwrap();
        let cids = parse_indirect_ref_list(&page_bytes[cpos + 1..cpos + cend]);
        assert_eq!(cids.len(), 3, "expected [prefix_q, orig, suffix_draw]");

        let (_, prefix_raw) = extract_object_stream(&objs[&cids[0]].1, &objs).unwrap();
        assert_eq!(prefix_raw, b"q\n");

        let (suffix_dict, suffix_raw) = extract_object_stream(&objs[&cids[2]].1, &objs).unwrap();
        assert!(find_subslice(suffix_dict, b"/FlateDecode").is_some());
        let suffix_bytes = read_zlib_bounded(suffix_raw, DEFAULT_MAX_STREAM_BYTES).unwrap();
        let suffix_txt = String::from_utf8(suffix_bytes).unwrap();
        assert!(
            suffix_txt
                .starts_with("Q\nq\n119.000 0 0 119.000 100.000 523.000 cm\n/CebSeal0 Do\nQ\n"),
            "unexpected suffix draw ops: {suffix_txt:?}"
        );
    }

    #[test]
    fn parser_handles_endobj_in_stream_and_angle_brackets_in_literal_string() {
        let obj = b"1 0 obj\n<< /Length 14 >>\nstream\nXXendobjYYYYYY\nendstream\nendobj\n";
        let trimmed = trim_to_endobj(obj);
        assert!(trimmed.ends_with(b"endobj\n"));
        assert!(find_subslice(trimmed, b"endstream").is_some());

        let enc_dict = b"<< /Filter /Standard /O (abc>>def<<ghi) /U (xyz>>123) >>";
        let extracted = extract_balanced_dict(enc_dict).unwrap();
        assert_eq!(extracted.as_slice(), enc_dict.as_slice());

        // Unresolvable indirect /Length should fall through to `endstream` (len 5), not return 99.
        let pdf = b"1 0 obj\n<< /Length 99 0 R >>\nstream\nhello\nendstream\nendobj\n";
        let stream_pos = find_stream_keyword(pdf).unwrap();
        let data_start = skip_stream_eol(pdf, stream_pos + 6);
        let len = resolve_stream_length(pdf, &pdf[..stream_pos], pdf, data_start, &BTreeMap::new())
            .unwrap();
        assert_eq!(len, 5);
    }

    #[test]
    fn stamp_injection_wraps_missing_resources_properly() {
        let page = b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>\nendobj\n";
        let mut objects = BTreeMap::from([(3, (0, page.to_vec()))]);
        let mut name = String::from("CebSeal0");
        add_seal_resources(&mut objects, 3, [(&mut name, 10)]);
        let (_, out) = objects.remove(&3).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("/Resources << /XObject << /CebSeal0 10 0 R >> >>"));
    }
}
