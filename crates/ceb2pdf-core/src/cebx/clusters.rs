use std::collections::HashMap;

use anyhow::{Context, Result, bail};

use crate::zlib_util::{DEFAULT_MAX_STREAM_BYTES, read_zlib_bounded};

const MAX_PNG_PIXELS: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct IfcImage {
    pub width: u32,
    pub height: u32,
    pub raw_dib: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum DecodedImage {
    Rgb8 {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Gray8 {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Gray1 {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Rgba8 {
        width: u32,
        height: u32,
        rgb: Vec<u8>,
        alpha: Vec<u8>,
    },
    Jpeg {
        width: u32,
        height: u32,
        components: u8,
        data: Vec<u8>,
    },
}

impl DecodedImage {
    pub fn width(&self) -> u32 {
        match self {
            Self::Rgb8 { width, .. }
            | Self::Gray8 { width, .. }
            | Self::Gray1 { width, .. }
            | Self::Rgba8 { width, .. }
            | Self::Jpeg { width, .. } => *width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Rgb8 { height, .. }
            | Self::Gray8 { height, .. }
            | Self::Gray1 { height, .. }
            | Self::Rgba8 { height, .. }
            | Self::Jpeg { height, .. } => *height,
        }
    }
}

/// Parse a Founder CEBX `!IFC` Image File Cluster into 1-based indexed DIB entries.
pub fn parse_ifc(raw: &[u8]) -> Result<HashMap<u32, IfcImage>> {
    if raw.len() < 16 || &raw[0..4] != b"!IFC" {
        bail!("Invalid CEBX !IFC header");
    }
    let comp = raw[8];
    let last_cnt =
        u16::from_le_bytes(raw[raw.len() - 6..raw.len() - 4].try_into().unwrap()) as usize;
    let tbl_off = u32::from_le_bytes(raw[raw.len() - 4..].try_into().unwrap()) as usize;
    if tbl_off + 5 > raw.len() - 6 {
        bail!("CEBX !IFC footer table offset out of bounds");
    }

    let num_chunks = u32::from_le_bytes(raw[tbl_off..tbl_off + 4].try_into().unwrap()) as usize;
    let mut p = tbl_off + 5; // skip num_chunks (4B) + flag (1B)
    let max_chunks = (raw.len() - 6).saturating_sub(p) / 6;
    if num_chunks > max_chunks {
        bail!(
            "CEBX !IFC chunk count {} exceeds table bounds (max {})",
            num_chunks,
            max_chunks
        );
    }
    let mut chunk_offs = Vec::with_capacity(num_chunks);
    for _ in 0..num_chunks {
        if p + 6 > raw.len() - 6 {
            bail!("CEBX !IFC chunk record truncated");
        }
        let c_off = u32::from_le_bytes(raw[p + 2..p + 6].try_into().unwrap()) as usize;
        p += 6;
        chunk_offs.push(c_off);
    }

    let mut images = HashMap::new();
    let mut next_idx = 1u32;

    for (ci, &c_off) in chunk_offs.iter().enumerate() {
        if c_off + 4 > raw.len() {
            bail!("CEBX !IFC chunk {} table offset out of bounds", ci);
        }
        let base_off = u32::from_le_bytes(raw[c_off..c_off + 4].try_into().unwrap()) as usize;
        let cnt = if ci + 1 < num_chunks {
            let next_c_off = chunk_offs[ci + 1];
            if next_c_off + 4 > raw.len() {
                bail!("CEBX !IFC next chunk table offset out of bounds");
            }
            let next_base_off =
                u32::from_le_bytes(raw[next_c_off..next_c_off + 4].try_into().unwrap()) as usize;
            let entries_start = c_off + 4;
            if next_base_off < entries_start {
                bail!("CEBX !IFC invalid chunk boundary");
            }
            (next_base_off - entries_start) / 10
        } else {
            last_cnt
        };

        let mut ep = c_off + 4;
        for _ in 0..cnt {
            if ep + 10 > raw.len() {
                bail!("CEBX !IFC entry truncated at index {}", next_idx);
            }
            let rel = u32::from_le_bytes(raw[ep..ep + 4].try_into().unwrap()) as usize;
            let clen = u16::from_le_bytes(raw[ep + 4..ep + 6].try_into().unwrap()) as usize;
            let w = u16::from_le_bytes(raw[ep + 6..ep + 8].try_into().unwrap()) as u32;
            let h = u16::from_le_bytes(raw[ep + 8..ep + 10].try_into().unwrap()) as u32;
            ep += 10;

            let s_start = base_off
                .checked_add(rel)
                .context("CEBX !IFC image offset overflow")?;
            let s_end = s_start
                .checked_add(clen)
                .context("CEBX !IFC image length overflow")?;
            if s_end > raw.len() {
                bail!(
                    "CEBX !IFC image {} slice out of bounds ({}..{} > {})",
                    next_idx,
                    s_start,
                    s_end,
                    raw.len()
                );
            }
            let slice = &raw[s_start..s_end];
            let raw_dib = if comp == 2 {
                read_zlib_bounded(slice, DEFAULT_MAX_STREAM_BYTES)
                    .with_context(|| format!("Failed to decompress !IFC image {}", next_idx))?
            } else {
                slice.to_vec()
            };
            images.insert(
                next_idx,
                IfcImage {
                    width: w,
                    height: h,
                    raw_dib,
                },
            );
            next_idx += 1;
        }
    }

    Ok(images)
}

/// Convert a bottom-up 4-byte-aligned `!IFC` DIB payload into top-down pixels.
pub fn decode_ifc_pixels(img: &IfcImage, cs_type: &str, bpc: u8) -> Result<DecodedImage> {
    let w = img.width as usize;
    let h = img.height as usize;
    if w == 0 || h == 0 {
        bail!("Invalid !IFC image dimensions {}x{}", w, h);
    }
    if !img.raw_dib.len().is_multiple_of(h) {
        bail!(
            "!IFC DIB buffer size {} not divisible by height {}",
            img.raw_dib.len(),
            h
        );
    }
    let row_bytes = img.raw_dib.len() / h;
    let g1_stride = w.div_ceil(32) * 4;
    let g8_stride = (w * 8).div_ceil(32) * 4;
    let rgb24_stride = (w * 24).div_ceil(32) * 4;
    let bgra32_stride = w * 4;

    let decode_gray1 = || {
        let out_row = w.div_ceil(8);
        let mut data = Vec::with_capacity(out_row * h);
        for y in 0..h {
            let src_y = h - 1 - y;
            let row = &img.raw_dib[src_y * row_bytes..src_y * row_bytes + out_row];
            data.extend_from_slice(row);
        }
        DecodedImage::Gray1 {
            width: img.width,
            height: img.height,
            data,
        }
    };
    let decode_gray8 = || {
        let mut data = Vec::with_capacity(w * h);
        for y in 0..h {
            let src_y = h - 1 - y;
            let row = &img.raw_dib[src_y * row_bytes..src_y * row_bytes + w];
            data.extend_from_slice(row);
        }
        DecodedImage::Gray8 {
            width: img.width,
            height: img.height,
            data,
        }
    };
    let decode_rgb24 = || {
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            let src_y = h - 1 - y;
            let row = &img.raw_dib[src_y * row_bytes..src_y * row_bytes + w * 3];
            for px in row.as_chunks::<3>().0 {
                data.push(px[2]);
                data.push(px[1]);
                data.push(px[0]);
            }
        }
        DecodedImage::Rgb8 {
            width: img.width,
            height: img.height,
            data,
        }
    };
    let decode_bgra32 = || {
        let mut rgb = Vec::with_capacity(w * h * 3);
        let mut alpha = Vec::with_capacity(w * h);
        let mut has_alpha = false;
        for y in 0..h {
            let src_y = h - 1 - y;
            let row = &img.raw_dib[src_y * row_bytes..src_y * row_bytes + w * 4];
            for px in row.as_chunks::<4>().0 {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
                if px[3] < 255 {
                    has_alpha = true;
                }
                alpha.push(px[3]);
            }
        }
        if has_alpha && alpha.iter().any(|&a| a != 0) {
            DecodedImage::Rgba8 {
                width: img.width,
                height: img.height,
                rgb,
                alpha,
            }
        } else {
            DecodedImage::Rgb8 {
                width: img.width,
                height: img.height,
                data: rgb,
            }
        }
    };

    // Prioritize explicit bit depth + colorspace before stride heuristics so narrow
    // images (w <= 4 gray, w == 1 BGRA32) are not misclassified due to 4-byte row padding.
    if cs_type.eq_ignore_ascii_case("GRAY") {
        if bpc == 1 && row_bytes == g1_stride {
            return Ok(decode_gray1());
        }
        if bpc == 8 && row_bytes == g8_stride {
            return Ok(decode_gray8());
        }
        if row_bytes == g1_stride {
            return Ok(decode_gray1());
        }
        if row_bytes == g8_stride {
            return Ok(decode_gray8());
        }
    }
    if bpc == 1 && row_bytes == g1_stride {
        return Ok(decode_gray1());
    }
    if bpc == 32 && row_bytes == bgra32_stride {
        return Ok(decode_bgra32());
    }
    if row_bytes == rgb24_stride {
        return Ok(decode_rgb24());
    }
    if row_bytes == bgra32_stride {
        return Ok(decode_bgra32());
    }
    if row_bytes == g1_stride {
        return Ok(decode_gray1());
    }
    if row_bytes == g8_stride {
        return Ok(decode_gray8());
    }

    bail!(
        "Unsupported !IFC DIB layout: {}x{} row_bytes={}",
        w,
        h,
        row_bytes
    )
}

#[derive(Debug, Clone)]
pub struct EfcFont {
    pub ttf_data: Vec<u8>,
    pub unicode_to_gid: HashMap<u32, u16>,
}

/// Parse a Founder CEBX `!EFC` Embedded Font Cluster into 1-based indexed TTF fonts.
pub fn parse_efc(raw: &[u8]) -> Result<HashMap<u32, EfcFont>> {
    if raw.len() < 14 || &raw[0..4] != b"!EFC" {
        bail!("Invalid CEBX !EFC header");
    }
    let idx_off = u32::from_le_bytes(raw[0x0A..0x0E].try_into().unwrap()) as usize;
    if idx_off + 4 > raw.len() {
        bail!("CEBX !EFC index offset 0x{:x} out of bounds", idx_off);
    }
    let num_fonts = u32::from_le_bytes(raw[idx_off..idx_off + 4].try_into().unwrap()) as usize;
    let max_fonts = raw.len().saturating_sub(idx_off + 4) / 12;
    if num_fonts > max_fonts {
        bail!(
            "CEBX !EFC font count {} exceeds table bounds (max {})",
            num_fonts,
            max_fonts
        );
    }
    let mut fonts = HashMap::with_capacity(num_fonts);

    for i in 0..num_fonts {
        let ep = idx_off + 4 + i * 12;
        if ep + 12 > raw.len() {
            bail!("CEBX !EFC font entry {} truncated", i);
        }
        let cmap_off = u32::from_le_bytes(raw[ep..ep + 4].try_into().unwrap()) as usize;
        let font_off = u32::from_le_bytes(raw[ep + 4..ep + 8].try_into().unwrap()) as usize;
        let font_size = u32::from_le_bytes(raw[ep + 8..ep + 12].try_into().unwrap()) as usize;
        let font_end = font_off
            .checked_add(font_size)
            .context("CEBX !EFC font offset overflow")?;
        if font_end > raw.len() {
            bail!("CEBX !EFC font {} data out of bounds", i);
        }
        let ttf_data = raw[font_off..font_end].to_vec();

        let mut unicode_to_gid = HashMap::new();
        if cmap_off + 6 <= raw.len() {
            let cnt = u32::from_le_bytes(raw[cmap_off..cmap_off + 4].try_into().unwrap()) as usize;
            let mut cp = cmap_off + 6; // skip cnt (4B) + flags (1B) + num_glyphs (1B)
            for _ in 0..cnt {
                if cp + 8 > raw.len() {
                    break;
                }
                let uni = u32::from_le_bytes(raw[cp..cp + 4].try_into().unwrap());
                let gid = u32::from_le_bytes(raw[cp + 4..cp + 8].try_into().unwrap());
                cp += 8;
                if let Ok(g) = u16::try_from(gid) {
                    unicode_to_gid.insert(uni, g);
                }
            }
        }

        fonts.insert(
            (i + 1) as u32,
            EfcFont {
                ttf_data,
                unicode_to_gid,
            },
        );
    }

    Ok(fonts)
}

/// Extract `(width, height, components)` from JPEG SOF0..SOF3 markers.
pub fn parse_jpeg_info(data: &[u8]) -> Option<(u32, u32, u8)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if matches!(marker, 0xC0..=0xC3) && seg_len >= 8 {
            let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            let comps = data[i + 7];
            if w == 0 || h == 0 {
                return None;
            }
            return Some((w, h, comps));
        }
        i += seg_len;
    }
    None
}

/// Minimal pure-Rust PNG decoder for non-interlaced 1-bit Gray, 8-bit Gray/RGB/GA/RGBA, and paletted PNGs.
pub fn decode_png_to_decoded_image(data: &[u8]) -> Result<DecodedImage> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 8 || &data[0..8] != SIG {
        bail!("Invalid PNG signature");
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat = Vec::new();

    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let ctype = &data[pos + 4..pos + 8];
        let d_start = pos + 8;
        let d_end = d_start.checked_add(len).context("PNG chunk overflow")?;
        if d_end + 4 > data.len() {
            bail!("PNG chunk truncated");
        }
        let chunk = &data[d_start..d_end];
        match ctype {
            b"IHDR" if len >= 13 => {
                width = u32::from_be_bytes(chunk[0..4].try_into().unwrap());
                height = u32::from_be_bytes(chunk[4..8].try_into().unwrap());
                bit_depth = chunk[8];
                color_type = chunk[9];
                interlace = chunk[12];
            }
            b"PLTE" => {
                palette = chunk.as_chunks::<3>().0.to_vec();
            }
            b"tRNS" => {
                trns = chunk.to_vec();
            }
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => break,
            _ => {}
        }
        pos = d_end + 4;
    }

    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || interlace != 0 {
        bail!(
            "Unsupported PNG format: {}x{} bpp={} interlace={}",
            width,
            height,
            bit_depth,
            interlace
        );
    }
    if w.checked_mul(h).is_none_or(|px| px > MAX_PNG_PIXELS) {
        bail!("PNG dimensions {}x{} exceed safety limit", width, height);
    }

    let (stride, bpp) = match (color_type, bit_depth) {
        (0, 1) => (w.div_ceil(8), 1usize),
        (0, 8) => (w, 1usize),
        (2, 8) => (w.checked_mul(3).context("PNG stride overflow")?, 3usize),
        (3, 1) => (w.div_ceil(8), 1usize),
        (3, 2) => (w.div_ceil(4), 1usize),
        (3, 4) => (w.div_ceil(2), 1usize),
        (3, 8) => (w, 1usize),
        (4, 8) => (w.checked_mul(2).context("PNG stride overflow")?, 2usize),
        (6, 8) => (w.checked_mul(4).context("PNG stride overflow")?, 4usize),
        _ => bail!(
            "Unsupported PNG color type {} / bit depth {}",
            color_type,
            bit_depth
        ),
    };

    let row_plus_filter = stride.checked_add(1).context("PNG row overflow")?;
    let expected = row_plus_filter
        .checked_mul(h)
        .context("PNG buffer overflow")?;
    let raw = read_zlib_bounded(&idat, expected).context("Failed to decompress PNG IDAT")?;
    if raw.len() < expected {
        bail!("PNG decompressed data truncated");
    }

    let out_len = stride.checked_mul(h).context("PNG output overflow")?;
    let mut out = vec![0u8; out_len];
    for y in 0..h {
        let filter = raw[y * row_plus_filter];
        let src = &raw[y * row_plus_filter + 1..(y + 1) * row_plus_filter];
        let row_start = y * stride;
        for x in 0..stride {
            let left = if x >= bpp {
                out[row_start + x - bpp]
            } else {
                0
            };
            let up = if y > 0 {
                out[row_start - stride + x]
            } else {
                0
            };
            let up_left = if y > 0 && x >= bpp {
                out[row_start - stride + x - bpp]
            } else {
                0
            };
            let v = match filter {
                0 => src[x],
                1 => src[x].wrapping_add(left),
                2 => src[x].wrapping_add(up),
                3 => src[x].wrapping_add((((left as u16) + (up as u16)) / 2) as u8),
                4 => src[x].wrapping_add(paeth(left, up, up_left)),
                other => bail!("Unsupported PNG filter {}", other),
            };
            out[row_start + x] = v;
        }
    }

    match (color_type, bit_depth) {
        (0, 1) => Ok(DecodedImage::Gray1 {
            width,
            height,
            data: out,
        }),
        (0, 8) => Ok(DecodedImage::Gray8 {
            width,
            height,
            data: out,
        }),
        (2, 8) => Ok(DecodedImage::Rgb8 {
            width,
            height,
            data: out,
        }),
        (3, bd) => {
            if palette.is_empty() {
                bail!("Paletted PNG missing PLTE chunk");
            }
            let mask = (1u8 << bd) - 1;
            let pixels_per_byte = 8 / bd as usize;
            let mut rgb = Vec::with_capacity(w * h * 3);
            let mut alpha = Vec::with_capacity(w * h);
            let has_trns = !trns.is_empty();
            for y in 0..h {
                let row = &out[y * stride..(y + 1) * stride];
                for x in 0..w {
                    let byte = row[x / pixels_per_byte];
                    let shift = 8 - bd as usize * ((x % pixels_per_byte) + 1);
                    let idx = ((byte >> shift) & mask) as usize;
                    let c = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    rgb.extend_from_slice(&c);
                    alpha.push(if has_trns {
                        trns.get(idx).copied().unwrap_or(255)
                    } else {
                        255
                    });
                }
            }
            if has_trns {
                Ok(DecodedImage::Rgba8 {
                    width,
                    height,
                    rgb,
                    alpha,
                })
            } else {
                Ok(DecodedImage::Rgb8 {
                    width,
                    height,
                    data: rgb,
                })
            }
        }
        (4, 8) => {
            let mut rgb = Vec::with_capacity(w * h * 3);
            let mut alpha = Vec::with_capacity(w * h);
            for px in out.as_chunks::<2>().0 {
                rgb.extend_from_slice(&[px[0], px[0], px[0]]);
                alpha.push(px[1]);
            }
            Ok(DecodedImage::Rgba8 {
                width,
                height,
                rgb,
                alpha,
            })
        }
        (6, 8) => {
            let mut rgb = Vec::with_capacity(w * h * 3);
            let mut alpha = Vec::with_capacity(w * h);
            for px in out.as_chunks::<4>().0 {
                rgb.extend_from_slice(&px[0..3]);
                alpha.push(px[3]);
            }
            Ok(DecodedImage::Rgba8 {
                width,
                height,
                rgb,
                alpha,
            })
        }
        _ => unreachable!(),
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let ai = a as i32;
    let bi = b as i32;
    let ci = c as i32;
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ifc_rgb24_bottom_up_bgr_to_rgb() {
        // 1x2 image: bottom row (src_y=0) = BGR(10,20,30) -> RGB(30,20,10); top row (src_y=1) = BGR(40,50,60) -> RGB(60,50,40)
        let img = IfcImage {
            width: 1,
            height: 2,
            raw_dib: vec![10, 20, 30, 0, 40, 50, 60, 0],
        };
        let dec = decode_ifc_pixels(&img, "RGB", 8).unwrap();
        match dec {
            DecodedImage::Rgb8 {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (1, 2));
                assert_eq!(data, vec![60, 50, 40, 30, 20, 10]);
            }
            _ => panic!("expected Rgb8"),
        }
    }

    #[test]
    fn png_roundtrip_via_stamp_encoder() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 0,
        ];
        let png = crate::stamp::encode_rgba_png(2, 2, &rgba).unwrap();
        let dec = decode_png_to_decoded_image(&png).unwrap();
        match dec {
            DecodedImage::Rgba8 {
                width,
                height,
                rgb,
                alpha,
            } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!(rgb, vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
                assert_eq!(alpha, vec![255, 128, 255, 0]);
            }
            _ => panic!("expected Rgba8"),
        }
    }
}
