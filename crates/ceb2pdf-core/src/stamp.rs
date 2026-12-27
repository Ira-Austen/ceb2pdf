use std::io::Write;

use anyhow::{Result, bail};
use encoding_rs::GBK;
use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::ceb::CebFile;

/// Known Founder Apabi electronic seal plugin section sub-ID (`ac a0 15 84 09 00 00 00`).
pub const STAMP_PLUGIN_SUB_ID: [u8; 8] = [0xac, 0xa0, 0x15, 0x84, 0x09, 0x00, 0x00, 0x00];

#[derive(Debug, Clone, Copy)]
pub struct StampRect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

#[derive(Debug, Clone)]
pub struct SealStamp {
    /// 1-based page number on which this stamp is placed.
    pub page: u32,
    /// Placement rectangle in top-down PDF point coordinates.
    pub rect: StampRect,
    /// Optional signer / seal name (e.g. "周乃翔").
    pub signer: Option<String>,
    /// Optional seal UUIDs / metadata strings.
    pub seal_id: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Raw RGBA8 pixels (top-down), white background made transparent for 1-bpp monochrome seals.
    pub rgba: Vec<u8>,
}

impl SealStamp {
    /// Split RGBA8 into separate RGB8 and Alpha8 buffers for PDF Image XObject + `/SMask`.
    pub fn split_rgb_alpha(&self) -> (Vec<u8>, Vec<u8>) {
        let px_count = (self.width as usize) * (self.height as usize);
        let mut rgb = Vec::with_capacity(px_count * 3);
        let mut alpha = Vec::with_capacity(px_count);
        for chunk in self.rgba.chunks_exact(4) {
            rgb.extend_from_slice(&chunk[0..3]);
            alpha.push(chunk[3]);
        }
        (rgb, alpha)
    }

    /// Encode this RGBA8 seal as a standard PNG (for DOCX embedding & export).
    pub fn to_png_bytes(&self) -> Result<Vec<u8>> {
        encode_rgba_png(self.width, self.height, &self.rgba)
    }
}

/// Extract all electronic seals / stamps from Section 255 plugin blocks.
pub fn extract_stamps(ceb: &CebFile<'_>) -> Vec<SealStamp> {
    let mut stamps = Vec::new();
    for (sec, data) in ceb.plugin_sections() {
        if sec.sub_id == STAMP_PLUGIN_SUB_ID {
            if let Ok(mut found) = parse_founder_stamp_section(data) {
                stamps.append(&mut found);
            }
        } else if let Ok(mut found) = parse_founder_stamp_section(data) {
            stamps.append(&mut found);
        }
    }
    stamps
}

/// Parse Founder StampServer plugin section (Section 255).
///
/// Each stamp is stored in a consecutive framed block:
/// - `0x00..0x04`: version (`u32 LE`, e.g. 2)
/// - `0x04..0x08`: block_id (`u32 LE`, e.g. 0xf200, 0xf201, ...)
/// - `0x08..0x0C`: stamp_count (`u32 LE`, total seals in section)
/// - `0x0C..0x10`: rec_len (`u32 LE`, length of the following record payload)
/// - `0x10..0x10+rec_len`: single stamp record:
///   - `0x06..0x0A`: page_number (`u32 LE`, 1-based)
///   - `0x12..0x32`: placement rect **`[left, right, top, bottom]`** (`4 x f64 LE`, top-down PDF pt)
///   - `0x32..0x36`: tlv_count (`u32 LE`)
///   - `0x36..`: TLV entries (`tag: u8, len: u32 LE, val: [u8; len]`):
///     - `0x02`: BMP image payload
///     - `0x03`: primary UUID
///     - `0x09`: signer name (GBK)
fn parse_founder_stamp_section(data: &[u8]) -> Result<Vec<SealStamp>> {
    if data.len() < 0x4B {
        bail!("Plugin section too small for stamp header");
    }

    let mut stamps = Vec::new();
    let mut pos = 0usize;

    while pos + 16 <= data.len() && stamps.len() < 64 {
        let _version = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        let _block_id = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
        let stamp_count = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().unwrap());
        let rec_len = u32::from_le_bytes(data[pos + 12..pos + 16].try_into().unwrap()) as usize;

        if stamp_count == 0 || stamp_count > 64 {
            if pos == 0 {
                bail!("Unlikely stamp count {}", stamp_count);
            }
            break;
        }

        let rec_start = pos + 16;
        if rec_len >= 0x36 {
            if let Some(rec_end) = rec_start.checked_add(rec_len) {
                if rec_end <= data.len() {
                    if let Ok(stamp) = parse_single_stamp_record(&data[rec_start..rec_end]) {
                        stamps.push(stamp);
                    } else if pos == 0 {
                        bail!("Invalid stamp record in block 0");
                    }
                    pos = rec_end;
                    continue;
                }
            }
        }

        // Legacy / unframed single-block fallback when `rec_len` does not match container bounds.
        if pos == 0 && data.len() >= 0x4B {
            let stamp = parse_single_stamp_record(&data[rec_start..])?;
            stamps.push(stamp);
        }
        break;
    }

    if stamps.is_empty() {
        bail!("No valid electronic seals parsed from stamp section");
    }
    Ok(stamps)
}

fn parse_single_stamp_record(rec: &[u8]) -> Result<SealStamp> {
    if rec.len() < 0x36 {
        bail!("Stamp record too small ({} bytes)", rec.len());
    }

    let page = u32::from_le_bytes(rec[0x06..0x0A].try_into().unwrap()).max(1);
    let left = f64::from_le_bytes(rec[0x12..0x1A].try_into().unwrap());
    let right = f64::from_le_bytes(rec[0x1A..0x22].try_into().unwrap());
    let top = f64::from_le_bytes(rec[0x22..0x2A].try_into().unwrap());
    let bottom = f64::from_le_bytes(rec[0x2A..0x32].try_into().unwrap());

    if !left.is_finite()
        || !top.is_finite()
        || !right.is_finite()
        || !bottom.is_finite()
        || right <= left
        || bottom <= top
        || (right - left) > 5000.0
        || (bottom - top) > 5000.0
        || left < -500.0
        || top < -500.0
        || right > 5000.0
        || bottom > 5000.0
    {
        bail!(
            "Invalid stamp placement rectangle (left={}, right={}, top={}, bottom={})",
            left,
            right,
            top,
            bottom
        );
    }

    let tlv_count = u32::from_le_bytes(rec[0x32..0x36].try_into().unwrap()) as usize;
    if tlv_count == 0 || tlv_count > 128 {
        bail!("Invalid stamp TLV count {}", tlv_count);
    }

    let mut pos = 0x36usize;
    let mut img_bytes: Option<&[u8]> = None;
    let mut signer: Option<String> = None;
    let mut seal_id: Option<String> = None;

    for _ in 0..tlv_count {
        if pos + 5 > rec.len() {
            break;
        }
        let tag = rec[pos];
        let len = u32::from_le_bytes(rec[pos + 1..pos + 5].try_into().unwrap()) as usize;
        let val_start = pos + 5;
        let Some(val_end) = val_start.checked_add(len) else {
            break;
        };
        if val_end > rec.len() {
            break;
        }
        let val = &rec[val_start..val_end];
        match tag {
            0x02 => img_bytes = Some(val),
            0x03 => {
                let s = String::from_utf8_lossy(val).trim().to_string();
                if !s.is_empty() {
                    seal_id = Some(s);
                }
            }
            0x09 => {
                let s = GBK.decode(val).0.trim_matches('\0').trim().to_string();
                if !s.is_empty() {
                    signer = Some(s);
                }
            }
            _ => {}
        }
        pos = val_end;
    }

    let raw_img = match img_bytes {
        Some(b) => b,
        None => bail!("No image payload (TLV 0x02) found in stamp record"),
    };

    let (width, height, rgba) = decode_bmp_to_rgba(raw_img)?;
    Ok(SealStamp {
        page,
        rect: StampRect {
            left,
            top,
            right,
            bottom,
        },
        signer,
        seal_id,
        width,
        height,
        rgba,
    })
}

/// Pure-Rust BMP decoder supporting uncompressed 1-bpp, 4-bpp, 8-bpp, 24-bpp, and 32-bpp BMPs.
/// For monochrome / seal BMPs, near-white background pixels (`R>=248, G>=248, B>=248`) become transparent (`A=0`).
pub fn decode_bmp_to_rgba(bmp: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    decode_bmp_inner(bmp, true)
}

/// Pure-Rust BMP decoder preserving opaque white pixels (for regular embedded CEBX BMP images).
/// Returns `(width, height, rgb8_top_down)`.
pub fn decode_bmp_to_rgb(bmp: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let (w, h, rgba) = decode_bmp_inner(bmp, false)?;
    let px_count = (w as usize) * (h as usize);
    let mut rgb = Vec::with_capacity(px_count * 3);
    for chunk in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&chunk[0..3]);
    }
    Ok((w, h, rgb))
}

fn decode_bmp_inner(bmp: &[u8], transparent_white: bool) -> Result<(u32, u32, Vec<u8>)> {
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        bail!("Unsupported stamp image format (expected BMP 'BM' header)");
    }
    let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize;
    let dib_size = u32::from_le_bytes(bmp[14..18].try_into().unwrap()) as usize;
    if dib_size < 40 || 14 + dib_size > bmp.len() {
        bail!("Unsupported BMP DIB header size {}", dib_size);
    }
    let width = i32::from_le_bytes(bmp[18..22].try_into().unwrap());
    let height_signed = i32::from_le_bytes(bmp[22..26].try_into().unwrap());
    let bpp = u16::from_le_bytes(bmp[28..30].try_into().unwrap());
    let compression = u32::from_le_bytes(bmp[30..34].try_into().unwrap());
    let colors_used = u32::from_le_bytes(bmp[46..50].try_into().unwrap()) as usize;

    if width <= 0 || height_signed == 0 || width > 16384 || height_signed.abs() > 16384 {
        bail!("Invalid BMP dimensions {}x{}", width, height_signed);
    }
    if compression != 0 {
        bail!("Compressed BMP (compression={}) is not supported", compression);
    }

    let w = width as usize;
    let h = height_signed.unsigned_abs() as usize;
    let top_down = height_signed < 0;

    // Parse palette for <= 8bpp
    let palette_start = 14 + dib_size;
    let palette_entries = if bpp <= 8 {
        if colors_used > 0 {
            colors_used
        } else {
            1usize << bpp
        }
    } else {
        0
    };
    let mut palette = Vec::with_capacity(palette_entries);
    for i in 0..palette_entries {
        let p = palette_start + i * 4;
        if p + 4 <= bmp.len() {
            // BMP palette is BGR0
            palette.push([bmp[p + 2], bmp[p + 1], bmp[p]]);
        } else {
            palette.push([0, 0, 0]);
        }
    }

    let row_stride = ((w * (bpp as usize) + 31) / 32) * 4;
    if pixel_offset + row_stride * h > bmp.len() {
        bail!("BMP pixel data truncated");
    }

    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        let dst_y = if top_down { row } else { h - 1 - row };
        let row_bytes = &bmp[pixel_offset + row * row_stride..pixel_offset + (row + 1) * row_stride];
        for x in 0..w {
            let (r, g, b, mut a) = match bpp {
                1 => {
                    let byte = row_bytes[x / 8];
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    let c = palette.get(bit as usize).copied().unwrap_or([0, 0, 0]);
                    (c[0], c[1], c[2], 255u8)
                }
                4 => {
                    let byte = row_bytes[x / 2];
                    let idx = if x % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                    let c = palette.get(idx as usize).copied().unwrap_or([0, 0, 0]);
                    (c[0], c[1], c[2], 255u8)
                }
                8 => {
                    let idx = row_bytes[x] as usize;
                    let c = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    (c[0], c[1], c[2], 255u8)
                }
                24 => {
                    let p = x * 3;
                    (row_bytes[p + 2], row_bytes[p + 1], row_bytes[p], 255u8)
                }
                32 => {
                    let p = x * 4;
                    let alpha = row_bytes[p + 3];
                    (
                        row_bytes[p + 2],
                        row_bytes[p + 1],
                        row_bytes[p],
                        if alpha == 0 { 255 } else { alpha },
                    )
                }
                other => bail!("Unsupported BMP bit depth {}", other),
            };

            // Electronic seals use white as transparent background.
            if transparent_white && r >= 248 && g >= 248 && b >= 248 {
                a = 0;
            }
            let out_idx = (dst_y * w + x) * 4;
            rgba[out_idx] = r;
            rgba[out_idx + 1] = g;
            rgba[out_idx + 2] = b;
            rgba[out_idx + 3] = a;
        }
    }

    Ok((w as u32, h as u32, rgba))
}

/// Minimal pure-Rust PNG encoder (RGBA8, zlib-compressed) with zero extra crate dependencies.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        bail!("RGBA buffer size mismatch: got {}, expected {}", rgba.len(), expected);
    }

    let mut out = Vec::with_capacity(expected / 2 + 128);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    // IHDR
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type: RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    // IDAT (filter byte 0 per scanline)
    let row_bytes = (width as usize) * 4;
    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw_scanlines.push(0u8);
        raw_scanlines.extend_from_slice(row);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw_scanlines)?;
    let idat = enc.finish()?;
    write_png_chunk(&mut out, b"IDAT", &idat);

    // IEND
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}
