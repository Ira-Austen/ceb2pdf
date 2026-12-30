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
use std::sync::{Mutex, OnceLock};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::Window as WinitWindow;
use x11rb::connection::Connection;
use x11rb::protocol::shape;
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent,
    ConnectionExt as _, EventMask, PropMode,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::icon;
use crate::xdg_assoc::{self, APP_ID};

const ICON_SIZES: &[u32] = &[16, 22, 24, 32, 48, 64, 128];

#[derive(Debug, Clone, Default)]
pub struct DesktopAssets {
    pub desktop_file: Option<PathBuf>,
    pub dark_colors_file: Option<PathBuf>,
    pub light_colors_file: Option<PathBuf>,
}

/// Returns the lowercased desktop environment identifiers joined together.
fn current_desktop_hint() -> String {
    let mut parts = Vec::new();
    for var in [
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
    ] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            parts.push(val.to_ascii_lowercase());
        }
    }
    parts.join(":")
}

pub(crate) fn is_ukui_desktop() -> bool {
    let hint = current_desktop_hint();
    hint.contains("ukui") || hint.contains("kylin")
}

pub(crate) fn is_dde_desktop() -> bool {
    let hint = current_desktop_hint();
    hint.contains("deepin") || hint.contains("dde") || hint.contains("uos")
}

/// Returns true on domestic Chinese Linux desktops (UKUI / Kylin / Deepin / DDE / UOS).
pub fn is_domestic_desktop() -> bool {
    is_ukui_desktop() || is_dde_desktop()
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
    // 1. UKUI (Kylin V10 SP1) — gated to avoid spawning gsettings on unrelated DEs.
    if is_ukui_desktop()
        && let Some(out) = run_gsettings(&["get", "org.ukui.style", "style-name"])
    {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") || lower.contains("black") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: org.ukui.style={} -> dark",
                out
            );
            return true;
        }
        if lower.contains("light") || lower.contains("white") || lower.contains("default") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: org.ukui.style={} -> light",
                out
            );
            return false;
        }
    }
    // 2. UOS / Deepin DDE Appearance D-Bus — gated to avoid spawning dbus-send on unrelated DEs.
    if is_dde_desktop()
        && let Some(out) = run_dbus_deepin_gtk_theme()
    {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: deepin GtkTheme={} -> dark",
                out
            );
            return true;
        }
        if lower.contains("light") || lower.contains("deepin") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: deepin GtkTheme={} -> light",
                out
            );
            return false;
        }
    }
    // 3. XDG / GNOME color-scheme
    if let Some(out) = run_gsettings(&["get", "org.gnome.desktop.interface", "color-scheme"]) {
        let lower = out.to_ascii_lowercase();
        if lower.contains("prefer-dark") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: color-scheme={} -> dark",
                out
            );
            return true;
        }
        if lower.contains("prefer-light") || lower.contains("default") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: color-scheme={} -> light",
                out
            );
            return false;
        }
    }
    // 4. GTK theme name fallback
    if let Some(out) = run_gsettings(&["get", "org.gnome.desktop.interface", "gtk-theme"]) {
        let lower = out.to_ascii_lowercase();
        if lower.contains("dark") {
            log_debug!(
                "linux_desktop",
                "detect_system_dark: gtk-theme={} -> dark",
                out
            );
            return true;
        }
    }
    // 5. KDE / KWin kdeglobals fallback
    if let Some(home) = home_dir() {
        let kdeglobals = home.join(".config").join("kdeglobals");
        if let Ok(text) = fs::read_to_string(kdeglobals) {
            for line in text.lines() {
                if let Some(val) = line.trim().strip_prefix("ColorScheme=")
                    && val.to_ascii_lowercase().contains("dark")
                {
                    log_debug!(
                        "linux_desktop",
                        "detect_system_dark: kdeglobals ColorScheme={} -> dark",
                        val
                    );
                    return true;
                }
            }
        }
    }
    // 6. GTK_THEME environment variable fallback
    if let Ok(val) = std::env::var("GTK_THEME")
        && val.to_ascii_lowercase().contains("dark")
    {
        log_debug!(
            "linux_desktop",
            "detect_system_dark: GTK_THEME={} -> dark",
            val
        );
        return true;
    }
    log_debug!(
        "linux_desktop",
        "detect_system_dark: no dark theme detected -> light"
    );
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
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log_warn!(
            "linux_desktop",
            "create_dir_all({}) failed: {}",
            parent.display(),
            e
        );
        return;
    }
    if fs::read(path).ok().as_deref() == Some(data) {
        return;
    }
    match fs::write(path, data) {
        Ok(()) => log_debug!(
            "linux_desktop",
            "wrote {} ({} bytes)",
            path.display(),
            data.len()
        ),
        Err(e) => log_warn!("linux_desktop", "write({}) failed: {}", path.display(), e),
    }
}

fn xdg_config_home() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".config"))
}

fn current_desktop_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(fs::canonicalize(&exe).unwrap_or(exe))
}

fn exec_command_for_desktop() -> String {
    if let Some(exe) = current_desktop_exe() {
        return xdg_assoc::format_desktop_exec(&exe);
    }
    "ceb2pdf %U".to_string()
}

fn try_exec_for_desktop() -> Option<String> {
    current_desktop_exe().and_then(|exe| xdg_assoc::format_try_exec(&exe))
}

fn update_mimeapps_files(data_home: &Path, register: bool) {
    let mut targets: Vec<PathBuf> = Vec::new();
    if let Some(config_home) = xdg_config_home() {
        targets.push(config_home.join("mimeapps.list"));
    }
    let legacy = data_home.join("applications").join("mimeapps.list");
    if legacy.exists() {
        targets.push(legacy);
    }

    for path in targets {
        if !register && !path.exists() {
            continue;
        }
        let existing = fs::read_to_string(&path).unwrap_or_default();
        let updated = xdg_assoc::update_mimeapps_content(
            &existing,
            "ceb2pdf.desktop",
            xdg_assoc::CEB_MIME_LIST,
            register,
        );
        if updated != existing {
            write_if_changed(&path, updated.as_bytes());
        }
    }
}

/// Probe whether user-level MIME + `.desktop` Open-With registration is installed and matches current exe.
pub fn probe_linux_file_assoc() -> (bool, bool, Option<String>) {
    let Some(data_home) = xdg_data_home() else {
        return (false, false, None);
    };
    let mime_xml = data_home.join("mime/packages/ceb2pdf.xml");
    let desktop_path = data_home.join("applications/ceb2pdf.desktop");
    if !mime_xml.exists() || !desktop_path.exists() {
        return (false, false, None);
    }
    let content = fs::read_to_string(&desktop_path).unwrap_or_default();
    let has_mime = content.lines().any(|l| {
        l.trim()
            .strip_prefix("MimeType=")
            .is_some_and(|v| v.split(';').any(|tok| tok.trim() == "application/x-ceb"))
    });
    let no_display_true = content.lines().any(|l| {
        l.trim()
            .strip_prefix("NoDisplay=")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    });
    let exec_line = content
        .lines()
        .find_map(|l| l.trim().strip_prefix("Exec=").map(str::to_string));
    if !has_mime || no_display_true {
        return (false, false, exec_line);
    }
    let expected_exec = exec_command_for_desktop();
    let needs_update = exec_line.as_deref() != Some(expected_exec.as_str());
    (true, needs_update, exec_line)
}

/// Register user-level `.ceb` / `.cebx` MIME types, `.desktop` Open-With entry,
/// and `mimeapps.list` defaults (zero root/pkexec).
pub fn register_linux_file_assoc() -> anyhow::Result<String> {
    let data_home =
        xdg_data_home().ok_or_else(|| anyhow::anyhow!("无法定位 XDG_DATA_HOME / HOME 目录"))?;
    let icon_128 = data_home.join("icons/hicolor/128x128/apps/ceb2pdf.png");
    if let Ok(png128) = icon::render_app_icon_png(128) {
        write_if_changed(&icon_128, &png128);
    }

    let mime_dir = data_home.join("mime/packages");
    fs::create_dir_all(&mime_dir)?;
    let mime_xml = mime_dir.join("ceb2pdf.xml");
    fs::write(&mime_xml, xdg_assoc::CEB_MIME_XML.as_bytes())?;

    let apps_dir = data_home.join("applications");
    fs::create_dir_all(&apps_dir)?;
    let desktop_path = apps_dir.join("ceb2pdf.desktop");
    let exec_cmd = exec_command_for_desktop();
    let try_exec = try_exec_for_desktop();
    let content = match fs::read_to_string(&desktop_path) {
        Ok(existing) if !existing.trim().is_empty() => xdg_assoc::update_existing_desktop_entry(
            &existing,
            &icon_128,
            Some(&exec_cmd),
            try_exec.as_deref(),
            Some(xdg_assoc::CEB_MIME_TYPES),
            Some(false),
        ),
        _ => xdg_assoc::build_desktop_entry(
            &exec_cmd,
            try_exec.as_deref(),
            &icon_128,
            Some(xdg_assoc::CEB_MIME_TYPES),
            false,
        ),
    };
    fs::write(&desktop_path, content.as_bytes())?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&desktop_path, fs::Permissions::from_mode(0o755));
    }

    update_mimeapps_files(&data_home, true);

    let mime_root = data_home.join("mime");
    run_best_effort("update-mime-database", &[mime_root.as_os_str()]);
    run_best_effort("update-desktop-database", &[apps_dir.as_os_str()]);
    run_best_effort(
        "xdg-mime",
        &[
            std::ffi::OsStr::new("default"),
            std::ffi::OsStr::new("ceb2pdf.desktop"),
            std::ffi::OsStr::new("application/x-ceb"),
            std::ffi::OsStr::new("application/x-cebx"),
        ],
    );
    run_best_effort("kbuildsycoca5", &[]);

    log_info!(
        "linux_desktop",
        "registered desktop={} exec={}",
        desktop_path.display(),
        exec_cmd
    );
    Ok(desktop_path.display().to_string())
}

/// Remove user-level `.ceb` / `.cebx` MIME registration while keeping portable taskbar desktop entry intact.
pub fn unregister_linux_file_assoc() -> anyhow::Result<()> {
    let data_home =
        xdg_data_home().ok_or_else(|| anyhow::anyhow!("无法定位 XDG_DATA_HOME / HOME 目录"))?;
    let mime_xml = data_home.join("mime/packages/ceb2pdf.xml");
    match fs::remove_file(&mime_xml) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let desktop_path = data_home.join("applications/ceb2pdf.desktop");
    if let Ok(existing) = fs::read_to_string(&desktop_path) {
        let icon_128 = data_home.join("icons/hicolor/128x128/apps/ceb2pdf.png");
        let filtered: Vec<&str> = existing
            .lines()
            .filter(|l| !l.trim().starts_with("MimeType="))
            .collect();
        let rebuilt = xdg_assoc::update_existing_desktop_entry(
            &filtered.join("\n"),
            &icon_128,
            None,
            None,
            None,
            Some(true),
        );
        fs::write(&desktop_path, rebuilt.as_bytes())?;
    }
    update_mimeapps_files(&data_home, false);
    let mime_dir = data_home.join("mime");
    let apps_dir = data_home.join("applications");
    run_best_effort("update-mime-database", &[mime_dir.as_os_str()]);
    run_best_effort("update-desktop-database", &[apps_dir.as_os_str()]);
    Ok(())
}

fn run_best_effort(bin: &str, args: &[&std::ffi::OsStr]) {
    match Command::new(bin).args(args).output() {
        Ok(out) if out.status.success() => {
            log_debug!("linux_desktop", "{} {:?} succeeded", bin, args);
        }
        Ok(out) => {
            log_warn!(
                "linux_desktop",
                "{} {:?} exited {:?}: {}",
                bin,
                args,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => {
            log_warn!("linux_desktop", "{} unavailable: {}", bin, e);
        }
    }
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
    let try_exec = try_exec_for_desktop();
    let desktop_content = match fs::read_to_string(&desktop_path) {
        Ok(existing) if !existing.trim().is_empty() => {
            xdg_assoc::update_existing_desktop_entry(&existing, &icon_128, None, None, None, None)
        }
        _ => xdg_assoc::build_desktop_entry(
            &exec_command_for_desktop(),
            try_exec.as_deref(),
            &icon_128,
            None,
            true,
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

struct X11Atoms {
    net_wm_icon: Option<Atom>,
    wm_client_leader: Option<Atom>,
    utf8_string: Option<Atom>,
    gtk_application_id: Option<Atom>,
    kde_desktop_file: Option<Atom>,
    net_wm_state: Option<Atom>,
    skip_taskbar: Option<Atom>,
    skip_pager: Option<Atom>,
    gtk_theme_variant: Option<Atom>,
    kde_color_scheme: Option<Atom>,
    net_wm_window_radius: Option<Atom>,
    net_workarea: Option<Atom>,
    net_current_desktop: Option<Atom>,
}

struct X11Session {
    conn: RustConnection,
    screen_num: usize,
    atoms: X11Atoms,
}

impl X11Session {
    fn connect() -> Result<Self, String> {
        let (conn, screen_num) = x11rb::connect(None).map_err(|e| e.to_string())?;
        // Batch all intern_atom requests before awaiting replies (single X11 round-trip).
        let c_net_wm_icon = conn.intern_atom(false, b"_NET_WM_ICON").ok();
        let c_leader = conn.intern_atom(false, b"WM_CLIENT_LEADER").ok();
        let c_utf8 = conn.intern_atom(false, b"UTF8_STRING").ok();
        let c_gtk_id = conn.intern_atom(false, b"_GTK_APPLICATION_ID").ok();
        let c_kde_df = conn.intern_atom(false, b"_KDE_NET_WM_DESKTOP_FILE").ok();
        let c_net_wm_state = conn.intern_atom(false, b"_NET_WM_STATE").ok();
        let c_skip_taskbar = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR").ok();
        let c_skip_pager = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_PAGER").ok();
        let c_gtk_var = conn.intern_atom(false, b"_GTK_THEME_VARIANT").ok();
        let c_kde_scheme = conn.intern_atom(false, b"_KDE_NET_WM_COLOR_SCHEME").ok();
        let c_radius = conn.intern_atom(false, b"_NET_WM_WINDOW_RADIUS").ok();
        let c_workarea = conn.intern_atom(false, b"_NET_WORKAREA").ok();
        let c_cur_desktop = conn.intern_atom(false, b"_NET_CURRENT_DESKTOP").ok();

        let atom_of = |cookie: Option<
            x11rb::cookie::Cookie<'_, RustConnection, xproto::InternAtomReply>,
        >| { cookie?.reply().ok().map(|r| r.atom) };
        let atoms = X11Atoms {
            net_wm_icon: atom_of(c_net_wm_icon),
            wm_client_leader: atom_of(c_leader),
            utf8_string: atom_of(c_utf8),
            gtk_application_id: atom_of(c_gtk_id),
            kde_desktop_file: atom_of(c_kde_df),
            net_wm_state: atom_of(c_net_wm_state),
            skip_taskbar: atom_of(c_skip_taskbar),
            skip_pager: atom_of(c_skip_pager),
            gtk_theme_variant: atom_of(c_gtk_var),
            kde_color_scheme: atom_of(c_kde_scheme),
            net_wm_window_radius: atom_of(c_radius),
            net_workarea: atom_of(c_workarea),
            net_current_desktop: atom_of(c_cur_desktop),
        };
        Ok(Self {
            conn,
            screen_num,
            atoms,
        })
    }
}

fn with_x11_session<F>(op: &str, win_id: u32, f: F)
where
    F: FnOnce(&X11Session) -> bool,
{
    static SESSION: OnceLock<Mutex<Option<X11Session>>> = OnceLock::new();
    let slot = SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match X11Session::connect() {
            Ok(session) => *guard = Some(session),
            Err(e) => {
                log_warn!(
                    "linux_desktop",
                    "x11rb::connect failed for {op}(0x{win_id:x}): {e}"
                );
                return;
            }
        }
    }
    let keep = guard.as_ref().is_some_and(f);
    if !keep {
        // Connection flush failed; drop so next call reconnects cleanly.
        *guard = None;
    }
}

fn cached_net_wm_icon() -> &'static [u32] {
    static CACHE: OnceLock<Vec<u32>> = OnceLock::new();
    CACHE.get_or_init(|| icon::render_x11_net_wm_icon_argb32(ICON_SIZES))
}

/// Read the active virtual desktop's `_NET_WORKAREA` rectangle from the X11 root window
/// so initial centering and clamping avoid overlapping panels/taskbars (e.g. `ukui-panel`).
pub fn x11_workarea() -> Option<crate::window_geometry::ScreenRect> {
    let mut result = None;
    with_x11_session("x11_workarea", 0, |session| {
        let Some(screen) = session.conn.setup().roots.get(session.screen_num) else {
            return true;
        };
        let Some(workarea_atom) = session.atoms.net_workarea else {
            return true;
        };
        let mut conn_ok = true;
        let desktop_idx = match session.atoms.net_current_desktop {
            Some(atom) => {
                match session
                    .conn
                    .get_property(false, screen.root, atom, AtomEnum::CARDINAL, 0, 1)
                {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) => reply.value32().and_then(|mut it| it.next()).unwrap_or(0),
                        Err(x11rb::errors::ReplyError::ConnectionError(_)) => {
                            conn_ok = false;
                            0
                        }
                        Err(_) => 0,
                    },
                    Err(_) => {
                        conn_ok = false;
                        0
                    }
                }
            }
            None => 0,
        } as usize;
        if !conn_ok {
            return false;
        }
        match session.conn.get_property(
            false,
            screen.root,
            workarea_atom,
            AtomEnum::CARDINAL,
            0,
            64,
        ) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => {
                    if let Some(iter) = reply.value32() {
                        let vals: Vec<u32> = iter.collect();
                        let fits = desktop_idx
                            .checked_add(1)
                            .and_then(|n| n.checked_mul(4))
                            .is_some_and(|end| end <= vals.len());
                        let base = if fits { desktop_idx * 4 } else { 0 };
                        if vals.len() >= base + 4
                            && let (Ok(x), Ok(y)) =
                                (i32::try_from(vals[base]), i32::try_from(vals[base + 1]))
                        {
                            let width = vals[base + 2];
                            let height = vals[base + 3];
                            if width > 0 && height > 0 {
                                result = Some(crate::window_geometry::ScreenRect {
                                    x,
                                    y,
                                    width,
                                    height,
                                });
                            }
                        }
                    }
                }
                Err(x11rb::errors::ReplyError::ConnectionError(_)) => conn_ok = false,
                Err(_) => {}
            },
            Err(_) => conn_ok = false,
        }
        conn_ok
    });
    result
}

/// Write multi-size `_NET_WM_ICON` and (when `full`) ICCCM/EWMH taskbar identity properties.
pub fn apply_x11_window_properties(win_id: u32, assets: &DesktopAssets, full: bool) {
    log_debug!(
        "linux_desktop",
        "apply_x11_window_properties win_id=0x{:x} full={}",
        win_id,
        full
    );
    with_x11_session("apply_x11_window_properties", win_id, |session| {
        let conn = &session.conn;
        let atoms = &session.atoms;
        if let Some(net_wm_icon) = atoms.net_wm_icon {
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

            if let Some(leader) = atoms.wm_client_leader {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win_id,
                    leader,
                    AtomEnum::WINDOW,
                    &[win_id],
                );
            }

            if let Some(utf8) = atoms.utf8_string {
                if let Some(gtk_id) = atoms.gtk_application_id {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        win_id,
                        gtk_id,
                        utf8,
                        APP_ID.as_bytes(),
                    );
                }
                if let Some(ref df) = assets.desktop_file
                    && let Some(kde_df) = atoms.kde_desktop_file
                {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        win_id,
                        kde_df,
                        utf8,
                        df.to_string_lossy().as_bytes(),
                    );
                }
            }

            // Explicitly clear SKIP_TASKBAR / SKIP_PAGER on the root window.
            if let (Some(net_wm_state), Some(skip_taskbar), Some(skip_pager)) =
                (atoms.net_wm_state, atoms.skip_taskbar, atoms.skip_pager)
                && let Some(screen) = conn.setup().roots.get(session.screen_num)
            {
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

        conn.flush().is_ok()
    });
}

/// Apply dark/light titlebar hints for both GTK-based WMs (`_GTK_THEME_VARIANT`)
/// and KDE/KWin/UKUI-KWin (`_KDE_NET_WM_COLOR_SCHEME`).
pub fn apply_x11_titlebar_theme(win_id: u32, mode: i32, is_dark: bool, assets: &DesktopAssets) {
    let mut applied_scheme = "<deleted>";
    with_x11_session("apply_x11_titlebar_theme", win_id, |session| {
        let conn = &session.conn;
        let atoms = &session.atoms;
        let variant = if is_dark {
            b"dark".as_slice()
        } else {
            b"light".as_slice()
        };
        if let (Some(utf8), Some(gtk_var)) = (atoms.utf8_string, atoms.gtk_theme_variant) {
            let _ = conn.change_property8(PropMode::REPLACE, win_id, gtk_var, utf8, variant);
        }

        if let Some(kde_scheme) = atoms.kde_color_scheme {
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

        conn.flush().is_ok()
    });

    log_debug!(
        "linux_desktop",
        "apply_x11_titlebar_theme win_id=0x{:x} mode={} _GTK_THEME_VARIANT={} _KDE_NET_WM_COLOR_SCHEME={}",
        win_id,
        mode,
        if is_dark { "dark" } else { "light" },
        applied_scheme
    );
}

/// Apply rounded window corners on X11/XWayland using `SHAPE` bounding rectangles
/// plus the `_NET_WM_WINDOW_RADIUS` hint for KWin / `ukui-kwin` / `deepin-kwin`.
/// Keeps the underlying window opaque (`with_transparent(false)`).
pub fn apply_x11_window_corners(
    win_id: u32,
    width: u32,
    height: u32,
    scale_factor: f64,
    is_maximized: bool,
) {
    if win_id == 0 || width == 0 || height == 0 {
        return;
    }
    let radius: u16 = if is_maximized {
        0
    } else {
        (10.0 * scale_factor.max(0.5)).round().clamp(4.0, 32.0) as u16
    };

    with_x11_session("apply_x11_window_corners", win_id, |session| {
        let conn = &session.conn;
        if let Some(radius_atom) = session.atoms.net_wm_window_radius {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win_id,
                radius_atom,
                AtomEnum::CARDINAL,
                &[radius as u32],
            );
        }

        if radius == 0 {
            let _ = shape::mask(
                conn,
                shape::SO::SET,
                shape::SK::BOUNDING,
                win_id,
                0,
                0,
                x11rb::NONE,
            );
        } else {
            let w = width.min(u16::MAX as u32) as u16;
            let h = height.min(u16::MAX as u32) as u16;
            let rects: Vec<xproto::Rectangle> = xdg_assoc::build_rounded_window_rects(w, h, radius)
                .into_iter()
                .map(|(x, y, width, height)| xproto::Rectangle {
                    x,
                    y,
                    width,
                    height,
                })
                .collect();
            let _ = shape::rectangles(
                conn,
                shape::SO::SET,
                shape::SK::BOUNDING,
                xproto::ClipOrdering::YX_BANDED,
                win_id,
                0,
                0,
                &rects,
            );
        }

        conn.flush().is_ok()
    });

    log_debug!(
        "linux_desktop",
        "apply_x11_window_corners win_id=0x{:x} {}x{} r={} max={}",
        win_id,
        width,
        height,
        radius,
        is_maximized
    );
}
