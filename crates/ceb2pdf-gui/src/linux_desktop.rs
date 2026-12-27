//! Pure-Rust Linux desktop integration for Kylin V10 SP1 (UKUI / `ukui-wayland` / `ukui-kwin`)
//! and UOS 20 (`deepin-kwin` / `dde-dock` / X11).
//!
//! Handles:
//! - Preferring X11/XWayland when `DISPLAY` is present so `winit 0.30` Drag-and-Drop (XDND),
//!   multi-size `_NET_WM_ICON`, and X11 dark titlebar hints all work reliably.
//! - Auto-installing PNG icons and `~/.local/share/applications/ceb2pdf.desktop` with an
//!   absolute PNG `Icon=` path (bypassing stale `ukui-panel` icon theme caches).
//! - Generating KWin `.colors` schemes and writing `_KDE_NET_WM_COLOR_SCHEME` +
//!   `_GTK_THEME_VARIANT` so dark mode titlebars actually turn dark on KWin / `ukui-kwin`.
//! - Writing ICCCM `WM_HINTS`, `WM_CLIENT_LEADER`, `_GTK_APPLICATION_ID`,
//!   `_KDE_NET_WM_DESKTOP_FILE`, multi-size `_NET_WM_ICON` (including 22x22), and clearing
//!   `_NET_WM_STATE_SKIP_TASKBAR` / `SKIP_PAGER`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::Window as WinitWindow;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent,
    ConnectionExt as _, EventMask, PropMode,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::icon;

const APP_ID: &str = "ceb2pdf";
const ICON_SIZES: &[u32] = &[16, 22, 24, 32, 48, 64, 128];

#[derive(Debug, Clone, Default)]
pub struct DesktopAssets {
    pub desktop_file: Option<PathBuf>,
    pub dark_colors_file: Option<PathBuf>,
    pub light_colors_file: Option<PathBuf>,
}

/// Returns true on domestic Chinese Linux desktops (UKUI / Kylin / Deepin / DDE / UOS).
pub fn is_domestic_desktop() -> bool {
    for var in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP", "DESKTOP_SESSION"] {
        if let Ok(val) = std::env::var(var) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("ukui")
                || lower.contains("kylin")
                || lower.contains("deepin")
                || lower.contains("dde")
                || lower.contains("uos")
            {
                return true;
            }
        }
    }
    false
}

/// Force the `winit 0.30` unix event loop backend explicitly via `EventLoopBuilder`.
///
/// `winit 0.30` removed the `WINIT_UNIX_BACKEND` environment variable and always picks
/// Wayland when `WAYLAND_DISPLAY` is set unless `EventLoopBuilderExtX11::with_x11()` is
/// called. Because `winit 0.30` only implements `DroppedFile` / `HoveredFile` on X11,
/// defaulting to X11/XWayland when `DISPLAY` is reachable restores Drag-and-Drop,
/// multi-size `_NET_WM_ICON`, and KWin/GTK dark titlebar hints.
///
/// Returns `true` if the active session will use Wayland.
pub fn configure_unix_event_loop(
    builder: &mut slint::winit_030::EventLoopBuilder,
    force_wayland: bool,
) -> bool {
    use slint::winit_030::winit::platform::wayland::EventLoopBuilderExtWayland;
    use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;

    if force_wayland {
        builder.with_wayland();
        log_info!(
            "linux_desktop",
            "forcing winit EventLoopBuilder::with_wayland() via --wayland"
        );
        return true;
    }

    if let Ok(existing) = std::env::var("WINIT_UNIX_BACKEND") {
        let trimmed = existing.trim();
        if trimmed.eq_ignore_ascii_case("wayland") {
            builder.with_wayland();
            log_info!(
                "linux_desktop",
                "honoring WINIT_UNIX_BACKEND=wayland via EventLoopBuilder::with_wayland()"
            );
            return true;
        }
        if trimmed.eq_ignore_ascii_case("x11") {
            builder.with_x11();
            log_info!(
                "linux_desktop",
                "honoring WINIT_UNIX_BACKEND=x11 via EventLoopBuilder::with_x11()"
            );
            return false;
        }
    }

    let has_display = std::env::var_os("DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if has_display {
        match x11rb::connect(None) {
            Ok(_) => {
                builder.with_x11();
                log_info!(
                    "linux_desktop",
                    "DISPLAY connectable via x11rb -> forcing winit EventLoopBuilder::with_x11() for XDND/icons/titlebar"
                );
                return false;
            }
            Err(e) => {
                log_warn!(
                    "linux_desktop",
                    "DISPLAY is set but x11rb::connect failed ({}); falling back to default Wayland detection",
                    e
                );
            }
        }
    }

    let wl = std::env::var_os("WAYLAND_DISPLAY")
        .map(|v| !v.is_empty())
        .or_else(|| std::env::var_os("WAYLAND_SOCKET").map(|v| !v.is_empty()))
        .unwrap_or(false);
    log_info!(
        "linux_desktop",
        "no connectable X11 DISPLAY -> using default winit backend (wayland={})",
        wl
    );
    wl
}

/// Best-effort system dark-mode detection across UKUI (Kylin), DDE (UOS),
/// GNOME/GTK, KDE/KWin, and `GTK_THEME`.
pub fn detect_system_dark() -> bool {
    // 1. UKUI (Kylin V10 SP1)
    if let Some(out) = run_gsettings(&["get", "org.ukui.style", "style-name"]) {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") || lower.contains("black") {
            log_debug!("linux_desktop", "detect_system_dark: org.ukui.style={} -> dark", out);
            return true;
        }
        if lower.contains("light") || lower.contains("white") || lower.contains("default") {
            log_debug!("linux_desktop", "detect_system_dark: org.ukui.style={} -> light", out);
            return false;
        }
    }
    // 2. UOS / Deepin DDE Appearance D-Bus (zero extra deps via dbus-send)
    if let Some(out) = run_dbus_deepin_gtk_theme() {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") {
            log_debug!("linux_desktop", "detect_system_dark: deepin GtkTheme={} -> dark", out);
            return true;
        }
        if lower.contains("light") || lower.contains("deepin") {
            log_debug!("linux_desktop", "detect_system_dark: deepin GtkTheme={} -> light", out);
            return false;
        }
    }
    // 3. XDG / GNOME color-scheme
    if let Some(out) = run_gsettings(&["get", "org.gnome.desktop.interface", "color-scheme"]) {
        let lower = out.to_ascii_lowercase();
        if lower.contains("prefer-dark") {
            log_debug!("linux_desktop", "detect_system_dark: color-scheme={} -> dark", out);
            return true;
        }
        if lower.contains("prefer-light") || lower.contains("default") {
            log_debug!("linux_desktop", "detect_system_dark: color-scheme={} -> light", out);
            return false;
        }
    }
    // 4. GTK theme name fallback
    if let Some(out) = run_gsettings(&["get", "org.gnome.desktop.interface", "gtk-theme"]) {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") {
            log_debug!("linux_desktop", "detect_system_dark: gtk-theme={} -> dark", out);
            return true;
        }
    }
    // 5. KDE / KWin kdeglobals fallback
    if let Some(home) = home_dir() {
        let kdeglobals = home.join(".config").join("kdeglobals");
        if let Ok(text) = fs::read_to_string(kdeglobals) {
            for line in text.lines() {
                if let Some(val) = line.trim().strip_prefix("ColorScheme=") {
                    if val.to_ascii_lowercase().contains("dark") {
                        log_debug!("linux_desktop", "detect_system_dark: kdeglobals ColorScheme={} -> dark", val);
                        return true;
                    }
                }
            }
        }
    }
    // 6. GTK_THEME environment variable fallback
    if let Ok(val) = std::env::var("GTK_THEME") {
        if val.to_ascii_lowercase().contains("dark") {
            log_debug!("linux_desktop", "detect_system_dark: GTK_THEME={} -> dark", val);
            return true;
        }
    }
    log_debug!("linux_desktop", "detect_system_dark: no dark theme detected -> light");
    false
}

fn run_dbus_deepin_gtk_theme() -> Option<String> {
    let out = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=com.deepin.daemon.Appearance",
            "/com/deepin/daemon/Appearance",
            "org.freedesktop.DBus.Properties.Get",
            "string:com.deepin.daemon.Appearance",
            "string:GtkTheme",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Extract quoted theme name from `variant       string "deepin-dark"`
    let start = text.find('"')? + 1;
    let end = text[start..].find('"')?;
    let theme = text[start..start + end].trim();
    if theme.is_empty() {
        None
    } else {
        Some(theme.to_string())
    }
}

fn run_gsettings(args: &[&str]) -> Option<String> {
    let out = Command::new("gsettings").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn xdg_data_home() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".local").join("share"))
}

fn write_if_changed(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            log_warn!(
                "linux_desktop",
                "create_dir_all({}) failed: {}",
                parent.display(),
                e
            );
            return;
        }
    }
    if fs::read(path).ok().as_deref() == Some(data) {
        return;
    }
    match fs::write(path, data) {
        Ok(()) => log_debug!("linux_desktop", "wrote {} ({} bytes)", path.display(), data.len()),
        Err(e) => log_warn!("linux_desktop", "write({}) failed: {}", path.display(), e),
    }
}

fn exec_command_for_desktop() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let run_sh = dir.join("run.sh");
            if run_sh.exists() {
                return format!("\"{}\" %F", run_sh.display());
            }
        }
        return format!("\"{}\" %F", exe.display());
    }
    "ceb2pdf %F".to_string()
}

fn update_existing_desktop_entry(existing: &str, icon_path: &Path) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_desktop_entry = false;
    let mut saw_icon = false;
    let mut saw_wm_class = false;

    for raw in existing.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_desktop_entry {
                if !saw_icon {
                    lines.push(format!("Icon={}", icon_path.display()));
                    saw_icon = true;
                }
                if !saw_wm_class {
                    lines.push(format!("StartupWMClass={}", APP_ID));
                    saw_wm_class = true;
                }
            }
            in_desktop_entry = trimmed == "[Desktop Entry]";
            lines.push(raw.to_string());
            continue;
        }
        if in_desktop_entry {
            if trimmed.starts_with("Icon=") {
                lines.push(format!("Icon={}", icon_path.display()));
                saw_icon = true;
                continue;
            }
            if trimmed.starts_with("StartupWMClass=") {
                lines.push(format!("StartupWMClass={}", APP_ID));
                saw_wm_class = true;
                continue;
            }
        }
        lines.push(raw.to_string());
    }

    if in_desktop_entry {
        if !saw_icon {
            lines.push(format!("Icon={}", icon_path.display()));
        }
        if !saw_wm_class {
            lines.push(format!("StartupWMClass={}", APP_ID));
        }
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Write PNG icons, `~/.local/share/applications/ceb2pdf.desktop` (with absolute PNG `Icon=`
/// to bypass stale `ukui-panel` caches), and KWin `.colors` schemes before window creation.
pub fn ensure_desktop_assets() -> DesktopAssets {
    let Some(data_home) = xdg_data_home() else {
        return DesktopAssets::default();
    };

    let icons_dir = data_home.join("icons");
    let icon_64 = icons_dir.join("hicolor/64x64/apps/ceb2pdf.png");
    let icon_128 = icons_dir.join("hicolor/128x128/apps/ceb2pdf.png");
    let icon_top = icons_dir.join("ceb2pdf.png");

    if let Ok(png64) = icon::render_app_icon_png(64) {
        write_if_changed(&icon_64, &png64);
    }
    if let Ok(png128) = icon::render_app_icon_png(128) {
        write_if_changed(&icon_128, &png128);
        write_if_changed(&icon_top, &png128);
    }

    let desktop_path = data_home.join("applications").join("ceb2pdf.desktop");
    let desktop_content = match fs::read_to_string(&desktop_path) {
        Ok(existing) if !existing.trim().is_empty() => {
            update_existing_desktop_entry(&existing, &icon_128)
        }
        _ => format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=ceb2pdf\n\
             Comment=CEB / CEBX 转 PDF & Word\n\
             Exec={}\n\
             Icon={}\n\
             Terminal=false\n\
             Categories=Office;Utility;\n\
             StartupWMClass={}\n\
             NoDisplay=true\n",
            exec_command_for_desktop(),
            icon_128.display(),
            APP_ID,
        ),
    };
    write_if_changed(&desktop_path, desktop_content.as_bytes());

    let colors_dir = data_home.join("ceb2pdf");
    let dark_path = colors_dir.join("ceb2pdf-dark.colors");
    let light_path = colors_dir.join("ceb2pdf-light.colors");

    const DARK_COLORS: &str = "\
[General]
Name=ceb2pdf Dark

[Colors:View]
BackgroundNormal=31,33,39
BackgroundAlternate=39,42,50
ForegroundNormal=245,245,247
ForegroundInactive=161,166,178

[Colors:Window]
BackgroundNormal=31,33,39
BackgroundAlternate=39,42,50
ForegroundNormal=245,245,247
ForegroundInactive=161,166,178

[WM]
activeBackground=31,33,39
activeBlend=31,33,39
activeForeground=245,245,247
inactiveBackground=25,27,32
inactiveBlend=25,27,32
inactiveForeground=161,166,178
";

    const LIGHT_COLORS: &str = "\
[General]
Name=ceb2pdf Light

[Colors:View]
BackgroundNormal=255,255,255
BackgroundAlternate=245,247,250
ForegroundNormal=29,29,31
ForegroundInactive=110,110,115

[Colors:Window]
BackgroundNormal=255,255,255
BackgroundAlternate=245,247,250
ForegroundNormal=29,29,31
ForegroundInactive=110,110,115

[WM]
activeBackground=255,255,255
activeBlend=255,255,255
activeForeground=29,29,31
inactiveBackground=239,242,247
inactiveBlend=239,242,247
inactiveForeground=110,110,115
";

    write_if_changed(&dark_path, DARK_COLORS.as_bytes());
    write_if_changed(&light_path, LIGHT_COLORS.as_bytes());

    let assets = DesktopAssets {
        desktop_file: desktop_path.exists().then_some(desktop_path),
        dark_colors_file: dark_path.exists().then_some(dark_path),
        light_colors_file: light_path.exists().then_some(light_path),
    };
    log_info!(
        "linux_desktop",
        "desktop assets ready: desktop={:?} dark_colors={:?} light_colors={:?}",
        assets.desktop_file,
        assets.dark_colors_file,
        assets.light_colors_file
    );
    assets
}

/// Extract the underlying X11 window ID when running on X11/XWayland. Returns `None` on Wayland.
pub fn x11_window_id(win: &WinitWindow) -> Option<u32> {
    let handle = win.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xlib(h) => (h.window != 0).then_some(h.window as u32),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}

fn intern(conn: &impl Connection, name: &[u8]) -> Option<Atom> {
    conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
}

fn cached_net_wm_icon() -> &'static [u32] {
    static CACHE: OnceLock<Vec<u32>> = OnceLock::new();
    CACHE.get_or_init(|| icon::render_x11_net_wm_icon_argb32(ICON_SIZES))
}

/// Write multi-size `_NET_WM_ICON` and (when `full`) ICCCM/EWMH taskbar identity properties.
pub fn apply_x11_window_properties(win_id: u32, assets: &DesktopAssets, full: bool) {
    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            log_warn!(
                "linux_desktop",
                "x11rb::connect failed for apply_x11_window_properties(0x{:x}): {}",
                win_id,
                e
            );
            return;
        }
    };
    log_debug!(
        "linux_desktop",
        "apply_x11_window_properties win_id=0x{:x} full={}",
        win_id,
        full
    );

    if let Some(net_wm_icon) = intern(&conn, b"_NET_WM_ICON") {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win_id,
            net_wm_icon,
            AtomEnum::CARDINAL,
            cached_net_wm_icon(),
        );
    }

    if full {
        // ICCCM WM_HINTS: InputHint(1) | StateHint(2) | WindowGroupHint(64), input=1, NormalState(1)
        let wm_hints: [u32; 9] = [1 | 2 | 64, 1, 1, 0, 0, 0, 0, 0, win_id];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win_id,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &wm_hints,
        );

        if let Some(leader) = intern(&conn, b"WM_CLIENT_LEADER") {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win_id,
                leader,
                AtomEnum::WINDOW,
                &[win_id],
            );
        }

        if let Some(utf8) = intern(&conn, b"UTF8_STRING") {
            if let Some(gtk_id) = intern(&conn, b"_GTK_APPLICATION_ID") {
                let _ = conn.change_property8(
                    PropMode::REPLACE,
                    win_id,
                    gtk_id,
                    utf8,
                    APP_ID.as_bytes(),
                );
            }
            if let Some(ref df) = assets.desktop_file {
                if let Some(kde_df) = intern(&conn, b"_KDE_NET_WM_DESKTOP_FILE") {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        win_id,
                        kde_df,
                        utf8,
                        df.to_string_lossy().as_bytes(),
                    );
                }
            }
        }

        // Explicitly clear SKIP_TASKBAR / SKIP_PAGER on the root window.
        if let (Some(net_wm_state), Some(skip_taskbar), Some(skip_pager)) = (
            intern(&conn, b"_NET_WM_STATE"),
            intern(&conn, b"_NET_WM_STATE_SKIP_TASKBAR"),
            intern(&conn, b"_NET_WM_STATE_SKIP_PAGER"),
        ) {
            if let Some(screen) = conn.setup().roots.get(screen_num) {
                let ev = ClientMessageEvent {
                    response_type: CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: win_id,
                    type_: net_wm_state,
                    data: ClientMessageData::from([0u32, skip_taskbar, skip_pager, 1, 0]),
                };
                let _ = conn.send_event(
                    false,
                    screen.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    ev,
                );
            }
        }
    }

    let _ = conn.sync();
}

/// Apply dark/light titlebar hints for both GTK-based WMs (`_GTK_THEME_VARIANT`)
/// and KDE/KWin/UKUI-KWin (`_KDE_NET_WM_COLOR_SCHEME`).
pub fn apply_x11_titlebar_theme(win_id: u32, mode: i32, is_dark: bool, assets: &DesktopAssets) {
    let (conn, _) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            log_warn!(
                "linux_desktop",
                "x11rb::connect failed for apply_x11_titlebar_theme(0x{:x}): {}",
                win_id,
                e
            );
            return;
        }
    };

    let variant = if is_dark { b"dark".as_slice() } else { b"light".as_slice() };
    if let (Some(utf8), Some(gtk_var)) = (intern(&conn, b"UTF8_STRING"), intern(&conn, b"_GTK_THEME_VARIANT")) {
        let _ = conn.change_property8(PropMode::REPLACE, win_id, gtk_var, utf8, variant);
    }

    let mut applied_scheme = "<deleted>";
    if let Some(kde_scheme) = intern(&conn, b"_KDE_NET_WM_COLOR_SCHEME") {
        let target_file = match mode {
            1 => assets.light_colors_file.as_deref(),
            2 => assets.dark_colors_file.as_deref(),
            _ => None, // Follow System: let KWin track the desktop theme natively
        };
        if let Some(path) = target_file {
            applied_scheme = path.to_str().unwrap_or("<non-utf8>");
            let _ = conn.change_property8(
                PropMode::REPLACE,
                win_id,
                kde_scheme,
                AtomEnum::STRING,
                path.to_string_lossy().as_bytes(),
            );
        } else {
            let _ = conn.delete_property(win_id, kde_scheme);
        }
    }

    log_debug!(
        "linux_desktop",
        "apply_x11_titlebar_theme win_id=0x{:x} mode={} _GTK_THEME_VARIANT={} _KDE_NET_WM_COLOR_SCHEME={}",
        win_id,
        mode,
        if is_dark { "dark" } else { "light" },
        applied_scheme
    );

    let _ = conn.sync();
}
