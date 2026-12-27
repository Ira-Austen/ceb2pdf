//! Multi-size pure-Rust procedural app icon generator (Apple-style blue rounded document
//! with folded corner and red seal dot). Shared across Slint window icon, Linux PNG `.desktop`
//! icons, and X11 multi-size `_NET_WM_ICON` (including UKUI 4.x's 22x22 lookup).

#[cfg(any(target_os = "linux", test))]
use anyhow::Result;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Render the application icon as straight (non-premultiplied) RGBA8 bytes.
pub fn render_app_icon_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size as usize) * (size as usize) * 4];
    let s = size as f32 / 64.0;
    let r = 14.0 * s;
    let half = (size as f32) * 0.5;
    let pad = 2.0 * s;
    let edge = 0.75 * s.max(0.6);

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // Signed distance to rounded square [pad .. size - pad]
            let dx = (px - half).abs() - (half - pad - r);
            let dy = (py - half).abs() - (half - pad - r);
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
            if dist > edge {
                continue;
            }
            let alpha = ((edge - dist) / (edge * 2.0).max(1.0) + 0.25).clamp(0.0, 1.0);
            let a_u8 = (alpha * 255.0).round() as u8;

            // Vertical Apple blue gradient (#2E9BFF -> #0066E5)
            let t = (py / size as f32).clamp(0.0, 1.0);
            let mut cr = (46.0 * (1.0 - t) + 0.0 * t) as u8;
            let mut cg = (155.0 * (1.0 - t) + 102.0 * t) as u8;
            let mut cb = (255.0 * (1.0 - t) + 229.0 * t) as u8;

            // White folded document sheet inside normalized [17..47, 13..51] with top-right dog-ear
            let nx = px / s;
            let ny = py / s;
            let in_doc = nx >= 17.0 && nx <= 47.0 && ny >= 13.0 && ny <= 51.0;
            let cut_corner = (nx - 37.0) + (13.0 - ny) > 0.0 && nx > 37.0 && ny < 23.0;
            if in_doc && !cut_corner {
                let in_fold = nx >= 37.0 && ny <= 23.0;
                if in_fold {
                    cr = 212;
                    cg = 230;
                    cb = 252;
                } else {
                    cr = 255;
                    cg = 255;
                    cb = 255;
                }
                let line1 = ny >= 26.0 && ny <= 29.0 && nx >= 22.0 && nx <= 40.0;
                let line2 = ny >= 33.0 && ny <= 36.0 && nx >= 22.0 && nx <= 42.0;
                let seal_d = (nx - 38.0).hypot(ny - 43.0);
                if seal_d <= 4.6 {
                    cr = 217;
                    cg = 56;
                    cb = 58;
                } else if line1 || line2 {
                    cr = 152;
                    cg = 186;
                    cb = 232;
                }
            }

            let idx = ((y * size + x) * 4) as usize;
            out[idx] = cr;
            out[idx + 1] = cg;
            out[idx + 2] = cb;
            out[idx + 3] = a_u8;
        }
    }

    out
}

/// Build the 64x64 `slint::Image` used for `AppWindow.window-icon`.
pub fn generate_slint_app_icon() -> Image {
    const SIZE: u32 = 64;
    let rgba = render_app_icon_rgba(SIZE);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(SIZE, SIZE);
    for (dst, px) in buf.make_mut_slice().iter_mut().zip(rgba.chunks_exact(4)) {
        *dst = Rgba8Pixel::new(px[0], px[1], px[2], px[3]);
    }
    Image::from_rgba8(buf)
}

/// Encode the app icon at `size x size` as PNG bytes (for Linux `.desktop` / hicolor icons).
#[cfg(any(target_os = "linux", test))]
pub fn render_app_icon_png(size: u32) -> Result<Vec<u8>> {
    let rgba = render_app_icon_rgba(size);
    ceb2pdf_core::stamp::encode_rgba_png(size, size, &rgba)
}

/// Pack multi-size non-premultiplied ARGB32 icon stream for X11 `_NET_WM_ICON`.
#[cfg(any(target_os = "linux", test))]
pub fn render_x11_net_wm_icon_argb32(sizes: &[u32]) -> Vec<u32> {
    let total: usize = sizes
        .iter()
        .map(|&s| 2 + (s as usize) * (s as usize))
        .sum();
    let mut out = Vec::with_capacity(total);
    for &size in sizes {
        out.push(size);
        out.push(size);
        let rgba = render_app_icon_rgba(size);
        for px in rgba.chunks_exact(4) {
            let r = px[0] as u32;
            let g = px[1] as u32;
            let b = px[2] as u32;
            let a = px[3] as u32;
            out.push((a << 24) | (r << 16) | (g << 8) | b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_rgba_png_and_argb32() {
        for &size in &[16u32, 22, 64, 128] {
            let rgba = render_app_icon_rgba(size);
            assert_eq!(rgba.len(), (size as usize) * (size as usize) * 4);
            // Corner pixel should be transparent
            assert_eq!(rgba[3], 0);
            // Center pixel should be opaque (inside the white document sheet)
            let mid = ((size / 2) * size + (size / 2)) as usize * 4;
            assert_eq!(rgba[mid + 3], 255);
        }

        let png = render_app_icon_png(128).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let argb = render_x11_net_wm_icon_argb32(&[16, 22, 32]);
        assert_eq!(argb.len(), (2 + 256) + (2 + 484) + (2 + 1024));
        assert_eq!(argb[0], 16);
        assert_eq!(argb[1], 16);
    }
}
