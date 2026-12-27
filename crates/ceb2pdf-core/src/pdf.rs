use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use encoding_rs::GBK;

use crate::crypto::ContentCipher;
use crate::fonts::{
    display_font_name, is_pdf_delimiter, is_pdf_whitespace, normalize_font_names_in_object,
};
use crate::pdf_crypto::{
    PdfCipherKind, StandardEncryptDict, StandardSecurityHandler, security_ceb_password_hash,
};
use crate::stamp::SealStamp;
use crate::toc::{TocNode, build_pdf_outlines};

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

    if let Some(ref filt) = encrypt_filter {
        if filt != "EBX_FOUNDER" && filt != "SECURITY_CEB" && filt != "Standard" {
            bail!(
                "This CEB file uses unsupported /Encrypt filter /{}",
                filt
            );
        }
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
                bail!("Embedded PDF has /Filter /Standard, but /Encrypt dictionary could not be parsed");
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
        let page_heights: Vec<f64> = page_boxes
            .iter()
            .map(|mb| (mb[3] - mb[1]).abs())
            .collect();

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

            for (page_obj_id, seals) in page_seals {
                let res_ref = objects
                    .get(&page_obj_id)
                    .and_then(|(_, b)| extract_indirect_ref(b, b"/Resources"));

                if let Some(res_id) = res_ref {
                    if let Some((_, res_bytes)) = objects.get_mut(&res_id) {
                        for seal in &seals {
                            *res_bytes =
                                inject_xobject_into_resources(res_bytes, &seal.name, seal.img_id);
                        }
                    }
                } else if let Some((_, page_bytes)) = objects.get_mut(&page_obj_id) {
                    for seal in &seals {
                        *page_bytes =
                            inject_xobject_into_resources(page_bytes, &seal.name, seal.img_id);
                    }
                }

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
        if opts.embed_toc && !toc_tree.is_empty() && !page_obj_nums.is_empty() {
            if let Some((outlines_root_id, outline_objs)) =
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
                if let Some(cid) = catalog_id {
                    if let Some((_, cat_bytes)) = objects.get_mut(&cid) {
                        *cat_bytes = inject_outlines_into_catalog(cat_bytes, outlines_root_id);
                        stats.toc_entries_embedded = count;
                    }
                }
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
        let size = max_obj + 1;

        out.extend_from_slice(format!("xref\n0 {}\n", size).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for num in 1..size {
            if let Some(&(off, gen_num)) = new_offsets.get(&num) {
                out.extend_from_slice(format!("{:010} {:05} n \n", off, gen_num).as_bytes());
            } else {
                out.extend_from_slice(b"0000000000 65535 f \n");
            }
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

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

fn build_stream_object(obj_num: u32, dict: &str, stream_data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dict.len() + stream_data.len() + 48);
    out.extend_from_slice(format!("{obj_num} 0 obj\n{dict}\nstream\n").as_bytes());
    out.extend_from_slice(stream_data);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out
}

fn inject_xobject_into_resources(res_bytes: &[u8], name: &str, img_id: u32) -> Vec<u8> {
    let entry = format!(" /{name} {img_id} 0 R");
    if let Some(pos) = find_key_value(res_bytes, b"/XObject") {
        if res_bytes[pos..].starts_with(b"<<") {
            let insert_at = pos + 2;
            let mut out = Vec::with_capacity(res_bytes.len() + entry.len());
            out.extend_from_slice(&res_bytes[..insert_at]);
            out.extend_from_slice(entry.as_bytes());
            out.extend_from_slice(&res_bytes[insert_at..]);
            return out;
        }
    }
    // No /XObject dict yet: inject `/XObject << /CebSealN id 0 R >>` right after the first `<<`
    // (or inside inline `/Resources <<`).
    let anchor = find_key_value(res_bytes, b"/Resources")
        .and_then(|p| find_subslice(&res_bytes[p..], b"<<").map(|r| p + r + 2))
        .or_else(|| find_subslice(res_bytes, b"<<").map(|p| p + 2));
    if let Some(insert_at) = anchor {
        let snippet = format!(" /XObject <<{entry} >>");
        let mut out = Vec::with_capacity(res_bytes.len() + snippet.len());
        out.extend_from_slice(&res_bytes[..insert_at]);
        out.extend_from_slice(snippet.as_bytes());
        out.extend_from_slice(&res_bytes[insert_at..]);
        return out;
    }
    res_bytes.to_vec()
}

fn wrap_page_contents(page_bytes: &[u8], prefix_id: u32, suffix_id: u32) -> Vec<u8> {
    if let Some(val_pos) = find_key_value(page_bytes, b"/Contents") {
        if page_bytes[val_pos..].starts_with(b"[") {
            if let Some(rel_end) = page_bytes[val_pos..].iter().position(|&b| b == b']') {
                let inner = &page_bytes[val_pos + 1..val_pos + rel_end];
                let mut out = Vec::with_capacity(page_bytes.len() + 32);
                out.extend_from_slice(&page_bytes[..val_pos + 1]);
                out.extend_from_slice(format!("{prefix_id} 0 R ").as_bytes());
                out.extend_from_slice(inner);
                out.extend_from_slice(format!(" {suffix_id} 0 R").as_bytes());
                out.extend_from_slice(&page_bytes[val_pos + rel_end..]);
                return out;
            }
        } else if let Some((orig_num, l1)) = parse_uint(&page_bytes[val_pos..]) {
            let mut p = val_pos + l1;
            while p < page_bytes.len() && is_pdf_whitespace(page_bytes[p]) {
                p += 1;
            }
            if let Some((orig_gen, l2)) = parse_uint(&page_bytes[p..]) {
                p += l2;
                while p < page_bytes.len() && is_pdf_whitespace(page_bytes[p]) {
                    p += 1;
                }
                if p < page_bytes.len() && page_bytes[p] == b'R' {
                    let span_end = p + 1;
                    let replacement =
                        format!("[{prefix_id} 0 R {orig_num} {orig_gen} R {suffix_id} 0 R]");
                    let mut out = Vec::with_capacity(page_bytes.len() + replacement.len());
                    out.extend_from_slice(&page_bytes[..val_pos]);
                    out.extend_from_slice(replacement.as_bytes());
                    out.extend_from_slice(&page_bytes[span_end..]);
                    return out;
                }
            }
        }
    }
    // No existing /Contents: keep q/Q balanced by injecting both streams.
    if let Some(pos) = find_subslice(page_bytes, b"<<") {
        let insert_at = pos + 2;
        let snippet = format!(" /Contents [{prefix_id} 0 R {suffix_id} 0 R]");
        let mut out = Vec::with_capacity(page_bytes.len() + snippet.len());
        out.extend_from_slice(&page_bytes[..insert_at]);
        out.extend_from_slice(snippet.as_bytes());
        out.extend_from_slice(&page_bytes[insert_at..]);
        return out;
    }
    page_bytes.to_vec()
}

fn inject_outlines_into_catalog(cat_bytes: &[u8], outlines_id: u32) -> Vec<u8> {
    let cleaned = remove_dict_entry(cat_bytes, b"/Outlines");
    let cleaned = remove_dict_entry(&cleaned, b"/PageMode");
    if let Some(pos) = find_subslice(&cleaned, b"<<") {
        let insert_at = pos + 2;
        let snippet = format!(" /Outlines {outlines_id} 0 R /PageMode /UseOutlines");
        let mut out = Vec::with_capacity(cleaned.len() + snippet.len());
        out.extend_from_slice(&cleaned[..insert_at]);
        out.extend_from_slice(snippet.as_bytes());
        out.extend_from_slice(&cleaned[insert_at..]);
        return out;
    }
    cleaned
}

pub(crate) fn collect_ordered_pages(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    root_obj_num: Option<u32>,
) -> Vec<u32> {
    let catalog_id = root_obj_num.or_else(|| {
        objects
            .iter()
            .find(|(_, (_, b))| contains_token_pair(b, b"/Type", b"/Catalog"))
            .map(|(&id, _)| id)
    });
    if let Some(cid) = catalog_id {
        if let Some((_, cat_bytes)) = objects.get(&cid) {
            if let Some(pages_id) = extract_indirect_ref(cat_bytes, b"/Pages") {
                let mut result = Vec::new();
                let mut visited = Vec::new();
                collect_pages_recursive(objects, pages_id, &mut result, &mut visited);
                if !result.is_empty() {
                    return result;
                }
            }
        }
    }
    // Fallback: all objects with /Type /Page in object-number order
    objects
        .iter()
        .filter(|(_, (_, b))| is_page_object(b))
        .map(|(&id, _)| id)
        .collect()
}

fn collect_pages_recursive(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    node_id: u32,
    out: &mut Vec<u32>,
    visited: &mut Vec<u32>,
) {
    if visited.contains(&node_id) {
        return;
    }
    visited.push(node_id);
    let Some((_, bytes)) = objects.get(&node_id) else {
        return;
    };
    if is_page_object(bytes) {
        out.push(node_id);
        return;
    }
    if let Some(kids_pos) = find_key_value(bytes, b"/Kids") {
        if bytes[kids_pos..].starts_with(b"[") {
            if let Some(rel_end) = bytes[kids_pos..].iter().position(|&b| b == b']') {
                let arr = &bytes[kids_pos + 1..kids_pos + rel_end];
                for kid_id in parse_indirect_ref_list(arr) {
                    collect_pages_recursive(objects, kid_id, out, visited);
                }
            }
        }
    }
}

pub(crate) fn parse_indirect_ref_list(slice: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < slice.len() {
        while i < slice.len() && is_pdf_whitespace(slice[i]) {
            i += 1;
        }
        if let Some((num, l1)) = parse_uint(&slice[i..]) {
            let mut p = i + l1;
            while p < slice.len() && is_pdf_whitespace(slice[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&slice[p..]) {
                p += l2;
                while p < slice.len() && is_pdf_whitespace(slice[p]) {
                    p += 1;
                }
                if p < slice.len() && slice[p] == b'R' {
                    out.push(num as u32);
                    i = p + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

pub(crate) fn extract_media_box(bytes: &[u8]) -> Option<[f64; 4]> {
    let pos = find_key_value(bytes, b"/MediaBox")?;
    if !bytes[pos..].starts_with(b"[") {
        return None;
    }
    let rel_end = bytes[pos..].iter().position(|&b| b == b']')?;
    let inside = std::str::from_utf8(&bytes[pos + 1..pos + rel_end]).ok()?;
    let nums: Vec<f64> = inside
        .split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    if nums.len() >= 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

/// Resolve a page's `/MediaBox`, walking up the `/Parent` chain (up to 8 hops) when inherited.
fn resolve_page_media_box(
    objects: &BTreeMap<u32, (u16, Vec<u8>)>,
    page_id: u32,
) -> [f64; 4] {
    let mut cur_id = Some(page_id);
    for _ in 0..8 {
        let Some(id) = cur_id else {
            break;
        };
        let Some((_, bytes)) = objects.get(&id) else {
            break;
        };
        if let Some(mb) = extract_media_box(bytes) {
            return mb;
        }
        cur_id = extract_indirect_ref(bytes, b"/Parent");
    }
    [0.0, 0.0, 595.0, 842.0]
}

/// Helper used by `layout.rs` to parse a clean (already decrypted) PDF into an object map + ordered pages.
pub(crate) fn parse_decrypted_pdf_objects(
    pdf: &[u8],
) -> Result<(BTreeMap<u32, (u16, Vec<u8>)>, Vec<u32>)> {
    let classic = parse_classic_xref_chain(pdf)?;
    let (entries, root_obj) = match classic {
        Some(c) => {
            let r = extract_indirect_ref(&c.trailer_dict, b"/Root");
            (c.entries, r)
        }
        None => (scan_indirect_objects(pdf), None),
    };
    let ordered = build_object_ranges(pdf, &entries);
    let mut map = BTreeMap::new();
    for &(obj_num, start, end) in &ordered {
        let gen_num = entries[&obj_num].generation;
        map.insert(obj_num, (gen_num, trim_to_endobj(&pdf[start..end]).to_vec()));
    }
    let pages = collect_ordered_pages(&map, root_obj);
    Ok((map, pages))
}

/// Extract the raw bytes of a stream from an already-decrypted indirect object slice.
pub(crate) fn extract_object_stream<'a>(
    obj: &'a [u8],
    all_objects: &BTreeMap<u32, (u16, Vec<u8>)>,
) -> Option<(&'a [u8], &'a [u8])> {
    let kw = find_stream_keyword(obj)?;
    let dict = &obj[..kw];
    let data_start = skip_stream_eol(obj, kw + 6);

    let len = if let Some(pos) = find_key_value(dict, b"/Length") {
        let rest = &dict[pos..];
        if let Some((n1, l1)) = parse_uint(rest) {
            let mut p = l1;
            while p < rest.len() && is_pdf_whitespace(rest[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&rest[p..]) {
                let mut p2 = p + l2;
                while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
                    p2 += 1;
                }
                if p2 < rest.len() && rest[p2] == b'R' {
                    all_objects.get(&(n1 as u32)).and_then(|(_, lo)| {
                        let okw = find_subslice(lo, b"obj")?;
                        let mut q = okw + 3;
                        while q < lo.len() && is_pdf_whitespace(lo[q]) {
                            q += 1;
                        }
                        parse_uint(&lo[q..]).map(|(v, _)| v)
                    })
                } else {
                    Some(n1)
                }
            } else {
                Some(n1)
            }
        } else {
            None
        }
    } else {
        None
    };

    let stream_len = match len {
        Some(l) if data_start + l <= obj.len() => l,
        _ => {
            let rel_end = find_subslice(&obj[data_start..], b"endstream")?;
            let mut l = rel_end;
            if l >= 2 && &obj[data_start + l - 2..data_start + l] == b"\r\n" {
                l -= 2;
            } else if l >= 1
                && (obj[data_start + l - 1] == b'\n' || obj[data_start + l - 1] == b'\r')
            {
                l -= 1;
            }
            l
        }
    };
    Some((dict, &obj[data_start..data_start + stream_len]))
}

fn verify_single_stream(
    obj_num: u32,
    dict: &[u8],
    data: &[u8],
    stats: &mut PdfStats,
) -> Result<()> {
    if find_subslice(dict, b"/FlateDecode").is_some()
        && find_subslice(dict, b"/DCTDecode").is_none()
        && find_subslice(dict, b"/ASCII85Decode").is_none()
        && find_subslice(dict, b"/ASCIIHexDecode").is_none()
    {
        let mut dec = ZlibDecoder::new(data);
        let mut sink = Vec::new();
        dec.read_to_end(&mut sink).with_context(|| {
            format!(
                "Stream verification failed: object {} invalid zlib data",
                obj_num
            )
        })?;
        stats.flate_verified += 1;
    } else if find_subslice(dict, b"/DCTDecode").is_some() {
        if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
            bail!(
                "Stream verification failed: object {} invalid JPEG header ({:02x?})",
                obj_num,
                &data[..data.len().min(8)]
            );
        }
        stats.jpeg_verified += 1;
    }
    Ok(())
}

fn parse_classic_xref_chain(pdf: &[u8]) -> Result<Option<ParsedClassicXref>> {
    let sx_offset = match find_last_startxref(pdf) {
        Some(off) => off,
        None => return Ok(None),
    };
    if sx_offset >= pdf.len() {
        return Ok(None);
    }

    let mut p = sx_offset;
    while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
        p += 1;
    }
    if !pdf[p..].starts_with(b"xref") {
        return Ok(None);
    }

    let mut entries: BTreeMap<u32, XrefEntry> = BTreeMap::new();
    let mut newest_trailer: Option<Vec<u8>> = None;
    let mut visited = Vec::new();
    let mut cur_off = Some(sx_offset);

    while let Some(off) = cur_off {
        if visited.contains(&off) || off >= pdf.len() {
            break;
        }
        visited.push(off);

        let mut pos = off;
        while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
            pos += 1;
        }
        if !pdf[pos..].starts_with(b"xref") {
            break;
        }
        pos += 4;

        loop {
            while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                pos += 1;
            }
            if pos >= pdf.len() || pdf[pos..].starts_with(b"trailer") {
                break;
            }
            let (first_obj, next_pos) = match parse_uint(&pdf[pos..]) {
                Some(v) => v,
                None => break,
            };
            pos += next_pos;
            while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                pos += 1;
            }
            let (count, next_pos2) = match parse_uint(&pdf[pos..]) {
                Some(v) => v,
                None => break,
            };
            pos += next_pos2;

            for i in 0..count {
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                let (obj_off, l1) = match parse_uint(&pdf[pos..]) {
                    Some(v) => v,
                    None => break,
                };
                pos += l1;
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                let (gen_num, l2) = match parse_uint(&pdf[pos..]) {
                    Some(v) => v,
                    None => break,
                };
                pos += l2;
                while pos < pdf.len() && is_pdf_whitespace(pdf[pos]) {
                    pos += 1;
                }
                if pos >= pdf.len() {
                    break;
                }
                let kind = pdf[pos];
                pos += 1;
                let obj_num = (first_obj + i) as u32;
                if kind == b'n' && obj_off > 0 && obj_off < pdf.len() {
                    entries.entry(obj_num).or_insert(XrefEntry {
                        offset: obj_off,
                        generation: gen_num as u16,
                    });
                }
            }
        }

        cur_off = None;
        if let Some(tr_rel) = find_subslice(&pdf[pos..], b"trailer") {
            let tr_pos = pos + tr_rel + 7;
            if let Some(dict) = extract_balanced_dict(&pdf[tr_pos..]) {
                if let Some(prev) = extract_int_value(&dict, b"/Prev") {
                    cur_off = Some(prev);
                }
                if newest_trailer.is_none() {
                    newest_trailer = Some(dict);
                }
            }
        }
    }

    match newest_trailer {
        Some(trailer_dict) if !entries.is_empty() => Ok(Some(ParsedClassicXref {
            entries,
            trailer_dict,
        })),
        _ => Ok(None),
    }
}

fn find_last_startxref(pdf: &[u8]) -> Option<usize> {
    let search_start = pdf.len().saturating_sub(2048);
    let tail = &pdf[search_start..];
    let mut last = None;
    let mut pos = 0;
    while let Some(rel) = find_subslice(&tail[pos..], b"startxref") {
        last = Some(pos + rel + 9);
        pos += rel + 9;
    }
    let idx = last?;
    let mut p = idx;
    while p < tail.len() && is_pdf_whitespace(tail[p]) {
        p += 1;
    }
    parse_uint(&tail[p..]).map(|(v, _)| v)
}

fn scan_indirect_objects(pdf: &[u8]) -> BTreeMap<u32, XrefEntry> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < pdf.len() {
        let at_boundary = i == 0 || is_pdf_whitespace(pdf[i - 1]);
        if at_boundary && pdf[i].is_ascii_digit() {
            if let Some((num, l1)) = parse_uint(&pdf[i..]) {
                let mut p = i + l1;
                if p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                    while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                        p += 1;
                    }
                    if let Some((gen_num, l2)) = parse_uint(&pdf[p..]) {
                        p += l2;
                        if p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                            while p < pdf.len() && is_pdf_whitespace(pdf[p]) {
                                p += 1;
                            }
                            if pdf[p..].starts_with(b"obj")
                                && (p + 3 >= pdf.len()
                                    || is_pdf_whitespace(pdf[p + 3])
                                    || is_pdf_delimiter(pdf[p + 3]))
                            {
                                map.insert(
                                    num as u32,
                                    XrefEntry {
                                        offset: i,
                                        generation: gen_num as u16,
                                    },
                                );
                                i = p + 3;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    map
}

fn build_object_ranges(pdf: &[u8], entries: &BTreeMap<u32, XrefEntry>) -> Vec<(u32, usize, usize)> {
    let mut sorted: Vec<(u32, usize)> = entries.iter().map(|(&n, e)| (n, e.offset)).collect();
    sorted.sort_by_key(|&(_, off)| off);

    let mut ranges = Vec::with_capacity(sorted.len());
    for i in 0..sorted.len() {
        let (num, start) = sorted[i];
        let end = if i + 1 < sorted.len() {
            sorted[i + 1].1
        } else {
            pdf.len()
        };
        if start < end {
            ranges.push((num, start, end));
        }
    }
    ranges
}

fn trim_to_endobj(slice: &[u8]) -> &[u8] {
    if let Some(pos) = find_subslice(slice, b"endobj") {
        let mut end = pos + 6;
        while end < slice.len() && (slice[end] == b'\r' || slice[end] == b'\n') {
            end += 1;
        }
        &slice[..end]
    } else {
        slice
    }
}

pub(crate) fn find_stream_keyword(obj: &[u8]) -> Option<usize> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&obj[search..], b"stream") {
        let pos = search + rel;
        let before_ok = pos == 0 || is_pdf_whitespace(obj[pos - 1]) || obj[pos - 1] == b'>';
        let after = pos + 6;
        let after_ok = after < obj.len() && (obj[after] == b'\r' || obj[after] == b'\n');
        let not_endstream = pos < 3 || &obj[pos - 3..pos] != b"end";
        if before_ok && after_ok && not_endstream {
            return Some(pos);
        }
        search = pos + 6;
    }
    None
}

fn skip_stream_eol(obj: &[u8], pos: usize) -> usize {
    if pos + 1 < obj.len() && obj[pos] == b'\r' && obj[pos + 1] == b'\n' {
        pos + 2
    } else if pos < obj.len() && (obj[pos] == b'\n' || obj[pos] == b'\r') {
        pos + 1
    } else {
        pos
    }
}

fn resolve_stream_length(
    pdf: &[u8],
    dict: &[u8],
    obj: &[u8],
    data_start: usize,
    entries: &BTreeMap<u32, XrefEntry>,
) -> Result<usize> {
    if let Some(pos) = find_key_value(dict, b"/Length") {
        let rest = &dict[pos..];
        if let Some((n1, l1)) = parse_uint(rest) {
            let mut p = l1;
            while p < rest.len() && is_pdf_whitespace(rest[p]) {
                p += 1;
            }
            if let Some((_gen, l2)) = parse_uint(&rest[p..]) {
                let mut p2 = p + l2;
                while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
                    p2 += 1;
                }
                if p2 < rest.len() && rest[p2] == b'R' {
                    if let Some(ent) = entries.get(&(n1 as u32)) {
                        let lo = ent.offset;
                        let le = (lo + 128).min(pdf.len());
                        let len_obj = &pdf[lo..le];
                        if let Some(obj_kw) = find_subslice(len_obj, b"obj") {
                            let mut q = obj_kw + 3;
                            while q < len_obj.len() && is_pdf_whitespace(len_obj[q]) {
                                q += 1;
                            }
                            if let Some((val, _)) = parse_uint(&len_obj[q..]) {
                                return Ok(val);
                            }
                        }
                    }
                }
            }
            return Ok(n1);
        }
    }

    let rel_end = find_subslice(&obj[data_start..], b"endstream")
        .context("Failed to resolve /Length or find endstream")?;
    let mut len = rel_end;
    if len >= 2 && &obj[data_start + len - 2..data_start + len] == b"\r\n" {
        len -= 2;
    } else if len >= 1
        && (obj[data_start + len - 1] == b'\n' || obj[data_start + len - 1] == b'\r')
    {
        len -= 1;
    }
    Ok(len)
}

fn detect_encrypt_filter(
    pdf: &[u8],
    trailer_dict: &[u8],
    entries: &BTreeMap<u32, XrefEntry>,
) -> Option<String> {
    let val_pos = find_key_value(trailer_dict, b"/Encrypt")?;
    let rest = &trailer_dict[val_pos..];
    if rest.starts_with(b"<<") {
        let dict = extract_balanced_dict(rest)?;
        return Some(extract_name_value(&dict, b"/Filter").unwrap_or_else(|| "Unknown".to_string()));
    }
    if let Some((obj_num, _)) = parse_uint(rest) {
        if let Some(ent) = entries.get(&(obj_num as u32)) {
            let end = (ent.offset + 1024).min(pdf.len());
            let slice = trim_to_endobj(&pdf[ent.offset..end]);
            return Some(
                extract_name_value(slice, b"/Filter").unwrap_or_else(|| "Unknown".to_string()),
            );
        }
        return Some("Unknown".to_string());
    }
    None
}

fn detect_encrypt_filter_global(pdf: &[u8]) -> Option<String> {
    if find_subslice(pdf, b"/Filter /SECURITY_CEB").is_some()
        || find_subslice(pdf, b"/Filter/SECURITY_CEB").is_some()
    {
        return Some("SECURITY_CEB".to_string());
    }
    if find_subslice(pdf, b"/EBX_FOUNDER").is_some() {
        return Some("EBX_FOUNDER".to_string());
    }
    if find_subslice(pdf, b"/Encrypt").is_some() {
        return Some("Unknown".to_string());
    }
    None
}

pub(crate) fn extract_indirect_ref(buf: &[u8], key: &[u8]) -> Option<u32> {
    let val_pos = find_key_value(buf, key)?;
    let rest = &buf[val_pos..];
    let (obj_num, l1) = parse_uint(rest)?;
    let mut p = l1;
    while p < rest.len() && is_pdf_whitespace(rest[p]) {
        p += 1;
    }
    let (_gen, l2) = parse_uint(&rest[p..])?;
    let mut p2 = p + l2;
    while p2 < rest.len() && is_pdf_whitespace(rest[p2]) {
        p2 += 1;
    }
    if p2 < rest.len() && rest[p2] == b'R' {
        Some(obj_num as u32)
    } else {
        None
    }
}

fn clean_trailer_dict(trailer_dict: &[u8], new_size: u32) -> Vec<u8> {
    let mut out = trailer_dict.to_vec();
    out = remove_dict_entry(&out, b"/Encrypt");
    out = remove_dict_entry(&out, b"/Prev");
    out = remove_dict_entry(&out, b"/XRefStm");
    out = replace_int_entry(&out, b"/Size", new_size as usize);
    out
}

fn blank_encrypt_in_place(dict: &mut [u8]) {
    if let Some((start, end)) = find_dict_entry_span(dict, b"/Encrypt") {
        for b in &mut dict[start..end] {
            *b = b' ';
        }
    }
}

fn remove_dict_entry(dict: &[u8], key: &[u8]) -> Vec<u8> {
    if let Some((start, end)) = find_dict_entry_span(dict, key) {
        let mut out = Vec::with_capacity(dict.len());
        out.extend_from_slice(&dict[..start]);
        out.extend_from_slice(&dict[end..]);
        out
    } else {
        dict.to_vec()
    }
}

fn replace_int_entry(dict: &[u8], key: &[u8], new_val: usize) -> Vec<u8> {
    if let Some((start, end)) = find_dict_entry_span(dict, key) {
        let mut out = Vec::with_capacity(dict.len() + 16);
        out.extend_from_slice(&dict[..start]);
        out.extend_from_slice(key);
        out.push(b' ');
        out.extend_from_slice(new_val.to_string().as_bytes());
        out.extend_from_slice(&dict[end..]);
        out
    } else {
        dict.to_vec()
    }
}

fn find_dict_entry_span(dict: &[u8], key: &[u8]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&dict[search..], key) {
        let kstart = search + rel;
        let kend = kstart + key.len();
        if kend < dict.len()
            && !is_pdf_whitespace(dict[kend])
            && !is_pdf_delimiter(dict[kend])
        {
            search = kend;
            continue;
        }
        let mut p = kend;
        while p < dict.len() && is_pdf_whitespace(dict[p]) {
            p += 1;
        }
        if p >= dict.len() {
            return Some((kstart, p));
        }
        let val_end = if dict[p..].starts_with(b"<<") {
            let mut depth = 0usize;
            let mut q = p;
            while q + 1 < dict.len() {
                if dict[q] == b'<' && dict[q + 1] == b'<' {
                    depth += 1;
                    q += 2;
                } else if dict[q] == b'>' && dict[q + 1] == b'>' {
                    depth -= 1;
                    q += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    q += 1;
                }
            }
            q
        } else if let Some((_, l1)) = parse_uint(&dict[p..]) {
            let mut q = p + l1;
            let save = q;
            while q < dict.len() && is_pdf_whitespace(dict[q]) {
                q += 1;
            }
            if let Some((_, l2)) = parse_uint(&dict[q..]) {
                let mut q2 = q + l2;
                while q2 < dict.len() && is_pdf_whitespace(dict[q2]) {
                    q2 += 1;
                }
                if q2 < dict.len() && dict[q2] == b'R' {
                    q2 + 1
                } else {
                    save
                }
            } else {
                save
            }
        } else {
            let mut q = p;
            while q < dict.len() && !is_pdf_whitespace(dict[q]) && !is_pdf_delimiter(dict[q]) {
                q += 1;
            }
            q
        };
        return Some((kstart, val_end));
    }
    None
}

fn is_page_object(obj: &[u8]) -> bool {
    contains_token_pair(obj, b"/Type", b"/Page")
}

pub(crate) fn contains_token_pair(buf: &[u8], key: &[u8], val: &[u8]) -> bool {
    if let Some(pos) = find_key_value(buf, key) {
        if buf[pos..].starts_with(val) {
            let end = pos + val.len();
            return end >= buf.len() || is_pdf_whitespace(buf[end]) || is_pdf_delimiter(buf[end]);
        }
    }
    false
}

fn collect_font_names(obj: &[u8], out: &mut Vec<String>) {
    if let Some(pos) = find_key_value(obj, b"/BaseFont") {
        if pos < obj.len() && obj[pos] == b'/' {
            let start = pos + 1;
            let mut end = start;
            while end < obj.len() && !is_pdf_whitespace(obj[end]) && !is_pdf_delimiter(obj[end]) {
                end += 1;
            }
            if end > start {
                out.push(display_font_name(&obj[start..end]));
            }
        }
    }
}

pub(crate) fn find_key_value(buf: &[u8], key: &[u8]) -> Option<usize> {
    let mut search = 0;
    while let Some(rel) = find_subslice(&buf[search..], key) {
        let pos = search + rel + key.len();
        if pos < buf.len() && !is_pdf_whitespace(buf[pos]) && !is_pdf_delimiter(buf[pos]) {
            search = pos;
            continue;
        }
        let mut p = pos;
        while p < buf.len() && is_pdf_whitespace(buf[p]) {
            p += 1;
        }
        return Some(p);
    }
    None
}

fn extract_int_value(buf: &[u8], key: &[u8]) -> Option<usize> {
    let pos = find_key_value(buf, key)?;
    parse_uint(&buf[pos..]).map(|(v, _)| v)
}

pub(crate) fn extract_name_value(buf: &[u8], key: &[u8]) -> Option<String> {
    let pos = find_key_value(buf, key)?;
    if pos >= buf.len() || buf[pos] != b'/' {
        return None;
    }
    let start = pos + 1;
    let mut end = start;
    while end < buf.len() && !is_pdf_whitespace(buf[end]) && !is_pdf_delimiter(buf[end]) {
        end += 1;
    }
    Some(String::from_utf8_lossy(&buf[start..end]).into_owned())
}

pub(crate) fn extract_balanced_dict(buf: &[u8]) -> Option<Vec<u8>> {
    let start = find_subslice(buf, b"<<")?;
    let mut depth = 0usize;
    let mut i = start;
    while i + 1 < buf.len() {
        if buf[i] == b'<' && buf[i + 1] == b'<' {
            depth += 1;
            i += 2;
        } else if buf[i] == b'>' && buf[i + 1] == b'>' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(buf[start..i].to_vec());
            }
        } else {
            i += 1;
        }
    }
    None
}

pub(crate) fn parse_uint(buf: &[u8]) -> Option<(usize, usize)> {
    let mut val = 0usize;
    let mut len = 0usize;
    while len < buf.len() && buf[len].is_ascii_digit() {
        val = val.checked_mul(10)?.checked_add((buf[len] - b'0') as usize)?;
        len += 1;
    }
    if len == 0 { None } else { Some((val, len)) }
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode Founder private `EU-*` 2-byte Latin/digit font codes into ASCII bytes.
/// Verified against real CEB 3.00 documents (`EU-BZ`):
/// - `0xD4 0xA0..=0xFE` -> `lo - 0x80` (`0xD4B0..=0xD4B9` -> `'0'..='9'`, `0xD4AD` -> `'-'`)
/// - `0xD2 0xA1` -> `' '`
/// - `0xDB 0xB1` -> `'.'`
pub(crate) fn decode_founder_eu_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b >= 0x80 && i + 1 < bytes.len() {
            let lo = bytes[i + 1];
            if b == 0xD4 && (0xA0..=0xFE).contains(&lo) {
                out.push(lo - 0x80);
            } else if b == 0xD2 && lo == 0xA1 {
                out.push(b' ');
            } else if b == 0xDB && lo == 0xB1 {
                out.push(b'.');
            } else {
                out.push(b);
                out.push(lo);
            }
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

fn rewrite_founder_eu_fonts(objects: &mut BTreeMap<u32, (u16, Vec<u8>)>, page_obj_nums: &[u32]) {
    // 1. Identify unembedded Type0 fonts whose /BaseFont starts with "EU-".
    let mut eu_fonts: HashMap<u32, &'static str> = HashMap::new();
    for (&oid, (_, obytes)) in objects.iter() {
        if !contains_token_pair(obytes, b"/Type", b"/Font")
            || !contains_token_pair(obytes, b"/Subtype", b"/Type0")
        {
            continue;
        }
        let Some(base_font) = extract_name_value(obytes, b"/BaseFont") else {
            continue;
        };
        if !base_font.starts_with("EU-") {
            continue;
        }
        // Check descendant font has no embedded FontFile/FontFile2/FontFile3.
        let has_embedded = if let Some(dpos) = find_key_value(obytes, b"/DescendantFonts") {
            let desc_id = if obytes[dpos..].starts_with(b"[") {
                find_subslice(&obytes[dpos..], b"]")
                    .and_then(|rel| parse_indirect_ref_list(&obytes[dpos + 1..dpos + rel]).into_iter().next())
            } else {
                extract_indirect_ref(obytes, b"/DescendantFonts")
            };
            desc_id
                .and_then(|id| objects.get(&id))
                .map(|(_, db)| {
                    if let Some(fd_id) = extract_indirect_ref(db, b"/FontDescriptor") {
                        objects.get(&fd_id).is_some_and(|(_, fd)| {
                            find_subslice(fd, b"/FontFile").is_some()
                        })
                    } else {
                        false
                    }
                })
                .unwrap_or(false)
        } else {
            false
        };
        if !has_embedded {
            let replacement = if base_font.starts_with("EU-H") {
                "Helvetica"
            } else {
                "Times-Roman"
            };
            eu_fonts.insert(oid, replacement);
        }
    }

    if eu_fonts.is_empty() {
        return;
    }

    // 2. Rewrite each page's content stream(s) only for its active EU-* font resource names.
    let mut visited_streams: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for &page_id in page_obj_nums {
        let Some((_, page_bytes)) = objects.get(&page_id) else {
            continue;
        };
        let res_bytes = if let Some(res_id) = extract_indirect_ref(page_bytes, b"/Resources") {
            objects.get(&res_id).map(|(_, b)| b.clone())
        } else {
            Some(page_bytes.clone())
        };
        let Some(res_bytes) = res_bytes else {
            continue;
        };
        let font_dict = if let Some(fpos) = find_key_value(&res_bytes, b"/Font") {
            if res_bytes[fpos..].starts_with(b"<<") {
                extract_balanced_dict(&res_bytes[fpos..])
            } else {
                extract_indirect_ref(&res_bytes, b"/Font")
                    .and_then(|id| objects.get(&id).map(|(_, b)| b.clone()))
            }
        } else {
            None
        };
        let Some(font_dict) = font_dict else {
            continue;
        };

        let mut eu_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (name, ref_id) in parse_name_ref_pairs_pdf(&font_dict) {
            if eu_fonts.contains_key(&ref_id) {
                eu_names.insert(name);
            }
        }
        if eu_names.is_empty() {
            continue;
        }

        let content_ids = if let Some(cpos) = find_key_value(page_bytes, b"/Contents") {
            if page_bytes[cpos..].starts_with(b"[") {
                find_subslice(&page_bytes[cpos..], b"]")
                    .map(|rel| parse_indirect_ref_list(&page_bytes[cpos + 1..cpos + rel]))
                    .unwrap_or_default()
            } else {
                extract_indirect_ref(page_bytes, b"/Contents")
                    .into_iter()
                    .collect()
            }
        } else {
            Vec::new()
        };

        for cid in content_ids {
            if !visited_streams.insert(cid) {
                continue;
            }
            let (dict_copy, raw_copy, is_flate) = {
                let Some((_, sbytes)) = objects.get(&cid) else {
                    continue;
                };
                let Some((dict, raw)) = extract_object_stream(sbytes, objects) else {
                    continue;
                };
                (
                    dict.to_vec(),
                    raw.to_vec(),
                    find_subslice(dict, b"/FlateDecode").is_some(),
                )
            };
            let decoded = if is_flate {
                let mut dec = ZlibDecoder::new(raw_copy.as_slice());
                let mut buf = Vec::new();
                if dec.read_to_end(&mut buf).is_err() {
                    continue;
                }
                buf
            } else {
                raw_copy
            };

            let Some(rewritten) = rewrite_eu_content_stream(&decoded, &eu_names) else {
                continue;
            };

            let final_bytes = if is_flate {
                match zlib_compress(&rewritten) {
                    Ok(z) => z,
                    Err(_) => continue,
                }
            } else {
                rewritten
            };

            // Extract dictionary part starting at "<<" and update /Length cleanly.
            let dict_body = extract_balanced_dict(&dict_copy).unwrap_or(dict_copy);
            let new_dict = replace_int_entry(&dict_body, b"/Length", final_bytes.len());
            let new_dict_str = String::from_utf8_lossy(&new_dict).into_owned();
            let rebuilt = build_stream_object(cid, &new_dict_str, &final_bytes);
            if let Some((gen_num, slot)) = objects.get_mut(&cid) {
                *gen_num = 0;
                *slot = rebuilt;
            }
        }
    }

    // 3. Rewrite the identified unembedded EU-* Type0 font objects to standard Type1 WinAnsi fonts.
    for (oid, target_base) in eu_fonts {
        if let Some((gen_num, slot)) = objects.get_mut(&oid) {
            let new_obj = format!(
                "{} {} obj\n<< /Type /Font /Subtype /Type1 /BaseFont /{} /Encoding /WinAnsiEncoding >>\nendobj\n",
                oid, gen_num, target_base
            );
            *slot = new_obj.into_bytes();
        }
    }
}

fn parse_name_ref_pairs_pdf(dict: &[u8]) -> Vec<(String, u32)> {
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

/// Rewrite string operands belonging to active `eu_names` fonts inside a PDF content stream.
/// Returns `Some(rewritten)` only when at least one byte actually changed.
fn rewrite_eu_content_stream(
    src: &[u8],
    eu_names: &std::collections::HashSet<String>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len());
    let mut changed = false;
    let mut active_eu = false;
    let mut last_name: Option<String> = None;
    let mut i = 0;

    while i < src.len() {
        let b = src[i];
        if is_pdf_whitespace(b) {
            out.push(b);
            i += 1;
            continue;
        }
        match b {
            b'%' => {
                let s = i;
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
                out.extend_from_slice(&src[s..i]);
            }
            b'(' => {
                let (decoded, next) = read_pdf_literal_string_bytes(src, i);
                if active_eu {
                    let trans = decode_founder_eu_bytes(&decoded);
                    if trans != decoded {
                        changed = true;
                        write_escaped_pdf_literal(&mut out, &trans);
                    } else {
                        out.extend_from_slice(&src[i..next]);
                    }
                } else {
                    out.extend_from_slice(&src[i..next]);
                }
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                out.extend_from_slice(b"<<");
                i += 2;
            }
            b'<' => {
                let (decoded, next) = read_pdf_hex_string_bytes(src, i);
                if active_eu {
                    let trans = decode_founder_eu_bytes(&decoded);
                    if trans != decoded {
                        changed = true;
                        write_escaped_pdf_literal(&mut out, &trans);
                    } else {
                        out.extend_from_slice(&src[i..next]);
                    }
                } else {
                    out.extend_from_slice(&src[i..next]);
                }
                i = next;
            }
            b'/' => {
                let s = i;
                i += 1;
                let nstart = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                last_name = Some(String::from_utf8_lossy(&src[nstart..i]).into_owned());
                out.extend_from_slice(&src[s..i]);
            }
            b'[' | b']' | b'>' => {
                out.push(b);
                i += 1;
            }
            _ => {
                let s = i;
                while i < src.len() && !is_pdf_whitespace(src[i]) && !is_pdf_delimiter(src[i]) {
                    i += 1;
                }
                if i == s {
                    out.push(src[i]);
                    i += 1;
                    continue;
                }
                let word = &src[s..i];
                if word == b"Tf" {
                    active_eu = last_name
                        .as_deref()
                        .is_some_and(|n| eu_names.contains(n));
                }
                out.extend_from_slice(word);
            }
        }
    }

    if changed { Some(out) } else { None }
}

fn read_pdf_literal_string_bytes(src: &[u8], start: usize) -> (Vec<u8>, usize) {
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

fn read_pdf_hex_string_bytes(src: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut hex = Vec::new();
    let mut i = start + 1;
    while i < src.len() && src[i] != b'>' {
        if src[i].is_ascii_hexdigit() {
            hex.push(src[i]);
        }
        i += 1;
    }
    if i < src.len() && src[i] == b'>' {
        i += 1;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    };
    let mut out = Vec::with_capacity((hex.len() + 1) / 2);
    let mut j = 0;
    while j < hex.len() {
        let hi = nibble(hex[j]);
        let lo = if j + 1 < hex.len() { nibble(hex[j + 1]) } else { 0 };
        out.push((hi << 4) | lo);
        j += 2;
    }
    (out, i)
}

fn verify_security_ceb_password(enc_dict: &[u8], password: Option<&str>) -> Result<()> {
    let u_val = extract_pdf_string_value(enc_dict, b"/U")
        .map(|b| trim_trailing_nul(&b))
        .unwrap_or_default();
    let o_val = extract_pdf_string_value(enc_dict, b"/O")
        .map(|b| trim_trailing_nul(&b))
        .unwrap_or_default();

    if u_val.is_empty() && o_val.is_empty() {
        return Ok(());
    }

    let Some(pwd) = password.filter(|s| !s.is_empty()) else {
        return Err(crate::PasswordError::Required(
            "该 CEB 文件受口令保护（SECURITY_CEB），请通过 -p/--password 或界面口令框提供打开口令"
                .to_string(),
        )
        .into());
    };

    let mut cands = vec![pwd.as_bytes().to_vec()];
    if !pwd.is_ascii() {
        let gbk_b = GBK.encode(pwd).0.into_owned();
        if gbk_b != pwd.as_bytes() {
            cands.push(gbk_b);
        }
    }

    for cand in cands {
        let hashed = security_ceb_password_hash(&cand);
        let hb = hashed.as_bytes();
        if (!u_val.is_empty() && u_val == hb) || (!o_val.is_empty() && o_val == hb) {
            return Ok(());
        }
    }

    Err(crate::PasswordError::Incorrect(
        "口令错误：无法解锁该 SECURITY_CEB 文档".to_string(),
    )
    .into())
}

fn trim_trailing_nul(bytes: &[u8]) -> Vec<u8> {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == 0 || is_pdf_whitespace(bytes[end - 1])) {
        end -= 1;
    }
    bytes[..end].to_vec()
}

fn parse_signed_int(buf: &[u8]) -> Option<(i32, usize)> {
    let mut p = 0;
    let neg = if buf.get(p) == Some(&b'-') {
        p += 1;
        true
    } else if buf.get(p) == Some(&b'+') {
        p += 1;
        false
    } else {
        false
    };
    let (mag, consumed) = parse_uint(&buf[p..])?;
    let val = if neg {
        -(mag as i64)
    } else {
        mag as i64
    };
    Some((val as i32, p + consumed))
}

fn extract_signed_int_value(buf: &[u8], key: &[u8]) -> Option<i32> {
    let pos = find_key_value(buf, key)?;
    parse_signed_int(&buf[pos..]).map(|(v, _)| v)
}

fn extract_bool_value(buf: &[u8], key: &[u8]) -> Option<bool> {
    let pos = find_key_value(buf, key)?;
    if buf[pos..].starts_with(b"true") {
        Some(true)
    } else if buf[pos..].starts_with(b"false") {
        Some(false)
    } else {
        None
    }
}

fn extract_pdf_string_value(buf: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let pos = find_key_value(buf, key)?;
    match buf.get(pos)? {
        b'(' => Some(read_pdf_literal_string_bytes(buf, pos).0),
        b'<' if buf.get(pos + 1) != Some(&b'<') => Some(read_pdf_hex_string_bytes(buf, pos).0),
        _ => None,
    }
}

fn extract_trailer_id0(trailer_dict: &[u8]) -> Option<Vec<u8>> {
    let pos = find_key_value(trailer_dict, b"/ID")?;
    if trailer_dict.get(pos) != Some(&b'[') {
        return None;
    }
    let mut p = pos + 1;
    while p < trailer_dict.len() && is_pdf_whitespace(trailer_dict[p]) {
        p += 1;
    }
    match trailer_dict.get(p)? {
        b'(' => Some(read_pdf_literal_string_bytes(trailer_dict, p).0),
        b'<' if trailer_dict.get(p + 1) != Some(&b'<') => {
            Some(read_pdf_hex_string_bytes(trailer_dict, p).0)
        }
        _ => None,
    }
}

fn resolve_v4_cipher(enc_dict: &[u8], filter_name: Option<&str>) -> PdfCipherKind {
    match filter_name {
        None | Some("Identity") => PdfCipherKind::Identity,
        Some(cf_name) => {
            let cf_dict = find_key_value(enc_dict, b"/CF")
                .and_then(|p| extract_balanced_dict(&enc_dict[p..]));
            let target_key = format!("/{cf_name}");
            let sub_dict = cf_dict
                .as_ref()
                .and_then(|d| find_key_value(d, target_key.as_bytes()).map(|p| (d, p)))
                .and_then(|(d, p)| extract_balanced_dict(&d[p..]));
            match sub_dict
                .as_deref()
                .and_then(|d| extract_name_value(d, b"/CFM"))
                .as_deref()
            {
                Some("AESV2") => PdfCipherKind::Aes128,
                Some("AESV3") => PdfCipherKind::Aes256,
                Some("V2") => PdfCipherKind::Rc4,
                Some("None") => PdfCipherKind::Identity,
                _ => PdfCipherKind::Rc4,
            }
        }
    }
}

fn parse_standard_encrypt_dict(enc_dict: &[u8], id0: Vec<u8>) -> Result<StandardEncryptDict> {
    let v = extract_int_value(enc_dict, b"/V").unwrap_or(0) as u32;
    let r = extract_int_value(enc_dict, b"/R").unwrap_or(2) as u32;
    let key_bits = extract_int_value(enc_dict, b"/Length")
        .unwrap_or(if v == 5 { 256 } else if v == 1 { 40 } else { 128 });
    let p = extract_signed_int_value(enc_dict, b"/P").unwrap_or(0);
    let o = extract_pdf_string_value(enc_dict, b"/O")
        .context("Missing /O in PDF /Encrypt dictionary")?;
    let u = extract_pdf_string_value(enc_dict, b"/U")
        .context("Missing /U in PDF /Encrypt dictionary")?;
    let oe = extract_pdf_string_value(enc_dict, b"/OE");
    let ue = extract_pdf_string_value(enc_dict, b"/UE");
    let encrypt_metadata = extract_bool_value(enc_dict, b"/EncryptMetadata").unwrap_or(true);

    let (stm_cipher, str_cipher) = match v {
        1 | 2 => (PdfCipherKind::Rc4, PdfCipherKind::Rc4),
        4 => {
            let stmf = extract_name_value(enc_dict, b"/StmF");
            let strf = extract_name_value(enc_dict, b"/StrF");
            (
                resolve_v4_cipher(enc_dict, stmf.as_deref()),
                resolve_v4_cipher(enc_dict, strf.as_deref()),
            )
        }
        5 => (PdfCipherKind::Aes256, PdfCipherKind::Aes256),
        other => bail!("Unsupported PDF Standard encryption /V {}", other),
    };

    Ok(StandardEncryptDict {
        v,
        r,
        key_bits,
        p,
        o,
        u,
        oe,
        ue,
        id0,
        stm_cipher,
        str_cipher,
        encrypt_metadata,
    })
}

/// Decrypt all literal `(...)` and hex `<...>` PDF strings inside a non-stream object slice,
/// re-emitting them as `<HEX>`. Leaves `<< >>`, names, numbers, and comments intact.
fn decrypt_strings_in_pdf_slice(
    src: &[u8],
    obj_num: u32,
    gen_num: u16,
    handler: &StandardSecurityHandler,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len() + 16);
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        match b {
            b'%' => {
                let s = i;
                while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
                out.extend_from_slice(&src[s..i]);
            }
            b'(' => {
                let (raw, next) = read_pdf_literal_string_bytes(src, i);
                let dec = handler.decrypt_string(obj_num, gen_num, &raw)?;
                write_pdf_hex_string(&mut out, &dec);
                i = next;
            }
            b'<' if i + 1 < src.len() && src[i + 1] == b'<' => {
                out.extend_from_slice(b"<<");
                i += 2;
            }
            b'>' if i + 1 < src.len() && src[i + 1] == b'>' => {
                out.extend_from_slice(b">>");
                i += 2;
            }
            b'<' => {
                let (raw, next) = read_pdf_hex_string_bytes(src, i);
                let dec = handler.decrypt_string(obj_num, gen_num, &raw)?;
                write_pdf_hex_string(&mut out, &dec);
                i = next;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn write_pdf_hex_string(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(b'<');
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0F) as usize]);
    }
    out.push(b'>');
}

fn write_escaped_pdf_literal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'(');
    for &b in bytes {
        match b {
            b'(' => out.extend_from_slice(b"\\("),
            b')' => out.extend_from_slice(b"\\)"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\n' => out.extend_from_slice(b"\\n"),
            other => out.push(other),
        }
    }
    out.push(b')');
}

#[cfg(test)]
mod stamp_tests {
    use super::*;
    use crate::stamp::StampRect;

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
        push_obj(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 595 842] >>");
        push_obj(3, b"<< /Type /Page /Parent 2 0 R /Resources << >> /Contents 4 0 R >>");
        let content = b"10 0 0 10 0 0 cm\n";
        let stream_obj = format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            content.len(),
            std::str::from_utf8(content).unwrap()
        );
        push_obj(4, stream_obj.as_bytes());

        let xref_off = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for (_, off) in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n", offsets.len() + 1)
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
            rgba: vec![255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255],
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
        let mut dec = ZlibDecoder::new(suffix_raw);
        let mut suffix_txt = String::new();
        dec.read_to_string(&mut suffix_txt).unwrap();
        assert!(
            suffix_txt.starts_with("Q\nq\n119.000 0 0 119.000 100.000 523.000 cm\n/CebSeal0 Do\nQ\n"),
            "unexpected suffix draw ops: {suffix_txt:?}"
        );
    }
}
