//! Background Linux desktop watchers for:
//! 1. Live system dark/light mode changes even while the window is unfocused
//!    (event-driven `gsettings monitor` / `dbus-monitor`, with a light fallback poll
//!    only when no monitor process is active).
//! 2. Unfocused X11 pointer/wheel fallback bridge via `x11rb` XInput2 so mouse hover
//!    and scroll wheel still work under KWin / `ukui-kwin` / `deepin-kwin` passive grabs.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask};

use crate::linux_desktop;
use crate::xdg_assoc;

/// Keeps theme-watcher child processes alive for the app lifetime and terminates them cleanly on drop.
pub struct ThemeWatcherGuard {
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    children: Arc<Mutex<Vec<(u64, Child)>>>,
}

impl Drop for ThemeWatcherGuard {
    fn drop(&mut self) {
        if let Ok(mut stopped) = self.stop_state.0.lock() {
            *stopped = true;
            self.stop_state.1.notify_all();
        }
        if let Ok(mut guard) = self.children.lock() {
            for (_, mut child) in guard.drain(..) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn is_stopped(stop_state: &(Mutex<bool>, Condvar)) -> bool {
    stop_state.0.lock().map(|g| *g).unwrap_or(true)
}

fn reap_child(children: &Mutex<Vec<(u64, Child)>>, id: u64) {
    let removed = children.lock().ok().and_then(|mut guard| {
        guard
            .iter()
            .position(|(cid, _)| *cid == id)
            .map(|idx| guard.swap_remove(idx).1)
    });
    if let Some(mut child) = removed {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn spawn_monitor_command(
    program: &str,
    args: &[&str],
    next_id: &AtomicU64,
    children: &Arc<Mutex<Vec<(u64, Child)>>>,
    stop_state: &Arc<(Mutex<bool>, Condvar)>,
) -> Option<(u64, std::process::ChildStdout)> {
    if is_stopped(stop_state) {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    {
        let stopped_guard = stop_state.0.lock().unwrap_or_else(|e| e.into_inner());
        if *stopped_guard {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        if let Ok(mut guard) = children.lock() {
            guard.push((id, child));
        } else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    Some((id, stdout))
}

fn gsettings_key_exists(schema: &str, key: &str) -> bool {
    Command::new("gsettings")
        .args(["get", schema, key])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Start event-driven Linux theme watchers (UKUI, Deepin DDE / XDG Portal, GNOME)
/// entirely off the UI thread, with a Condvar-based fallback poll when zero event
/// monitors are active (or on KDE where `kdeglobals` may change without D-Bus signals).
pub fn start_theme_watcher<F>(initial_dark: Option<bool>, on_dark_changed: F) -> ThemeWatcherGuard
where
    F: Fn(bool) + Send + Sync + 'static,
{
    let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
    let children: Arc<Mutex<Vec<(u64, Child)>>> = Arc::new(Mutex::new(Vec::new()));
    let next_child_id = Arc::new(AtomicU64::new(1));
    let last_dark = Arc::new(AtomicBool::new(initial_dark.unwrap_or(false)));
    let probe_lock = Arc::new(Mutex::new(()));
    let active_monitors = Arc::new(AtomicUsize::new(0));
    let callback = Arc::new(on_dark_changed);

    let make_reprober = |last_dark: &Arc<AtomicBool>,
                         probe_lock: &Arc<Mutex<()>>,
                         callback: &Arc<F>,
                         stop_state: &Arc<(Mutex<bool>, Condvar)>| {
        let last_dark = Arc::clone(last_dark);
        let probe_lock = Arc::clone(probe_lock);
        let callback = Arc::clone(callback);
        let stop_state = Arc::clone(stop_state);
        move |source: &'static str| {
            if is_stopped(&stop_state) {
                return;
            }
            let Ok(_guard) = probe_lock.lock() else {
                return;
            };
            if is_stopped(&stop_state) {
                return;
            }
            let detected = linux_desktop::detect_system_dark();
            let prev = last_dark.swap(detected, Ordering::SeqCst);
            if prev != detected {
                log_info!(
                    "theme",
                    "live watcher ({}): system dark changed {} -> {}",
                    source,
                    prev,
                    detected
                );
                callback(detected);
            }
        }
    };

    let init_stop = Arc::clone(&stop_state);
    let init_children = Arc::clone(&children);
    let init_next_id = Arc::clone(&next_child_id);
    let init_active = Arc::clone(&active_monitors);
    let init_last_dark = Arc::clone(&last_dark);
    let init_probe_lock = Arc::clone(&probe_lock);
    let init_callback = Arc::clone(&callback);

    let _ = thread::Builder::new()
        .name("theme-init".to_string())
        .spawn(move || {
            if is_stopped(&init_stop) {
                return;
            }
            if initial_dark.is_none() {
                init_last_dark.store(linux_desktop::detect_system_dark(), Ordering::SeqCst);
            }
            let mut has_kdeglobals = false;
            if let Ok(home) = std::env::var("HOME") {
                has_kdeglobals = std::path::Path::new(&home)
                    .join(".config/kdeglobals")
                    .exists();
            }

            // 1. UKUI (Kylin V10 SP1)
            if linux_desktop::is_ukui_desktop()
                && gsettings_key_exists("org.ukui.style", "style-name")
                && let Some((cid, stdout)) = spawn_monitor_command(
                    "gsettings",
                    &["monitor", "org.ukui.style", "style-name"],
                    &init_next_id,
                    &init_children,
                    &init_stop,
                )
            {
                init_active.fetch_add(1, Ordering::Relaxed);
                let reprobe =
                    make_reprober(&init_last_dark, &init_probe_lock, &init_callback, &init_stop);
                let stop_t = Arc::clone(&init_stop);
                let active_t = Arc::clone(&init_active);
                let children_t = Arc::clone(&init_children);
                let _ = thread::Builder::new()
                    .name("theme-ukui".to_string())
                    .spawn(move || {
                        log_debug!("theme", "started gsettings monitor org.ukui.style style-name");
                        let reader = BufReader::new(stdout);
                        for line in reader.lines() {
                            if is_stopped(&stop_t) {
                                break;
                            }
                            if let Ok(text) = line
                                && !text.trim().is_empty()
                            {
                                reprobe("ukui-gsettings");
                            }
                        }
                        reap_child(&children_t, cid);
                        active_t.fetch_sub(1, Ordering::Relaxed);
                    });
            }

            // 2. UOS / Deepin DDE Appearance & XDG Desktop Portal Settings
            if let Some((cid, stdout)) = spawn_monitor_command(
                "dbus-monitor",
                &[
                    "--session",
                    "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/com/deepin/daemon/Appearance'",
                    "type='signal',interface='org.freedesktop.portal.Settings',member='SettingChanged'",
                ],
                &init_next_id,
                &init_children,
                &init_stop,
            ) {
                init_active.fetch_add(1, Ordering::Relaxed);
                let reprobe =
                    make_reprober(&init_last_dark, &init_probe_lock, &init_callback, &init_stop);
                let stop_t = Arc::clone(&init_stop);
                let active_t = Arc::clone(&init_active);
                let children_t = Arc::clone(&init_children);
                let _ = thread::Builder::new()
                    .name("theme-dbus".to_string())
                    .spawn(move || {
                        log_debug!("theme", "started dbus-monitor for DDE Appearance & XDG Portal");
                        let mut last_probe = Instant::now() - Duration::from_secs(1);
                        let reader = BufReader::new(stdout);
                        for line in reader.lines() {
                            if is_stopped(&stop_t) {
                                break;
                            }
                            let Ok(text) = line else {
                                break;
                            };
                            if text.contains("PropertiesChanged")
                                || text.contains("SettingChanged")
                                || text.contains("GtkTheme")
                                || text.contains("color-scheme")
                            {
                                let now = Instant::now();
                                if now.duration_since(last_probe) >= Duration::from_millis(120) {
                                    last_probe = now;
                                    reprobe("dbus-monitor");
                                }
                            }
                        }
                        reap_child(&children_t, cid);
                        active_t.fetch_sub(1, Ordering::Relaxed);
                    });
            }

            // 3. GNOME / GTK color-scheme
            if gsettings_key_exists("org.gnome.desktop.interface", "color-scheme")
                && let Some((cid, stdout)) = spawn_monitor_command(
                    "gsettings",
                    &["monitor", "org.gnome.desktop.interface", "color-scheme"],
                    &init_next_id,
                    &init_children,
                    &init_stop,
                )
            {
                init_active.fetch_add(1, Ordering::Relaxed);
                let reprobe =
                    make_reprober(&init_last_dark, &init_probe_lock, &init_callback, &init_stop);
                let stop_t = Arc::clone(&init_stop);
                let active_t = Arc::clone(&init_active);
                let children_t = Arc::clone(&init_children);
                let _ = thread::Builder::new()
                    .name("theme-gnome".to_string())
                    .spawn(move || {
                        log_debug!(
                            "theme",
                            "started gsettings monitor org.gnome.desktop.interface color-scheme"
                        );
                        let reader = BufReader::new(stdout);
                        for line in reader.lines() {
                            if is_stopped(&stop_t) {
                                break;
                            }
                            if let Ok(text) = line
                                && !text.trim().is_empty()
                            {
                                reprobe("gnome-gsettings");
                            }
                        }
                        reap_child(&children_t, cid);
                        active_t.fetch_sub(1, Ordering::Relaxed);
                    });
            }

            // Fallback poller sleeping on Condvar (wakes immediately on Drop).
            let reprobe =
                make_reprober(&init_last_dark, &init_probe_lock, &init_callback, &init_stop);
            let mut stopped = init_stop.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut first = true;
            while !*stopped {
                let wait = if first {
                    first = false;
                    Duration::from_millis(1500)
                } else {
                    Duration::from_secs(2)
                };
                let (guard, _) = init_stop
                    .1
                    .wait_timeout(stopped, wait)
                    .unwrap_or_else(|e| e.into_inner());
                stopped = guard;
                if *stopped {
                    break;
                }
                if init_active.load(Ordering::Relaxed) == 0 || has_kdeglobals {
                    drop(stopped);
                    reprobe("fallback-poll");
                    stopped = init_stop.0.lock().unwrap_or_else(|e| e.into_inner());
                }
            }
        });

    ThemeWatcherGuard {
        stop_state,
        children,
    }
}

/// Shared timing/focus state between `winit`'s window event hook and the X11 unfocused input bridge.
pub struct X11UnfocusedInputState {
    start: Instant,
    focused: AtomicBool,
    last_winit_wheel_ms: AtomicU64,
    last_winit_move_ms: AtomicU64,
    scale_factor_bits: AtomicU32,
}

impl X11UnfocusedInputState {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            focused: AtomicBool::new(true),
            last_winit_wheel_ms: AtomicU64::new(0),
            last_winit_move_ms: AtomicU64::new(0),
            scale_factor_bits: AtomicU32::new(1.0f32.to_bits()),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Relaxed);
    }

    pub fn is_focused(&self) -> bool {
        self.focused.load(Ordering::Relaxed)
    }

    pub fn mark_winit_wheel(&self) {
        self.last_winit_wheel_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    pub fn last_winit_wheel_ms(&self) -> u64 {
        self.last_winit_wheel_ms.load(Ordering::Relaxed)
    }

    pub fn mark_winit_move(&self) {
        self.last_winit_move_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    pub fn last_winit_move_ms(&self) -> u64 {
        self.last_winit_move_ms.load(Ordering::Relaxed)
    }

    pub fn set_scale_factor(&self, sf: f32) {
        self.scale_factor_bits
            .store(sf.max(0.5).to_bits(), Ordering::Relaxed);
    }

    pub fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor_bits.load(Ordering::Relaxed)).max(0.5)
    }
}

/// Listen directly on XInput2 for the target X11 window on a separate connection.
///
/// Only forwards wheel/hover events to Slint when the window is unfocused AND `winit`
/// has not already delivered the event (working around `winit 0.30.13` dropping
/// `XIPointerEmulated` Button 4/5 and smooth-scroll valuator resets under KWin grabs).
pub fn start_x11_unfocused_input_bridge(
    win_id: u32,
    input_state: Arc<X11UnfocusedInputState>,
    ui_weak: slint::Weak<crate::AppWindow>,
) {
    let _ = thread::Builder::new()
        .name("x11-unfocused-input".to_string())
        .spawn(move || {
            let (conn, _) = match x11rb::connect(None) {
                Ok(c) => c,
                Err(e) => {
                    log_warn!(
                        "x11_input",
                        "x11rb::connect failed for unfocused input bridge: {}",
                        e
                    );
                    return;
                }
            };

            let xi_cookie = match xinput::xi_query_version(&conn, 2, 2) {
                Ok(c) => c,
                Err(e) => {
                    log_warn!("x11_input", "XIQueryVersion request failed: {}", e);
                    return;
                }
            };
            match xi_cookie.reply() {
                Ok(ver) => {
                    log_debug!(
                        "x11_input",
                        "XInput2 bridge connected for win_id=0x{:x} (XI {}.{})",
                        win_id,
                        ver.major_version,
                        ver.minor_version
                    );
                }
                Err(e) => {
                    log_warn!("x11_input", "XIQueryVersion reply failed: {}", e);
                    return;
                }
            }

            let masks = [xinput::EventMask {
                deviceid: u16::from(xinput::Device::ALL_MASTER),
                mask: vec![
                    xinput::XIEventMask::BUTTON_PRESS
                        | xinput::XIEventMask::MOTION
                        | xinput::XIEventMask::LEAVE,
                ],
            }];
            if let Err(e) = xinput::xi_select_events(&conn, win_id, &masks) {
                log_warn!("x11_input", "XISelectEvents failed: {}", e);
                return;
            }
            let _ = conn.change_window_attributes(
                win_id,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            );
            if let Err(e) = conn.flush() {
                log_warn!("x11_input", "initial X11 flush failed: {}", e);
                return;
            }

            let mut last_bridge_move_ms: u64 = 0;
            let logged_wheel = Arc::new(AtomicBool::new(false));

            loop {
                let ev = match conn.wait_for_event() {
                    Ok(e) => e,
                    Err(e) => {
                        log_debug!("x11_input", "X11 bridge event loop ended: {}", e);
                        break;
                    }
                };
                match ev {
                    Event::DestroyNotify(ev) if ev.window == win_id => {
                        log_debug!("x11_input", "window 0x{:x} destroyed; stopping bridge", win_id);
                        break;
                    }
                    Event::XinputButtonPress(ev) if ev.event == win_id => {
                        if let Some((dx, dy)) = xdg_assoc::xinput_wheel_delta(ev.detail)
                            && !input_state.is_focused()
                        {
                            let event_ms = input_state.now_ms();
                            let cutoff = event_ms.saturating_sub(15);
                            let ev_x = ev.event_x;
                            let ev_y = ev.event_y;
                            let detail = ev.detail;
                            let weak = ui_weak.clone();
                            let st = Arc::clone(&input_state);
                            let logged_w = Arc::clone(&logged_wheel);
                            // Defer the dedupe check onto the Slint event loop instead of
                            // blocking the X11 reader thread for 10ms.
                            let _ = slint::invoke_from_event_loop(move || {
                                slint::Timer::single_shot(Duration::from_millis(10), move || {
                                    if st.is_focused() || st.last_winit_wheel_ms() >= cutoff {
                                        return;
                                    }
                                    if !logged_w.swap(true, Ordering::Relaxed) {
                                        log_info!(
                                            "x11_input",
                                            "forwarding unfocused scroll wheel via XInput2 bridge (win_id=0x{:x})",
                                            win_id
                                        );
                                    } else {
                                        log_debug!(
                                            "x11_input",
                                            "bridge scroll detail={} dx={} dy={}",
                                            detail,
                                            dx,
                                            dy
                                        );
                                    }
                                    if let Some(ui) = weak.upgrade() {
                                        let sf = st.scale_factor();
                                        let lx = xdg_assoc::fp1616_to_logical(ev_x, sf);
                                        let ly = xdg_assoc::fp1616_to_logical(ev_y, sf);
                                        ui.window().dispatch_event(
                                            slint::platform::WindowEvent::PointerScrolled {
                                                position: slint::LogicalPosition::new(lx, ly),
                                                delta_x: dx,
                                                delta_y: dy,
                                            },
                                        );
                                        let _ = ui.window().with_winit_window(|w| w.request_redraw());
                                    }
                                });
                            });
                        }
                    }
                    Event::XinputMotion(ev) if ev.event == win_id => {
                        if !input_state.is_focused() {
                            let now = input_state.now_ms();
                            if now.saturating_sub(input_state.last_winit_move_ms()) >= 50
                                && now.saturating_sub(last_bridge_move_ms) >= 16
                            {
                                last_bridge_move_ms = now;
                                let ev_x = ev.event_x;
                                let ev_y = ev.event_y;
                                let weak = ui_weak.clone();
                                let st = Arc::clone(&input_state);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if st.is_focused()
                                        || st.now_ms().saturating_sub(st.last_winit_move_ms()) < 50
                                    {
                                        return;
                                    }
                                    if let Some(ui) = weak.upgrade() {
                                        let sf = st.scale_factor();
                                        let lx = xdg_assoc::fp1616_to_logical(ev_x, sf);
                                        let ly = xdg_assoc::fp1616_to_logical(ev_y, sf);
                                        ui.window().dispatch_event(
                                            slint::platform::WindowEvent::PointerMoved {
                                                position: slint::LogicalPosition::new(lx, ly),
                                            },
                                        );
                                        let _ = ui.window().with_winit_window(|w| w.request_redraw());
                                    }
                                });
                            }
                        }
                    }
                    Event::XinputLeave(ev)
                        if ev.event == win_id && ev.mode == xinput::NotifyMode::NORMAL =>
                    {
                        if !input_state.is_focused()
                            && input_state
                                .now_ms()
                                .saturating_sub(input_state.last_winit_move_ms())
                                >= 50
                        {
                            let weak = ui_weak.clone();
                            let st = Arc::clone(&input_state);
                            let _ = slint::invoke_from_event_loop(move || {
                                if st.is_focused()
                                    || st.now_ms().saturating_sub(st.last_winit_move_ms()) < 50
                                {
                                    return;
                                }
                                if let Some(ui) = weak.upgrade() {
                                    ui.window()
                                        .dispatch_event(slint::platform::WindowEvent::PointerExited);
                                    let _ = ui.window().with_winit_window(|w| w.request_redraw());
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }
        });
}
