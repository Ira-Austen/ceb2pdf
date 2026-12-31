//! Cross-platform window geometry validation, workarea clamping, and first-launch centering.
//!
//! Geometry is stored in physical screen pixels (matching `winit`'s `outer_position` /
//! `inner_size` / `MonitorHandle` and X11 `_NET_WORKAREA`) so repeated close/reopen cycles
//! stay pixel-exact without DPI rounding drift.

use crate::config::{MAX_WINDOW_DIM, MIN_WINDOW_DIM, WindowGeometry};

pub const MIN_LOGICAL_WIDTH: u32 = 840;
pub const MIN_LOGICAL_HEIGHT: u32 = 540;
/// Minimum visible overlap (in logical pixels) required to consider a saved window reachable.
const MIN_VISIBLE_W_LOGICAL: u32 = 160;
const MIN_VISIBLE_H_LOGICAL: u32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let x0 = i64::from(self.x).max(i64::from(other.x));
        let y0 = i64::from(self.y).max(i64::from(other.y));
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Self {
                x: x0 as i32,
                y: y0 as i32,
                width: (x1 - x0) as u32,
                height: (y1 - y0) as u32,
            })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorInfo {
    pub rect: ScreenRect,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub outer_pos: Option<(i32, i32)>,
    pub inner_size: (u32, u32),
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedGeometry {
    pub geometry: WindowGeometry,
    pub was_centered: bool,
    pub size_changed: bool,
}

fn sanitize_scale(scale: f64, fallback: f64) -> f64 {
    if scale.is_finite() && scale > 0.1 {
        scale
    } else if fallback.is_finite() && fallback > 0.1 {
        fallback
    } else {
        1.0
    }
}

/// Update persisted window state from a live snapshot.
/// Ignores minimized and fullscreen states *before* updating `window_maximized` so
/// minimizing a maximized window never wipes `window_maximized=true`.
pub fn apply_window_snapshot(
    snapshot: WindowSnapshot,
    geometry: &mut Option<WindowGeometry>,
    window_maximized: &mut bool,
) {
    if snapshot.minimized || snapshot.fullscreen {
        return;
    }
    *window_maximized = snapshot.maximized;
    if snapshot.maximized {
        return;
    }
    let (w, h) = snapshot.inner_size;
    if w < MIN_WINDOW_DIM || h < MIN_WINDOW_DIM {
        return;
    }
    // Preserve previously known outer position when the backend cannot report it (e.g. Wayland).
    let pos = snapshot.outer_pos.or_else(|| geometry.and_then(|g| g.pos));
    *geometry = Some(WindowGeometry {
        pos,
        width: w.min(MAX_WINDOW_DIM),
        height: h.min(MAX_WINDOW_DIM),
    });
}

/// Apply an optional desktop workarea (e.g. X11 `_NET_WORKAREA`) to a single monitor rectangle.
/// Intersecting with a single monitor avoids centering across dual-monitor bezels while still
/// excluding panels/taskbars on that monitor.
pub fn monitor_workarea(monitor: ScreenRect, desktop_workarea: Option<ScreenRect>) -> ScreenRect {
    let Some(wa) = desktop_workarea else {
        return monitor;
    };
    match monitor.intersect(wa) {
        Some(clipped) if clipped.width >= 320 && clipped.height >= 240 => clipped,
        _ => monitor,
    }
}

/// Center an outer window of size `(outer_w, outer_h)` inside `workarea`.
pub fn center_in_rect(workarea: ScreenRect, outer_w: u32, outer_h: u32) -> (i32, i32) {
    let dx = workarea.width.saturating_sub(outer_w) / 2;
    let dy = workarea.height.saturating_sub(outer_h) / 2;
    (
        workarea.x.saturating_add(dx as i32),
        workarea.y.saturating_add(dy as i32),
    )
}

/// Guard against bogus WM frame extents (e.g. `winit` X11 `get_frame_extents_heuristic`
/// returning the full screen/parent container height before `deepin-kwin` sets `_NET_FRAME_EXTENTS`).
fn sanitize_frame_pad(frame_pad: (u32, u32), area: ScreenRect, scale_factor: f64) -> (u32, u32) {
    let max_pad = (240.0 * scale_factor).round() as u32;
    let sanitize_axis = |pad: u32, dim: u32| {
        if pad > max_pad || pad.saturating_mul(2) >= dim {
            0
        } else {
            pad
        }
    };
    (
        sanitize_axis(frame_pad.0, area.width),
        sanitize_axis(frame_pad.1, area.height),
    )
}

fn clamp_inner_to_area(
    w: u32,
    h: u32,
    frame_pad: (u32, u32),
    area: ScreenRect,
    scale_factor: f64,
) -> (u32, u32) {
    let min_inner_w = (f64::from(MIN_LOGICAL_WIDTH) * scale_factor).round() as u32;
    let min_inner_h = (f64::from(MIN_LOGICAL_HEIGHT) * scale_factor).round() as u32;
    let max_inner_w = area
        .width
        .saturating_sub(frame_pad.0)
        .clamp(1, MAX_WINDOW_DIM);
    let max_inner_h = area
        .height
        .saturating_sub(frame_pad.1)
        .clamp(1, MAX_WINDOW_DIM);
    let cw = w.max(min_inner_w).min(max_inner_w);
    let ch = h.max(min_inner_h).min(max_inner_h);
    (cw, ch)
}

/// Resolve the startup window geometry:
/// - If `saved` has a position and visibly intersects an available monitor's workarea
///   (evaluated with *that monitor's* scale factor), restore it clamped to that workarea.
/// - If no monitor or workarea is available (e.g. headless Xvfb / early Wayland), keep `saved`
///   unchanged without forcing `(0, 0)`.
/// - Otherwise (first launch, size-only geometry, or disconnected monitor), center on
///   `preferred_monitor`'s workarea.
pub fn resolve_initial_geometry(
    saved: Option<WindowGeometry>,
    current_inner: (u32, u32),
    frame_pad: (u32, u32),
    fallback_scale: f64,
    monitors: &[MonitorInfo],
    preferred_monitor: Option<MonitorInfo>,
    desktop_workarea: Option<ScreenRect>,
) -> ResolvedGeometry {
    let base_sf = sanitize_scale(fallback_scale, 1.0);
    let workareas: Vec<(ScreenRect, f64)> = monitors
        .iter()
        .copied()
        .filter(|m| m.rect.width > 0 && m.rect.height > 0)
        .map(|m| {
            (
                monitor_workarea(m.rect, desktop_workarea),
                sanitize_scale(m.scale_factor, base_sf),
            )
        })
        .collect();

    let fallback_area = preferred_monitor
        .filter(|m| m.rect.width > 0 && m.rect.height > 0)
        .map(|m| {
            (
                monitor_workarea(m.rect, desktop_workarea),
                sanitize_scale(m.scale_factor, base_sf),
            )
        })
        .or_else(|| workareas.first().copied())
        .or_else(|| {
            desktop_workarea
                .filter(|w| w.width > 0 && w.height > 0)
                .map(|w| (w, base_sf))
        });

    if let Some(geom) = saved
        && let Some((gx, gy)) = geom.pos
    {
        // Pick the monitor workarea with the largest visible overlap using that monitor's DPI.
        let best_area = workareas
            .iter()
            .copied()
            .filter_map(|(area, sf)| {
                let pad = sanitize_frame_pad(frame_pad, area, sf);
                let outer_rect = ScreenRect {
                    x: gx,
                    y: gy,
                    width: geom.width.saturating_add(pad.0),
                    height: geom.height.saturating_add(pad.1),
                };
                let min_vis_w = (f64::from(MIN_VISIBLE_W_LOGICAL) * sf).round().max(80.0) as u32;
                let min_vis_h = (f64::from(MIN_VISIBLE_H_LOGICAL) * sf).round().max(48.0) as u32;
                let overlap = outer_rect.intersect(area)?;
                if overlap.width >= min_vis_w && overlap.height >= min_vis_h {
                    Some((
                        area,
                        sf,
                        pad,
                        u64::from(overlap.width) * u64::from(overlap.height),
                    ))
                } else {
                    None
                }
            })
            .max_by_key(|(_, _, _, px)| *px)
            .map(|(area, sf, pad, _)| (area, sf, pad));

        if let Some((area, sf, pad)) = best_area {
            let (cw, ch) = clamp_inner_to_area(geom.width, geom.height, pad, area, sf);
            let outer_w = cw.saturating_add(pad.0);
            let outer_h = ch.saturating_add(pad.1);
            // Keep the titlebar reachable (top >= area.y) and horizontally inside the workarea.
            let max_x = area.right() - i64::from(outer_w);
            let max_y = area.bottom() - i64::from(outer_h);
            let cx = if max_x >= i64::from(area.x) {
                i64::from(gx).clamp(i64::from(area.x), max_x) as i32
            } else {
                area.x
            };
            let cy = if max_y >= i64::from(area.y) {
                i64::from(gy).clamp(i64::from(area.y), max_y) as i32
            } else {
                area.y
            };
            return ResolvedGeometry {
                geometry: WindowGeometry {
                    pos: Some((cx, cy)),
                    width: cw,
                    height: ch,
                },
                was_centered: false,
                size_changed: cw != current_inner.0 || ch != current_inner.1,
            };
        }
    }

    // No monitor or workarea info available: never overwrite saved position with (0, 0),
    // but still apply any saved non-default size.
    let Some((area, sf)) = fallback_area else {
        let geometry = match saved {
            Some(g) => WindowGeometry {
                pos: g.pos,
                width: g.width.clamp(MIN_WINDOW_DIM, MAX_WINDOW_DIM),
                height: g.height.clamp(MIN_WINDOW_DIM, MAX_WINDOW_DIM),
            },
            None => WindowGeometry {
                pos: None,
                width: current_inner.0.clamp(1, MAX_WINDOW_DIM),
                height: current_inner.1.clamp(1, MAX_WINDOW_DIM),
            },
        };
        return ResolvedGeometry {
            geometry,
            was_centered: false,
            size_changed: geometry.width != current_inner.0 || geometry.height != current_inner.1,
        };
    };

    let base_w = saved.map(|g| g.width).unwrap_or(current_inner.0);
    let base_h = saved.map(|g| g.height).unwrap_or(current_inner.1);
    let pad = sanitize_frame_pad(frame_pad, area, sf);
    let (cw, ch) = clamp_inner_to_area(base_w, base_h, pad, area, sf);
    let (cx, cy) = center_in_rect(area, cw.saturating_add(pad.0), ch.saturating_add(pad.1));
    ResolvedGeometry {
        geometry: WindowGeometry {
            pos: Some((cx, cy)),
            width: cw,
            height: ch,
        },
        was_centered: true,
        size_changed: cw != current_inner.0 || ch != current_inner.1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(x: i32, y: i32, width: u32, height: u32, scale_factor: f64) -> MonitorInfo {
        MonitorInfo {
            rect: ScreenRect {
                x,
                y,
                width,
                height,
            },
            scale_factor,
        }
    }

    #[test]
    fn first_launch_centers_inside_single_monitor_workarea_excluding_taskbar() {
        let m = mon(0, 0, 1920, 1080, 1.0);
        let workarea = ScreenRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let res = resolve_initial_geometry(
            None,
            (1040, 712),
            (16, 39),
            1.0,
            &[m],
            Some(m),
            Some(workarea),
        );
        assert!(res.was_centered);
        assert!(!res.size_changed);
        assert_eq!(
            res.geometry,
            WindowGeometry {
                pos: Some(((1920 - 1056) / 2, (1040 - 751) / 2)),
                width: 1040,
                height: 712,
            }
        );
    }

    #[test]
    fn saved_geometry_inside_monitor_is_restored_without_drift() {
        let m = mon(0, 0, 1920, 1080, 1.0);
        let workarea = ScreenRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let saved = WindowGeometry {
            pos: Some((180, 95)),
            width: 1200,
            height: 800,
        };
        let res = resolve_initial_geometry(
            Some(saved),
            (1200, 800),
            (0, 0),
            1.0,
            &[m],
            Some(m),
            Some(workarea),
        );
        assert!(!res.was_centered);
        assert!(!res.size_changed);
        assert_eq!(res.geometry, saved);
    }

    #[test]
    fn disconnected_monitor_saved_position_falls_back_to_primary_center() {
        let primary = mon(0, 0, 1920, 1080, 1.0);
        let saved_on_second_screen = WindowGeometry {
            pos: Some((2200, 120)),
            width: 1100,
            height: 740,
        };
        let res = resolve_initial_geometry(
            Some(saved_on_second_screen),
            (1100, 740),
            (0, 0),
            1.0,
            &[primary],
            Some(primary),
            Some(ScreenRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1040,
            }),
        );
        assert!(res.was_centered);
        assert_eq!(
            res.geometry,
            WindowGeometry {
                pos: Some(((1920 - 1100) / 2, (1040 - 740) / 2)),
                width: 1100,
                height: 740,
            }
        );
    }

    #[test]
    fn oversized_and_clipped_saved_geometry_clamps_inside_workarea() {
        let small = mon(0, 0, 1366, 768, 1.0);
        let workarea = ScreenRect {
            x: 0,
            y: 32,
            width: 1366,
            height: 736,
        };
        let saved = WindowGeometry {
            pos: Some((500, 0)),
            width: 1600,
            height: 900,
        };
        let res = resolve_initial_geometry(
            Some(saved),
            (1600, 900),
            (16, 39),
            1.0,
            &[small],
            Some(small),
            Some(workarea),
        );
        assert!(!res.was_centered);
        assert!(res.size_changed);
        assert_eq!(
            res.geometry,
            WindowGeometry {
                pos: Some((0, 32)),
                width: 1366 - 16,
                height: 736 - 39,
            }
        );
    }

    #[test]
    fn dual_monitor_workarea_intersection_never_centers_across_bezel() {
        let left = mon(0, 0, 1920, 1080, 1.0);
        let right = mon(1920, 0, 1920, 1080, 1.0);
        let combined_wa = ScreenRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 1040,
        };
        let res = resolve_initial_geometry(
            None,
            (1040, 712),
            (0, 0),
            1.0,
            &[left, right],
            Some(left),
            Some(combined_wa),
        );
        assert!(res.was_centered);
        assert_eq!(
            res.geometry.pos,
            Some(((1920 - 1040) / 2, (1040 - 712) / 2))
        );
    }

    #[test]
    fn negative_monitor_coords_and_mixed_dpi_use_target_monitor_scale() {
        let primary_2x = mon(0, 0, 3840, 2160, 2.0);
        let left_1x = mon(-1920, -100, 1920, 1080, 1.0);
        let saved_on_left = WindowGeometry {
            pos: Some((-1600, 50)),
            width: 1040,
            height: 712,
        };
        // Even though initial fallback_scale is 2.0 (primary), left_1x uses 1.0 so size stays 1040x712.
        let res = resolve_initial_geometry(
            Some(saved_on_left),
            (1040, 712),
            (0, 0),
            2.0,
            &[primary_2x, left_1x],
            Some(primary_2x),
            None,
        );
        assert!(!res.was_centered);
        assert!(!res.size_changed);
        assert_eq!(res.geometry, saved_on_left);
    }

    #[test]
    fn straddling_window_picks_largest_overlap_and_tiny_sliver_re_centers() {
        let left = mon(0, 0, 1920, 1080, 1.0);
        let right = mon(1920, 0, 1920, 1080, 1.0);
        let straddle = WindowGeometry {
            pos: Some((1500, 100)), // 420px on left, 620px on right
            width: 1040,
            height: 712,
        };
        let res = resolve_initial_geometry(
            Some(straddle),
            (1040, 712),
            (0, 0),
            1.0,
            &[left, right],
            Some(left),
            None,
        );
        assert!(!res.was_centered);
        assert_eq!(res.geometry.pos, Some((1920, 100)));

        let sliver = WindowGeometry {
            pos: Some((1850, 100)), // only 70px visible on single 1920px monitor (< 160)
            width: 1040,
            height: 712,
        };
        let res_sliver = resolve_initial_geometry(
            Some(sliver),
            (1040, 712),
            (0, 0),
            1.0,
            &[left],
            Some(left),
            None,
        );
        assert!(res_sliver.was_centered);
    }

    #[test]
    fn small_monitor_and_empty_monitors_behave_safely() {
        let tiny = mon(0, 0, 800, 480, 1.0);
        let res_tiny =
            resolve_initial_geometry(None, (1040, 712), (0, 0), 1.0, &[tiny], Some(tiny), None);
        assert!(res_tiny.was_centered);
        assert_eq!(res_tiny.geometry.width, 800);
        assert_eq!(res_tiny.geometry.height, 480);

        let saved = WindowGeometry {
            pos: Some((300, 200)),
            width: 1200,
            height: 800,
        };
        let res_empty_saved =
            resolve_initial_geometry(Some(saved), (1040, 712), (0, 0), 1.0, &[], None, None);
        assert!(!res_empty_saved.was_centered);
        assert!(res_empty_saved.size_changed);
        assert_eq!(res_empty_saved.geometry, saved);

        let res_empty_none =
            resolve_initial_geometry(None, (1040, 712), (0, 0), 1.0, &[], None, None);
        assert_eq!(res_empty_none.geometry.pos, None);
    }

    #[test]
    fn snapshot_preserves_maximized_when_minimized_and_supports_wayland_size_only() {
        let initial = WindowGeometry {
            pos: Some((150, 120)),
            width: 1100,
            height: 750,
        };
        let mut geom = Some(initial);
        let mut max = false;

        // Maximize preserves normal bounds.
        apply_window_snapshot(
            WindowSnapshot {
                outer_pos: Some((-8, -8)),
                inner_size: (1920, 1040),
                maximized: true,
                minimized: false,
                fullscreen: false,
            },
            &mut geom,
            &mut max,
        );
        assert!(max);
        assert_eq!(geom, Some(initial));

        // Minimize of a maximized window (where winit reports maximized=false) must keep max=true.
        apply_window_snapshot(
            WindowSnapshot {
                outer_pos: Some((-32000, -32000)),
                inner_size: (0, 0),
                maximized: false,
                minimized: true,
                fullscreen: false,
            },
            &mut geom,
            &mut max,
        );
        assert!(max);
        assert_eq!(geom, Some(initial));

        // Fullscreen also leaves saved state untouched.
        apply_window_snapshot(
            WindowSnapshot {
                outer_pos: Some((0, 0)),
                inner_size: (1920, 1080),
                maximized: false,
                minimized: false,
                fullscreen: true,
            },
            &mut geom,
            &mut max,
        );
        assert!(max);
        assert_eq!(geom, Some(initial));

        // Unmaximize + Wayland resize (outer_pos=None) updates size while retaining old pos.
        apply_window_snapshot(
            WindowSnapshot {
                outer_pos: None,
                inner_size: (1300, 860),
                maximized: false,
                minimized: false,
                fullscreen: false,
            },
            &mut geom,
            &mut max,
        );
        assert!(!max);
        assert_eq!(
            geom,
            Some(WindowGeometry {
                pos: Some((150, 120)),
                width: 1300,
                height: 860,
            })
        );
    }

    #[test]
    fn corrupt_wm_frame_pad_cannot_squash_window_to_top_edge() {
        let m = mon(0, 0, 1920, 1080, 1.0);
        let workarea = ScreenRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let saved = WindowGeometry {
            pos: Some((440, 164)),
            width: 1040,
            height: 712,
        };
        // `(880, 368)` isolates `pad > max_pad` (`368 * 2 < 1040`).
        for bogus_pad in [(0, 1080), (0, 1040), (1920, 0), (1000, 1000), (880, 368)] {
            let res = resolve_initial_geometry(
                Some(saved),
                (1040, 712),
                bogus_pad,
                1.0,
                &[m],
                Some(m),
                Some(workarea),
            );
            assert_eq!(
                res.geometry, saved,
                "bogus frame_pad {bogus_pad:?} must not squash or pin window to y=0"
            );
        }

        // First-launch fallback centering also rejects bogus frame_pad.
        let res_centered = resolve_initial_geometry(
            None,
            (1040, 712),
            (0, 1080),
            1.0,
            &[m],
            Some(m),
            Some(workarea),
        );
        assert!(res_centered.was_centered);
        assert_eq!(res_centered.geometry, saved);

        // Legitimate HiDPI 2.0x SSD borders `(32, 78)` are preserved.
        let m2 = mon(0, 0, 3840, 2160, 2.0);
        let res_hidpi_ssd =
            resolve_initial_geometry(None, (2080, 1424), (32, 78), 2.0, &[m2], Some(m2), None);
        assert!(res_hidpi_ssd.was_centered);
        assert_eq!(
            res_hidpi_ssd.geometry.pos,
            Some(((3840 - (2080 + 32)) / 2, (2160 - (1424 + 78)) / 2))
        );
    }
}
