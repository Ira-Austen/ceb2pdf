use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::rc::Rc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use slint::ComponentHandle;
use slint::winit_030::{
    EventResult, WinitWindowAccessor, winit::event::WindowEvent, winit::window::ResizeDirection,
    winit::window::Theme as WinitTheme,
};

use crate::app_state::{AppState, apply_theme, enqueue_reader_open};
use crate::{AppWindow, file_assoc, reader};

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
                let maximized = win.is_maximized();
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_is_maximized(maximized);
                }
                #[cfg(target_os = "linux")]
                if use_custom_titlebar {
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
                let _ = (new_size, use_custom_titlebar);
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
                        let maximized = win.is_maximized();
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

pub fn wire_window_controls(ui: &AppWindow) {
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
                    next_state = !win.is_maximized();
                    win.set_maximized(next_state);
                });
                ui.set_is_maximized(next_state);
            }
        });
    }
    ui.on_close_window(|| {
        let _ = slint::quit_event_loop();
    });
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
            ui.set_is_maximized(win.is_maximized());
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
                    if use_custom_titlebar {
                        let sz = win.inner_size();
                        let sf = win.scale_factor();
                        let maximized = win.is_maximized();
                        if let Ok(mut k) = corner_key_init.lock() {
                            *k = (sz.width, sz.height, (sf * 100.0).round() as u16, maximized);
                        }
                        crate::linux_desktop::apply_x11_window_corners(
                            id, sz.width, sz.height, sf, maximized,
                        );
                    }
                    crate::linux_watchers::start_x11_unfocused_input_bridge(
                        id,
                        Arc::clone(&input_state_init),
                        ui_weak_init.clone(),
                    );
                }
                id
            };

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
                let _ = use_custom_titlebar;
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
