use std::path::PathBuf;
use std::rc::Rc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use slint::winit_030::{
    EventResult, WinitWindowAccessor, winit::dpi::PhysicalPosition, winit::event::WindowEvent,
    winit::window::ResizeDirection, winit::window::Theme as WinitTheme,
    winit::window::Window as WinitWindow,
};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::app_state::{AppState, apply_theme, enqueue_reader_open};
use crate::window_geometry::{
    MonitorInfo, ScreenRect, WindowSnapshot, apply_window_snapshot, resolve_initial_geometry,
};
use crate::{AppWindow, file_assoc, reader};

fn read_live_maximized(
    ww: &WinitWindow,
    ui: Option<&AppWindow>,
    slint_win: Option<&slint::Window>,
    use_custom_titlebar: bool,
) -> bool {
    // Avoid `winit#4071`: calling `is_maximized()` on a borderless macOS NSWindow mutates its
    // style mask temporarily and shifts the window below the menu bar.
    #[cfg(target_os = "macos")]
    if use_custom_titlebar {
        return ui
            .map(AppWindow::get_is_maximized)
            .or_else(|| slint_win.map(slint::Window::is_maximized))
            .unwrap_or(false);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (ui, slint_win, use_custom_titlebar);
    ww.is_maximized()
}

fn read_window_position(ww: &WinitWindow, use_custom_titlebar: bool) -> Option<(i32, i32)> {
    // On Linux X11 with frameless CSD, `outer_position()` invokes `winit`'s
    // `get_frame_extents_heuristic()` which can climb parent containers before
    // `deepin-kwin` settles `_NET_FRAME_EXTENTS`; `inner_position()` uses direct
    // `XTranslateCoordinates` and matches the borderless frame exactly.
    #[cfg(target_os = "linux")]
    if use_custom_titlebar {
        return ww.inner_position().ok().map(|p| (p.x, p.y));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = use_custom_titlebar;
    ww.outer_position().ok().map(|p| (p.x, p.y))
}

fn sample_window_snapshot(
    ww: &WinitWindow,
    ui: Option<&AppWindow>,
    slint_win: Option<&slint::Window>,
    use_custom_titlebar: bool,
) -> WindowSnapshot {
    let minimized = ww.is_minimized().unwrap_or(false);
    let fullscreen = ww.fullscreen().is_some();
    let maximized = if minimized {
        false
    } else {
        read_live_maximized(ww, ui, slint_win, use_custom_titlebar)
    };
    let inner = ww.inner_size();
    let outer_pos = read_window_position(ww, use_custom_titlebar);
    WindowSnapshot {
        outer_pos,
        inner_size: (inner.width, inner.height),
        maximized,
        minimized,
        fullscreen,
    }
}

fn schedule_geometry_capture(
    timer: &Rc<Timer>,
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<Mutex<AppState>>,
    use_custom_titlebar: bool,
) {
    let weak = ui_weak.clone();
    let st_arc = Arc::clone(state);
    timer.start(
        TimerMode::SingleShot,
        Duration::from_millis(150),
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut st = st_arc.lock().unwrap();
            if !st.geometry_ready || st.geometry_saved_on_close {
                return;
            }
            let mut snap = None;
            let _ = ui.window().with_winit_window(|ww| {
                snap = Some(sample_window_snapshot(
                    ww,
                    Some(&ui),
                    Some(ui.window()),
                    use_custom_titlebar,
                ));
            });
            if let Some(s) = snap {
                let st_ref = &mut *st;
                apply_window_snapshot(s, &mut st_ref.window_geometry, &mut st_ref.window_maximized);
            }
        },
    );
}

fn persist_window_geometry_on_close(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    use_custom_titlebar: bool,
    sample_live: bool,
) {
    let cfg = {
        let mut st = state.lock().unwrap();
        if st.geometry_saved_on_close {
            return;
        }
        if sample_live && st.geometry_ready {
            let mut snap = None;
            let _ = ui.window().with_winit_window(|ww| {
                snap = Some(sample_window_snapshot(
                    ww,
                    Some(ui),
                    Some(ui.window()),
                    use_custom_titlebar,
                ));
            });
            if let Some(s) = snap {
                let st_ref = &mut *st;
                apply_window_snapshot(s, &mut st_ref.window_geometry, &mut st_ref.window_maximized);
            }
        }
        st.geometry_saved_on_close = true;
        crate::app_state::build_config(ui, &st)
    };
    crate::app_state::save_config_and_update_ui(ui, &cfg);
}

pub struct WindowEventDeps {
    pub state: Arc<Mutex<AppState>>,
    #[cfg(target_os = "linux")]
    pub x11_win_id: Arc<AtomicU32>,
    #[cfg(target_os = "linux")]
    pub theme_probe_busy: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    pub icon_reapply_redraw: Arc<AtomicU8>,
    #[cfg(target_os = "linux")]
    pub icon_reapply_focus: Arc<AtomicU8>,
    pub use_custom_titlebar: bool,
    #[cfg(target_os = "linux")]
    pub linux_assets: Arc<crate::linux_desktop::DesktopAssets>,
    #[cfg(target_os = "linux")]
    pub x11_input_state: Arc<crate::linux_watchers::X11UnfocusedInputState>,
    #[cfg(target_os = "linux")]
    pub theme_watcher_slot:
        Rc<std::cell::RefCell<Option<crate::linux_watchers::ThemeWatcherGuard>>>,
    #[cfg(target_os = "linux")]
    pub last_corner_key: Arc<Mutex<(u32, u32, u16, bool)>>,
}

pub fn wire_winit_window_events<F>(ui: &AppWindow, deps: &WindowEventDeps, enqueue_paths: F)
where
    F: Fn(Vec<PathBuf>) + Clone + 'static,
{
    let state_ev = Arc::clone(&deps.state);
    let ui_weak = ui.as_weak();
    let use_custom_titlebar = deps.use_custom_titlebar;
    let geom_timer = Rc::new(Timer::default());
    #[cfg(target_os = "linux")]
    let (x11_ev, redraw_cnt, focus_cnt, assets_ev, probe_busy_ev, input_state_ev, corner_key_ev) = (
        Arc::clone(&deps.x11_win_id),
        Arc::clone(&deps.icon_reapply_redraw),
        Arc::clone(&deps.icon_reapply_focus),
        Arc::clone(&deps.linux_assets),
        Arc::clone(&deps.theme_probe_busy),
        Arc::clone(&deps.x11_input_state),
        Arc::clone(&deps.last_corner_key),
    );
    ui.window().on_winit_window_event(move |win, event| {
        match event {
            WindowEvent::Resized(new_size) => {
                let ui_opt = ui_weak.upgrade();
                let (maximized, minimized) = win
                    .with_winit_window(|ww| {
                        let min = ww.is_minimized().unwrap_or(false);
                        let max = if min {
                            false
                        } else {
                            read_live_maximized(ww, ui_opt.as_ref(), Some(win), use_custom_titlebar)
                        };
                        (max, min)
                    })
                    .unwrap_or_else(|| (win.is_maximized(), win.is_minimized()));
                if !minimized && let Some(ui) = ui_opt {
                    ui.set_is_maximized(maximized);
                }
                schedule_geometry_capture(&geom_timer, &ui_weak, &state_ev, use_custom_titlebar);
                #[cfg(target_os = "linux")]
                if use_custom_titlebar && !minimized {
                    let id = x11_ev.load(Ordering::Relaxed);
                    if id != 0 {
                        let sf = f64::from(win.scale_factor());
                        let key = (
                            new_size.width,
                            new_size.height,
                            (sf * 100.0).round() as u16,
                            maximized,
                        );
                        let changed = corner_key_ev
                            .lock()
                            .map(|mut k| {
                                if *k != key {
                                    *k = key;
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if changed {
                            crate::linux_desktop::apply_x11_window_corners(
                                id,
                                new_size.width,
                                new_size.height,
                                sf,
                                maximized,
                            );
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                let _ = new_size;
            }
            WindowEvent::Moved(_) => {
                schedule_geometry_capture(&geom_timer, &ui_weak, &state_ev, use_custom_titlebar);
            }
            WindowEvent::CloseRequested => {
                geom_timer.stop();
                if let Some(ui) = ui_weak.upgrade() {
                    persist_window_geometry_on_close(&ui, &state_ev, use_custom_titlebar, true);
                }
            }
            WindowEvent::Destroyed => {
                geom_timer.stop();
                if let Some(ui) = ui_weak.upgrade() {
                    persist_window_geometry_on_close(&ui, &state_ev, use_custom_titlebar, false);
                }
            }
            WindowEvent::HoveredFile(path) => {
                log_debug!("dnd", "HoveredFile: {}", path.display());
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_is_dragging_file(true);
                }
            }
            WindowEvent::HoveredFileCancelled => {
                log_debug!("dnd", "HoveredFileCancelled");
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_is_dragging_file(false);
                }
            }
            WindowEvent::DroppedFile(path) => {
                log_info!("dnd", "DroppedFile: {}", path.display());
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_is_dragging_file(false);
                    if ui.get_app_mode() == 1
                        && path.is_file()
                        && reader::is_supported_reader_ext(path)
                    {
                        let p = path.clone();
                        let weak_r = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak_r.upgrade() {
                                enqueue_reader_open(vec![p]);
                                u.invoke_reader_drain_pending_opens();
                            }
                        });
                    } else {
                        ui.set_app_mode(0);
                        ui.set_active_tab(0);
                        enqueue_paths(vec![path.clone()]);
                    }
                }
            }
            WindowEvent::ThemeChanged(winit_theme) => {
                let is_dark = matches!(winit_theme, WinitTheme::Dark);
                log_info!("theme", "OS ThemeChanged: {:?}", winit_theme);
                let mode = {
                    let mut st = state_ev.lock().unwrap();
                    st.system_dark = is_dark;
                    st.theme_mode
                };
                if mode == 0
                    && let Some(ui) = ui_weak.upgrade()
                {
                    #[cfg(target_os = "linux")]
                    apply_theme(&ui, 0, is_dark, x11_ev.load(Ordering::Relaxed), &assets_ev);
                    #[cfg(not(target_os = "linux"))]
                    ui.global::<crate::Theme>().set_dark_mode(is_dark);
                }
            }
            #[cfg(target_os = "linux")]
            WindowEvent::RedrawRequested => {
                let id = x11_ev.load(Ordering::Relaxed);
                if id != 0 && redraw_cnt.fetch_add(1, Ordering::Relaxed) < 2 {
                    crate::linux_desktop::apply_x11_window_properties(id, &assets_ev, false);
                }
            }
            #[cfg(target_os = "linux")]
            WindowEvent::CursorMoved { .. } => {
                input_state_ev.mark_winit_move();
            }
            #[cfg(target_os = "linux")]
            WindowEvent::MouseWheel { delta, .. } => {
                use slint::winit_030::winit::event::MouseScrollDelta;
                let nonzero = match delta {
                    MouseScrollDelta::LineDelta(x, y) => *x != 0.0 || *y != 0.0,
                    MouseScrollDelta::PixelDelta(p) => p.x != 0.0 || p.y != 0.0,
                };
                if nonzero {
                    input_state_ev.mark_winit_wheel();
                }
            }
            #[cfg(target_os = "linux")]
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                input_state_ev.set_scale_factor(*scale_factor as f32);
                if use_custom_titlebar {
                    let id = x11_ev.load(Ordering::Relaxed);
                    if id != 0 {
                        let sz = win.size();
                        let ui_opt = ui_weak.upgrade();
                        let maximized = win
                            .with_winit_window(|ww| {
                                read_live_maximized(
                                    ww,
                                    ui_opt.as_ref(),
                                    Some(win),
                                    use_custom_titlebar,
                                )
                            })
                            .unwrap_or_else(|| win.is_maximized());
                        let key = (
                            sz.width,
                            sz.height,
                            (*scale_factor * 100.0).round() as u16,
                            maximized,
                        );
                        let changed = corner_key_ev
                            .lock()
                            .map(|mut k| {
                                if *k != key {
                                    *k = key;
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if changed {
                            crate::linux_desktop::apply_x11_window_corners(
                                id,
                                sz.width,
                                sz.height,
                                *scale_factor,
                                maximized,
                            );
                        }
                    }
                }
            }
            #[cfg(target_os = "linux")]
            WindowEvent::Focused(false) => {
                input_state_ev.set_focused(false);
            }
            #[cfg(target_os = "linux")]
            WindowEvent::Focused(true) => {
                input_state_ev.set_focused(true);
                let id = x11_ev.load(Ordering::Relaxed);
                let (mode, sys_dark) = {
                    let st = state_ev.lock().unwrap();
                    (st.theme_mode, st.system_dark)
                };
                if id != 0 && focus_cnt.fetch_add(1, Ordering::Relaxed) < 2 {
                    crate::linux_desktop::apply_x11_window_properties(id, &assets_ev, false);
                    let is_dark = match mode {
                        1 => false,
                        2 => true,
                        _ => sys_dark,
                    };
                    crate::linux_desktop::apply_x11_titlebar_theme(id, mode, is_dark, &assets_ev);
                }
                if mode == 0
                    && probe_busy_ev
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    let st_bg = Arc::clone(&state_ev);
                    let weak_bg = ui_weak.clone();
                    let x11_bg = Arc::clone(&x11_ev);
                    let assets_bg = Arc::clone(&assets_ev);
                    let busy_bg = Arc::clone(&probe_busy_ev);
                    thread::spawn(move || {
                        let detected_dark = crate::linux_desktop::detect_system_dark();
                        busy_bg.store(false, Ordering::SeqCst);
                        let _ = slint::invoke_from_event_loop(move || {
                            let changed = {
                                let mut st = st_bg.lock().unwrap();
                                if st.theme_mode == 0 && st.system_dark != detected_dark {
                                    let prev = st.system_dark;
                                    st.system_dark = detected_dark;
                                    Some(prev)
                                } else {
                                    None
                                }
                            };
                            if let Some(prev) = changed {
                                log_info!(
                                    "theme",
                                    "focus hot-sync: system dark changed {} -> {}",
                                    prev,
                                    detected_dark
                                );
                                if let Some(ui) = weak_bg.upgrade() {
                                    apply_theme(
                                        &ui,
                                        0,
                                        detected_dark,
                                        x11_bg.load(Ordering::Relaxed),
                                        &assets_bg,
                                    );
                                }
                            }
                        });
                    });
                }
            }
            #[cfg(not(target_os = "linux"))]
            WindowEvent::Focused(true) => {
                if let Some(winit_theme) = win.with_winit_window(|ww| ww.theme()).flatten() {
                    let detected_dark = matches!(winit_theme, WinitTheme::Dark);
                    let changed = {
                        let mut st = state_ev.lock().unwrap();
                        if st.theme_mode == 0 && st.system_dark != detected_dark {
                            let prev = st.system_dark;
                            st.system_dark = detected_dark;
                            Some(prev)
                        } else {
                            None
                        }
                    };
                    if let Some(prev) = changed {
                        log_info!(
                            "theme",
                            "focus hot-sync: system dark changed {} -> {}",
                            prev,
                            detected_dark
                        );
                        if let Some(ui) = ui_weak.upgrade() {
                            apply_theme(&ui, 0, detected_dark);
                        }
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

pub fn wire_window_controls(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    use_custom_titlebar: bool,
) {
    {
        let ui_weak = ui.as_weak();
        ui.on_drag_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_resize_window(move |dir| {
            let rd = match dir {
                0 => ResizeDirection::North,
                1 => ResizeDirection::South,
                2 => ResizeDirection::West,
                3 => ResizeDirection::East,
                4 => ResizeDirection::NorthWest,
                5 => ResizeDirection::NorthEast,
                6 => ResizeDirection::SouthWest,
                7 => ResizeDirection::SouthEast,
                _ => return,
            };
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    let _ = win.drag_resize_window(rd);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    win.set_minimized(true);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_maximize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut next_state = false;
                let _ = ui.window().with_winit_window(|win| {
                    next_state = !read_live_maximized(win, Some(&ui), None, use_custom_titlebar);
                    win.set_maximized(next_state);
                });
                ui.set_is_maximized(next_state);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state_close = Arc::clone(state);
        ui.on_close_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                persist_window_geometry_on_close(&ui, &state_close, use_custom_titlebar, true);
            }
            let _ = slint::quit_event_loop();
        });
    }
}

pub fn spawn_initial_window_setup(ui: &AppWindow, deps: &WindowEventDeps) {
    // Probe OS file associations off the UI thread so startup never stalls on registry/lsregister/XDG.
    {
        let ui_weak_assoc = ui.as_weak();
        thread::spawn(move || {
            let status = file_assoc::probe_status();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak_assoc.upgrade() {
                    crate::app_state::sync_assoc_status(&ui, &status);
                }
            });
        });
    }

    let state_init = Arc::clone(&deps.state);
    let ui_weak_init = ui.as_weak();
    let use_custom_titlebar = deps.use_custom_titlebar;
    #[cfg(target_os = "linux")]
    let (x11_init, assets_init, input_state_init, watcher_slot_init, corner_key_init) = (
        Arc::clone(&deps.x11_win_id),
        Arc::clone(&deps.linux_assets),
        Arc::clone(&deps.x11_input_state),
        Rc::clone(&deps.theme_watcher_slot),
        Arc::clone(&deps.last_corner_key),
    );
    let _ = slint::spawn_local(async move {
        let Some(ui) = ui_weak_init.upgrade() else {
            return;
        };
        if let Ok(win) = ui.window().winit_window().await {
            #[cfg(target_os = "linux")]
            input_state_init.set_scale_factor(win.scale_factor() as f32);
            #[cfg(target_os = "linux")]
            let initial_theme = win.theme();
            #[cfg(not(target_os = "linux"))]
            let is_dark = matches!(win.theme(), Some(WinitTheme::Dark));

            #[cfg(target_os = "linux")]
            let xid = {
                let id = crate::linux_desktop::x11_window_id(&win).unwrap_or(0);
                x11_init.store(id, Ordering::Relaxed);
                log_info!("window", "underlying x11_window_id=0x{:x}", id);
                if id != 0 {
                    crate::linux_desktop::apply_x11_window_properties(id, &assets_init, true);
                    crate::linux_watchers::start_x11_unfocused_input_bridge(
                        id,
                        Arc::clone(&input_state_init),
                        ui_weak_init.clone(),
                    );
                }
                id
            };

            let monitor_info = |m: slint::winit_030::winit::monitor::MonitorHandle| {
                let pos = m.position();
                let sz = m.size();
                MonitorInfo {
                    rect: ScreenRect {
                        x: pos.x,
                        y: pos.y,
                        width: sz.width,
                        height: sz.height,
                    },
                    scale_factor: m.scale_factor(),
                }
            };
            let monitors: Vec<MonitorInfo> = win.available_monitors().map(monitor_info).collect();
            let preferred_monitor = win
                .current_monitor()
                .or_else(|| win.primary_monitor())
                .or_else(|| win.available_monitors().next())
                .map(monitor_info);
            let inner = win.inner_size();
            let frame_pad = if use_custom_titlebar {
                (0, 0)
            } else {
                let outer = win.outer_size();
                (
                    outer.width.saturating_sub(inner.width),
                    outer.height.saturating_sub(inner.height),
                )
            };
            let sf = win.scale_factor();
            #[cfg(target_os = "linux")]
            let desktop_workarea = if xid != 0 {
                crate::linux_desktop::x11_workarea()
            } else {
                None
            };
            #[cfg(not(target_os = "linux"))]
            let desktop_workarea: Option<ScreenRect> = None;

            let (saved_geom, saved_max) = {
                let st = state_init.lock().unwrap();
                (st.window_geometry, st.window_maximized)
            };
            let resolved = resolve_initial_geometry(
                saved_geom,
                (inner.width, inner.height),
                frame_pad,
                sf,
                &monitors,
                preferred_monitor,
                desktop_workarea,
            );
            if resolved.size_changed {
                ui.window().set_size(slint::PhysicalSize::new(
                    resolved.geometry.width,
                    resolved.geometry.height,
                ));
            }
            if let Some((tx, ty)) = resolved.geometry.pos {
                let target_pos = PhysicalPosition::new(tx, ty);
                if read_window_position(&win, use_custom_titlebar) != Some((tx, ty)) {
                    win.set_outer_position(target_pos);
                }
            }
            log_debug!(
                "window",
                "geometry inputs: inner={}x{} frame_pad={:?} sf={} workarea={:?}",
                inner.width,
                inner.height,
                frame_pad,
                sf,
                desktop_workarea
            );
            log_info!(
                "window",
                "initial geometry: saved={:?} resolved={:?} centered={} maximized={}",
                saved_geom,
                resolved.geometry,
                resolved.was_centered,
                saved_max
            );
            {
                let mut st = state_init.lock().unwrap();
                st.window_geometry = Some(resolved.geometry);
                st.window_maximized = saved_max;
            }
            let effective_maximized = if saved_max {
                win.set_maximized(true);
                ui.set_is_maximized(true);
                true
            } else {
                let live_max =
                    read_live_maximized(&win, Some(&ui), Some(ui.window()), use_custom_titlebar);
                ui.set_is_maximized(live_max);
                live_max
            };
            // Arm geometry sampling after initial async configure/maximize requests settle.
            let st_arm = Arc::clone(&state_init);
            Timer::single_shot(Duration::from_millis(250), move || {
                if let Ok(mut st) = st_arm.lock() {
                    st.geometry_ready = true;
                }
            });

            #[cfg(target_os = "linux")]
            if xid != 0 && use_custom_titlebar {
                let (cw, ch) = (resolved.geometry.width, resolved.geometry.height);
                if let Ok(mut k) = corner_key_init.lock() {
                    *k = (cw, ch, (sf * 100.0).round() as u16, effective_maximized);
                }
                crate::linux_desktop::apply_x11_window_corners(
                    xid,
                    cw,
                    ch,
                    sf,
                    effective_maximized,
                );
            }
            #[cfg(not(target_os = "linux"))]
            let _ = effective_maximized;

            #[cfg(target_os = "linux")]
            {
                let is_dark_hint = match initial_theme {
                    Some(WinitTheme::Dark) => {
                        log_info!("window", "initial winit theme: Dark");
                        Some(true)
                    }
                    Some(WinitTheme::Light) => {
                        log_info!("window", "initial winit theme: Light");
                        Some(false)
                    }
                    None => None,
                };
                if let Some(is_dark) = is_dark_hint {
                    let mode = {
                        let mut st = state_init.lock().unwrap();
                        st.system_dark = is_dark;
                        st.theme_mode
                    };
                    apply_theme(&ui, mode, is_dark, xid, &assets_init);
                } else {
                    // Run subprocess-based theme probe off the UI thread.
                    let st_probe = Arc::clone(&state_init);
                    let weak_probe = ui_weak_init.clone();
                    let assets_probe = Arc::clone(&assets_init);
                    thread::spawn(move || {
                        let detected = crate::linux_desktop::detect_system_dark();
                        log_info!(
                            "window",
                            "initial winit theme: None -> fallback detect_system_dark={}",
                            detected
                        );
                        let _ = slint::invoke_from_event_loop(move || {
                            let mode = {
                                let mut st = st_probe.lock().unwrap();
                                st.system_dark = detected;
                                st.theme_mode
                            };
                            if let Some(u) = weak_probe.upgrade() {
                                apply_theme(&u, mode, detected, xid, &assets_probe);
                            }
                        });
                    });
                }

                let st_watch = Arc::clone(&state_init);
                let weak_watch = ui_weak_init.clone();
                let x11_watch = Arc::clone(&x11_init);
                let assets_watch = Arc::clone(&assets_init);
                let guard = crate::linux_watchers::start_theme_watcher(
                    is_dark_hint,
                    move |detected_dark| {
                        let st_cb = Arc::clone(&st_watch);
                        let weak_cb = weak_watch.clone();
                        let x11_cb = Arc::clone(&x11_watch);
                        let assets_cb = Arc::clone(&assets_watch);
                        let _ = slint::invoke_from_event_loop(move || {
                            let mode_now = {
                                let mut st = st_cb.lock().unwrap();
                                st.system_dark = detected_dark;
                                st.theme_mode
                            };
                            if mode_now == 0
                                && let Some(u) = weak_cb.upgrade()
                            {
                                apply_theme(
                                    &u,
                                    0,
                                    detected_dark,
                                    x11_cb.load(Ordering::Relaxed),
                                    &assets_cb,
                                );
                            }
                        });
                    },
                );
                *watcher_slot_init.borrow_mut() = Some(guard);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let mode = {
                    let mut st = state_init.lock().unwrap();
                    st.system_dark = is_dark;
                    st.theme_mode
                };
                apply_theme(&ui, mode, is_dark);
            }
        }
    });
}
