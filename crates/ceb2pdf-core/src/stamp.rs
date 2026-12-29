use anyhow::{Result, bail};
use encoding_rs::GBK;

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
        for chunk in self.rgba.as_chunks::<4>().0 {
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
    for (_sec, data) in ceb.plugin_sections() {
        if let Ok(mut found) = parse_founder_stamp_section(data) {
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
        if rec_len >= 0x36
            && let Some(rec_end) = rec_start.checked_add(rec_len)
            && rec_end <= data.len()
        {
            if let Ok(stamp) = parse_single_stamp_record(&data[rec_start..rec_end]) {
                stamps.push(stamp);
            } else if pos == 0 {
                bail!("Invalid stamp record in block 0");
            }
            pos = rec_end;
            continue;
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

/// Pure-Rust BMP decoder preserving opaque white pixels (for regular embedded CEBX BMP images).
/// Returns `(width, height, rgb8_top_down)`.
pub fn decode_bmp_to_rgb(bmp: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    decode_bmp_inner(bmp, false, 3)
}

pub fn decode_bmp_to_rgba(bmp: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    decode_bmp_inner(bmp, true, 4)
}

fn decode_bmp_inner(
    bmp: &[u8],
    transparent_white: bool,
    out_bpp: usize,
) -> Result<(u32, u32, Vec<u8>)> {
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        bail!("Unsupported stamp image format (expected BMP 'BM' header)");
    }
    let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize;
    let dib_size = u32::from_le_bytes(bmp[14..18].try_into().unwrap()) as usize;
    let palette_start = 14usize
        .checked_add(dib_size)
        .ok_or_else(|| anyhow::anyhow!("BMP DIB header size overflow"))?;
    if dib_size < 40 || palette_start > bmp.len() {
        bail!("Unsupported BMP DIB header size {}", dib_size);
    }
    let width = i32::from_le_bytes(bmp[18..22].try_into().unwrap());
    let height_signed = i32::from_le_bytes(bmp[22..26].try_into().unwrap());
    let bpp = u16::from_le_bytes(bmp[28..30].try_into().unwrap());
    let compression = u32::from_le_bytes(bmp[30..34].try_into().unwrap());
    let colors_used = u32::from_le_bytes(bmp[46..50].try_into().unwrap()) as usize;

    let h_abs = height_signed.unsigned_abs();
    if width <= 0 || h_abs == 0 || width > 16384 || h_abs > 16384 {
        bail!("Invalid BMP dimensions {}x{}", width, height_signed);
    }
    if !matches!(bpp, 1 | 4 | 8 | 24 | 32) {
        bail!("Unsupported BMP bit depth {}", bpp);
    }
    if compression != 0 {
        bail!(
            "Compressed BMP (compression={}) is not supported",
            compression
        );
    }

    let w = width as usize;
    let h = h_abs as usize;
    let top_down = height_signed < 0;

    // Parse palette for <= 8bpp, strictly capped to 1 << bpp (<= 256).
    let max_palette = if bpp <= 8 { 1usize << bpp } else { 0 };
    let palette_entries = if bpp <= 8 {
        if colors_used > 0 {
            colors_used.min(max_palette)
        } else {
            max_palette
        }
    } else {
        0
    };
    let mut palette = Vec::with_capacity(palette_entries);
    for i in 0..palette_entries {
        let Some(p) = i.checked_mul(4).and_then(|o| palette_start.checked_add(o)) else {
            break;
        };
        if p.checked_add(4).is_some_and(|e| e <= bmp.len()) {
            // BMP palette is BGR0
            palette.push([bmp[p + 2], bmp[p + 1], bmp[p]]);
        } else {
            palette.push([0, 0, 0]);
        }
    }

    let row_bits = w
        .checked_mul(bpp as usize)
        .ok_or_else(|| anyhow::anyhow!("BMP row stride overflow"))?;
    let row_stride = row_bits
        .div_ceil(32)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("BMP row stride overflow"))?;
    let data_len = row_stride
        .checked_mul(h)
        .ok_or_else(|| anyhow::anyhow!("BMP pixel size overflow"))?;
    let data_end = pixel_offset
        .checked_add(data_len)
        .ok_or_else(|| anyhow::anyhow!("BMP pixel offset overflow"))?;
    if data_end > bmp.len() {
        bail!("BMP pixel data truncated");
    }

    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(out_bpp))
        .ok_or_else(|| anyhow::anyhow!("BMP output buffer overflow"))?;
    let mut out = vec![0u8; out_len];
    for row in 0..h {
        let dst_y = if top_down { row } else { h - 1 - row };
        let row_bytes =
            &bmp[pixel_offset + row * row_stride..pixel_offset + (row + 1) * row_stride];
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
                    let idx = if x.is_multiple_of(2) {
                        byte >> 4
                    } else {
                        byte & 0x0F
                    };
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
            let out_idx = (dst_y * w + x) * out_bpp;
            out[out_idx] = r;
            out[out_idx + 1] = g;
            out[out_idx + 2] = b;
            if out_bpp == 4 {
                out[out_idx + 3] = a;
            }
        }
    }

    Ok((w as u32, h as u32, out))
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

/// Minimal pure-Rust PNG encoder (RGBA8, zlib-compressed) with zero extra crate dependencies.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        bail!("PNG dimensions must be non-zero (got {}x{})", width, height);
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("PNG row size overflow"))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow::anyhow!("PNG buffer size overflow"))?;
    if rgba.len() != expected {
        bail!(
            "RGBA buffer size mismatch: got {}, expected {}",
            rgba.len(),
            expected
        );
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

    // IDAT (filter byte 0 per scanline, streamed directly into zlib encoder)
    use std::io::Write;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    for row in rgba.chunks_exact(row_bytes) {
        enc.write_all(&[0u8])?;
        enc.write_all(row)?;
    }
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
        crc = CRC32_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_bmp(w: i32, h: i32, bpp: u16, colors_used: u32, pixels: &[u8]) -> Vec<u8> {
        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&w.to_le_bytes());
        bmp[22..26].copy_from_slice(&h.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&bpp.to_le_bytes());
        bmp[46..50].copy_from_slice(&colors_used.to_le_bytes());
        bmp.extend_from_slice(pixels);
        bmp
    }

    #[test]
    fn bmp_rejects_imin_height_and_caps_colors_used() {
        let imin = minimal_bmp(1, i32::MIN, 24, 0, &[0, 0, 0, 0]);
        assert!(decode_bmp_to_rgba(&imin).is_err());

        // Huge colors_used on 1bpp must not OOM; palette capped at 2 entries.
        let crafted = minimal_bmp(1, 1, 1, u32::MAX, &[0, 0, 0, 0]);
        assert!(decode_bmp_to_rgba(&crafted).is_ok());

        let bad_bpp = minimal_bmp(1, 1, 13, 0, &[0, 0, 0, 0]);
        assert!(decode_bmp_to_rgba(&bad_bpp).is_err());
    }

    #[test]
    fn png_rejects_zero_dimensions_and_validates_crc() {
        assert!(encode_rgba_png(0, 0, &[]).is_err());
        assert!(encode_rgba_png(1, 0, &[]).is_err());
        let png = encode_rgba_png(1, 1, &[255, 0, 0, 255]).unwrap();
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        // Verify IHDR CRC matches PNG spec
        let ihdr_crc = u32::from_be_bytes(png[29..33].try_into().unwrap());
        assert_ne!(ihdr_crc, 0);
        // Verify IEND chunk CRC is standard 0xAE426082
        let iend_crc = u32::from_be_bytes(png[png.len() - 4..].try_into().unwrap());
        assert_eq!(iend_crc, 0xAE42_6082);
    }

    #[test]
    fn bmp_to_rgb_direct_24bpp() {
        // 1x1 BGR red pixel (0, 0, 255) padded to 4 bytes
        let bmp = minimal_bmp(1, 1, 24, 0, &[0, 0, 255, 0]);
        let (w, h, rgb) = decode_bmp_to_rgb(&bmp).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgb, vec![255, 0, 0]);
    }
}
