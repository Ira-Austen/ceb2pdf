use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use ceb2pdf_core::{CebInfo, is_ceb_path};
use slint::ComponentHandle;
use slint::winit_030::{WinitWindowAccessor, winit::window::Theme as WinitTheme};

use crate::worker::BatchController;
use crate::{AppWindow, Theme, config, dialog, file_assoc, logger, reader, xdg_assoc};

pub const MAX_DIR_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct TaskRecord {
    pub id: i32,
    pub path: PathBuf,
    pub file_name: String,
    pub file_size: u64,
    pub status: i32, // 0=pending, 1=running, 2=done, 3=failed
    pub progress: f32,
    pub status_detail: String,
    pub warning_text: String,
    pub elapsed_text: String,
    pub output_badge: String,
    pub written_files: Vec<PathBuf>,
    pub info: Option<CebInfo>,
    /// Monotonically increasing revision bumped whenever `info` changes so seal preview cache stays exact.
    pub info_rev: u64,
}

pub struct RawBrowserEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum BrowserMode {
    AddFiles = 0,
    AddFolder = 1,
    OutputDir = 2,
    ReaderOpenFiles = 3,
}

impl BrowserMode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    pub fn is_file_mode(self) -> bool {
        matches!(self, Self::AddFiles | Self::ReaderOpenFiles)
    }
}

pub struct FileBrowserState {
    pub mode: BrowserMode,
    pub current_dir: PathBuf,
    pub entries: Vec<RawBrowserEntry>,
    pub selected: HashSet<PathBuf>,
}

impl FileBrowserState {
    pub fn new() -> Self {
        Self {
            mode: BrowserMode::AddFiles,
            current_dir: default_browse_dir(),
            entries: Vec::new(),
            selected: HashSet::new(),
        }
    }
}

pub struct AppState {
    pub next_id: i32,
    pub tasks: Vec<TaskRecord>,
    pub active_filter: i32,
    pub selected_id: i32,
    pub cached_stamp_key: Option<(i32, u64)>,
    pub cached_toc_key: Option<(i32, u64)>,
    pub custom_output_dir: Option<PathBuf>,
    pub theme_mode: i32, // 0=跟随系统, 1=亮色, 2=暗色
    pub system_dark: bool,
    pub log_level: i32, // 0=错误, 1=警告, 2=信息, 3=调试
    pub window_geometry: Option<config::WindowGeometry>,
    pub window_maximized: bool,
    /// Set to `true` once initial restore/centering settles so transient startup events
    /// never overwrite saved window bounds.
    pub geometry_ready: bool,
    /// Prevents duplicate persistence when both `on_close_window`/`CloseRequested` and `Destroyed` fire.
    pub geometry_saved_on_close: bool,
    pub controller: BatchController,
    pub browser: FileBrowserState,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            tasks: Vec::new(),
            active_filter: 0,
            selected_id: -1,
            cached_stamp_key: None,
            cached_toc_key: None,
            custom_output_dir: None,
            theme_mode: 0,
            system_dark: false,
            log_level: 2,
            window_geometry: None,
            window_maximized: false,
            geometry_ready: false,
            geometry_saved_on_close: false,
            controller: BatchController::new(),
            browser: FileBrowserState::new(),
        }
    }
}

pub fn apply_theme(
    ui: &AppWindow,
    mode: i32,
    system_dark: bool,
    #[cfg(target_os = "linux")] x11_win_id: u32,
    #[cfg(target_os = "linux")] linux_assets: &crate::linux_desktop::DesktopAssets,
) {
    let mode = mode.clamp(0, 2);
    let is_dark = match mode {
        1 => false,
        2 => true,
        _ => system_dark,
    };
    #[cfg(not(target_os = "linux"))]
    let native_theme = match mode {
        1 => Some(WinitTheme::Light),
        2 => Some(WinitTheme::Dark),
        _ => None,
    };
    // On Linux/X11, winit maps `None` to `"dark"` in `_GTK_THEME_VARIANT`, so always pass explicit theme.
    #[cfg(target_os = "linux")]
    let native_theme = Some(if is_dark {
        WinitTheme::Dark
    } else {
        WinitTheme::Light
    });

    ui.set_theme_mode(mode);
    ui.global::<Theme>().set_dark_mode(is_dark);
    let _ = ui.window().with_winit_window(|win| {
        win.set_theme(native_theme);
        win.request_redraw();
    });
    #[cfg(target_os = "linux")]
    if x11_win_id != 0 {
        crate::linux_desktop::apply_x11_titlebar_theme(x11_win_id, mode, is_dark, linux_assets);
    }
    #[cfg(target_os = "linux")]
    log_debug!(
        "theme",
        "apply_theme mode={} system_dark={} is_dark={} x11_win_id=0x{:x}",
        mode,
        system_dark,
        is_dark,
        x11_win_id
    );
    #[cfg(not(target_os = "linux"))]
    log_debug!(
        "theme",
        "apply_theme mode={} system_dark={} is_dark={}",
        mode,
        system_dark,
        is_dark
    );
}

pub fn platform_ui_font() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Microsoft YaHei UI"
    }
    #[cfg(target_os = "macos")]
    {
        "PingFang SC"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "Noto Sans CJK SC"
    }
}

pub fn resolve_cli_path(arg: &OsStr) -> Option<PathBuf> {
    let raw = if let Some(s) = arg.to_str()
        && xdg_assoc::is_file_uri(s)
    {
        xdg_assoc::decode_file_uri(s)?
    } else {
        PathBuf::from(arg)
    };
    let p = dialog::normalize_win_path(&raw);
    if !p.exists() {
        return None;
    }
    if p.is_absolute() {
        Some(p)
    } else {
        fs::canonicalize(&p)
            .map(|c| dialog::normalize_win_path(&c))
            .ok()
            .or_else(|| std::env::current_dir().ok().map(|cwd| cwd.join(&p)))
    }
}

pub fn log_startup_env(
    force_software: bool,
    force_gpu: bool,
    force_wayland: bool,
    use_custom_titlebar: bool,
    initial_file_count: usize,
    log_path: Option<&Path>,
    cfg_path: Option<&Path>,
) {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    log_info!(
        "startup",
        "ceb2pdf v{} ({}/{}) exe={} cwd={} flags=[software={}, gpu={}, wayland={}, custom_titlebar={}, log_level={}, verbose={}] initial_files={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        exe,
        cwd,
        force_software,
        force_gpu,
        force_wayland,
        use_custom_titlebar,
        logger::current_level().as_config_str(),
        logger::is_verbose(),
        initial_file_count
    );
    log_info!(
        "startup",
        "paths: log={} config={}",
        log_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unavailable>".to_string()),
        cfg_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unavailable>".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let vars = [
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "DESKTOP_SESSION",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "SLINT_BACKEND",
            "WINIT_UNIX_BACKEND",
            "LANG",
        ];
        let summary: Vec<String> = vars
            .iter()
            .map(|k| format!("{}={}", k, std::env::var(k).unwrap_or_default()))
            .collect();
        log_info!("startup", "linux env: {}", summary.join(" "));
    }
}

pub fn should_open_in_reader(paths: &[PathBuf], force_convert: bool) -> bool {
    !force_convert
        && !paths.is_empty()
        && paths.len() <= 5
        && paths
            .iter()
            .all(|p| p.is_file() && reader::is_supported_reader_ext(p))
}

fn pending_reader_opens() -> &'static Mutex<VecDeque<Vec<PathBuf>>> {
    static Q: OnceLock<Mutex<VecDeque<Vec<PathBuf>>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub fn enqueue_reader_open(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if let Ok(mut q) = pending_reader_opens().lock() {
        q.push_back(paths);
    }
}

pub fn drain_reader_opens() -> Vec<Vec<PathBuf>> {
    pending_reader_opens()
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}

pub fn sync_assoc_status(ui: &AppWindow, status: &file_assoc::AssocStatus) {
    ui.set_assoc_supported(status.supported);
    ui.set_assoc_registered(status.registered);
    ui.set_assoc_needs_update(status.needs_path_update);
    ui.set_assoc_detail(status.detail.clone().into());
}

pub fn build_config(ui: &AppWindow, st: &AppState) -> config::AppConfig {
    config::AppConfig {
        theme_mode: st.theme_mode.clamp(0, 2),
        output_format_index: ui.get_output_format_index().clamp(0, 3),
        custom_output_dir: st.custom_output_dir.clone(),
        embed_stamps: ui.get_opt_embed_stamps(),
        embed_toc: ui.get_opt_embed_toc(),
        normalize_fonts: ui.get_opt_normalize_fonts(),
        verify_streams: ui.get_opt_verify_streams(),
        docx_page_breaks: ui.get_opt_docx_page_breaks(),
        worker_threads: Some(ui.get_worker_threads().max(1)),
        log_level: st.log_level.clamp(0, 3),
        single_instance: ui.get_opt_single_instance(),
        reader_sidebar_open: ui.get_reader_sidebar_open(),
        window_geometry: st.window_geometry,
        window_maximized: st.window_maximized,
    }
}

pub fn save_config_and_update_ui(ui: &AppWindow, cfg: &config::AppConfig) {
    let saved = cfg.save();
    ui.set_config_path_info(
        saved
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "当前目录不可写（未启用持久化）".to_string())
            .into(),
    );
}

pub fn persist_config(ui: &AppWindow, st: &AppState) {
    let cfg = build_config(ui, st);
    save_config_and_update_ui(ui, &cfg);
}

/// Recursively collect `.ceb` / `.cebx` files while skipping symlinks and capping recursion depth.
pub fn collect_ceb_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_ceb_dir_depth(dir, 0, out);
}

fn collect_ceb_dir_depth(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth >= MAX_DIR_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_dir() {
            collect_ceb_dir_depth(&p, depth + 1, out);
        } else if ft.is_file() && is_ceb_path(&p) {
            out.push(p);
        }
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

pub fn format_elapsed(ms: u128) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{}ms", ms)
    }
}

pub fn default_browse_dir() -> PathBuf {
    for var in ["HOME", "USERPROFILE"] {
        if let Some(h) = std::env::var_os(var).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(h);
            if p.is_dir() {
                return p;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn resolve_shortcut_dir(key: &str) -> PathBuf {
    let home = default_browse_dir();
    match key {
        "~home" => home,
        "~desktop" => {
            for name in ["Desktop", "桌面"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        "~downloads" => {
            for name in ["Downloads", "下载"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        "~documents" => {
            for name in ["Documents", "文档"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        other => PathBuf::from(other),
    }
}
