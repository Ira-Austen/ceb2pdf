use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Minimum and maximum persisted window dimensions in physical pixels.
/// Keeps pre-map X11 sizing safely below `u16::MAX` and avoids multi-GB software framebuffers.
pub const MIN_WINDOW_DIM: u32 = 200;
pub const MAX_WINDOW_DIM: u32 = 16_384;

/// Saved normal (non-maximized) window bounds in physical screen pixels.
/// `pos` is `None` on backends that cannot report outer coordinates (e.g. Wayland).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub pos: Option<(i32, i32)>,
    pub width: u32,
    pub height: u32,
}

/// Portable user preferences stored in `ceb2pdf.ini` right beside the executable
/// (or beside `ceb2pdf.app` on macOS so the signed bundle stays untouched).
/// Passwords are never persisted.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub theme_mode: i32,
    pub output_format_index: i32,
    pub custom_output_dir: Option<PathBuf>,
    pub embed_stamps: bool,
    pub embed_toc: bool,
    pub normalize_fonts: bool,
    pub verify_streams: bool,
    pub docx_page_breaks: bool,
    pub worker_threads: Option<i32>,
    /// Log verbosity (`0=error, 1=warn, 2=info, 3=debug`). Default is `2` (`info`).
    pub log_level: i32,
    /// Reuse a single window with multi-tab reader when opening files from OS "Open With".
    pub single_instance: bool,
    /// Default open state of the reader left navigation panel.
    pub reader_sidebar_open: bool,
    /// Last non-maximized window position and inner size in physical pixels (`None` => center).
    pub window_geometry: Option<WindowGeometry>,
    /// Whether the window was maximized when last closed.
    pub window_maximized: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme_mode: 0,
            output_format_index: 0,
            custom_output_dir: None,
            embed_stamps: true,
            embed_toc: true,
            normalize_fonts: true,
            verify_streams: true,
            docx_page_breaks: true,
            worker_threads: None,
            log_level: 2,
            single_instance: true,
            reader_sidebar_open: true,
            window_geometry: None,
            window_maximized: false,
        }
    }
}

pub fn portable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();

    // On macOS, keep ceb2pdf.ini / logs beside ceb2pdf.app rather than inside the signed bundle.
    if cfg!(target_os = "macos")
        && dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
        && let Some(contents) = dir.parent()
        && contents.file_name().and_then(|n| n.to_str()) == Some("Contents")
        && let Some(app_bundle) = contents.parent()
        && app_bundle
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        && let Some(bundle_parent) = app_bundle.parent()
    {
        dir = bundle_parent.to_path_buf();
    }

    // On Linux portable archives (<pkg>/bin/ceb2pdf + <pkg>/run.sh), place config & logs at <pkg>/.
    if cfg!(target_os = "linux")
        && dir.file_name().and_then(|n| n.to_str()) == Some("bin")
        && let Some(pkg_root) = dir.parent()
        && pkg_root.join("run.sh").exists()
    {
        dir = pkg_root.to_path_buf();
    }

    Some(dir)
}

fn is_system_install_dir(dir: &Path) -> bool {
    let s = dir
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if cfg!(target_os = "macos") && (s == "/applications" || s.starts_with("/applications/")) {
        return true;
    }
    if cfg!(target_os = "linux")
        && (s.starts_with("/usr/") || s.starts_with("/opt/") || s == "/usr" || s == "/opt")
    {
        return true;
    }
    if cfg!(target_os = "windows")
        && (s.contains("/program files/") || s.contains("/program files (x86)/"))
    {
        return true;
    }
    false
}

fn standard_config_dir() -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA")
            .filter(|s| !s.is_empty())
            .map(|p| PathBuf::from(p).join("ceb2pdf"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(|p| PathBuf::from(p).join("Library/Application Support/ceb2pdf"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(|p| PathBuf::from(p).join("ceb2pdf"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|s| !s.is_empty())
                    .map(|p| PathBuf::from(p).join(".config/ceb2pdf"))
            })
    }
}

fn dir_is_writable(dir: &Path) -> bool {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".ceb2pdf-write-probe-{}-{}",
        std::process::id(),
        seq
    ));
    if fs::write(&probe, b"").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

pub fn config_path() -> Option<PathBuf> {
    if let Some(pdir) = portable_dir()
        && !is_system_install_dir(&pdir)
        && dir_is_writable(&pdir)
    {
        return Some(pdir.join("ceb2pdf.ini"));
    }
    standard_config_dir().map(|d| d.join("ceb2pdf.ini"))
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!("ceb2pdf.ini.tmp.{}.{}", std::process::id(), seq));
    if let Err(err) = fs::write(&tmp, content) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(path, content)?;
    }
    Ok(())
}

impl AppConfig {
    pub fn load() -> (Self, Option<PathBuf>) {
        let path = config_path();
        let mut cfg = Self::default();

        if let Some(ref p) = path
            && let Ok(content) = fs::read_to_string(p)
        {
            cfg.apply_ini(&content, true);
        }

        (cfg, path)
    }

    pub fn apply_ini(&mut self, content: &str, check_output_dir_exists: bool) {
        let mut win_x: Option<i32> = None;
        let mut win_y: Option<i32> = None;
        let mut win_w: Option<u32> = None;
        let mut win_h: Option<u32> = None;

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim();
            match key {
                "theme_mode" => {
                    if let Ok(v) = val.parse::<i32>() {
                        self.theme_mode = v.clamp(0, 2);
                    }
                }
                "output_format_index" => {
                    if let Ok(v) = val.parse::<i32>() {
                        self.output_format_index = v.clamp(0, 3);
                    }
                }
                "custom_output_dir" => {
                    if !val.is_empty() {
                        let dir = PathBuf::from(val);
                        if !check_output_dir_exists || dir.is_dir() {
                            self.custom_output_dir = Some(dir);
                        }
                    }
                }
                "embed_stamps" => {
                    if let Some(b) = parse_bool(val) {
                        self.embed_stamps = b;
                    }
                }
                "embed_toc" => {
                    if let Some(b) = parse_bool(val) {
                        self.embed_toc = b;
                    }
                }
                "normalize_fonts" => {
                    if let Some(b) = parse_bool(val) {
                        self.normalize_fonts = b;
                    }
                }
                "verify_streams" => {
                    if let Some(b) = parse_bool(val) {
                        self.verify_streams = b;
                    }
                }
                "docx_page_breaks" => {
                    if let Some(b) = parse_bool(val) {
                        self.docx_page_breaks = b;
                    }
                }
                "worker_threads" => {
                    if let Ok(v) = val.parse::<i32>()
                        && v >= 1
                    {
                        self.worker_threads = Some(v);
                    }
                }
                "log_level" => {
                    if let Some(lvl) = crate::logger::Level::parse_str(val) {
                        self.log_level = lvl.to_index();
                    }
                }
                "single_instance" => {
                    if let Some(b) = parse_bool(val) {
                        self.single_instance = b;
                    }
                }
                "reader_sidebar_open" => {
                    if let Some(b) = parse_bool(val) {
                        self.reader_sidebar_open = b;
                    }
                }
                "window_x" => {
                    if let Ok(v) = val.parse::<i32>() {
                        win_x = Some(v);
                    }
                }
                "window_y" => {
                    if let Ok(v) = val.parse::<i32>() {
                        win_y = Some(v);
                    }
                }
                "window_width" => {
                    if let Ok(v) = val.parse::<u32>()
                        && (MIN_WINDOW_DIM..=MAX_WINDOW_DIM).contains(&v)
                    {
                        win_w = Some(v);
                    }
                }
                "window_height" => {
                    if let Ok(v) = val.parse::<u32>()
                        && (MIN_WINDOW_DIM..=MAX_WINDOW_DIM).contains(&v)
                    {
                        win_h = Some(v);
                    }
                }
                "window_maximized" => {
                    if let Some(b) = parse_bool(val) {
                        self.window_maximized = b;
                    }
                }
                _ => {}
            }
        }
        if let (Some(width), Some(height)) = (win_w, win_h) {
            self.window_geometry = Some(WindowGeometry {
                pos: win_x.zip(win_y),
                width,
                height,
            });
        }
    }

    pub fn to_ini_string(&self) -> String {
        let output_dir_str = self
            .custom_output_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let threads_str = self
            .worker_threads
            .map(|n| n.max(1).to_string())
            .unwrap_or_default();
        let geom_block = match self.window_geometry {
            Some(g) => {
                let pos_part = match g.pos {
                    Some((x, y)) => format!("window_x={x}\nwindow_y={y}\n"),
                    None => String::new(),
                };
                format!(
                    "{pos_part}window_width={}\nwindow_height={}\n",
                    g.width, g.height
                )
            }
            None => String::new(),
        };

        format!(
            "# ceb2pdf 便携配置文件（保存在程序所在目录，删除即可恢复默认设置）\n\
             # 注意：打开口令出于安全考虑不会被保存。\n\
             theme_mode={}\n\
             output_format_index={}\n\
             custom_output_dir={}\n\
             embed_stamps={}\n\
             embed_toc={}\n\
             normalize_fonts={}\n\
             verify_streams={}\n\
             docx_page_breaks={}\n\
             worker_threads={}\n\
             log_level={}\n\
             single_instance={}\n\
             reader_sidebar_open={}\n\
             {}\
             window_maximized={}\n",
            self.theme_mode.clamp(0, 2),
            self.output_format_index.clamp(0, 3),
            output_dir_str,
            self.embed_stamps,
            self.embed_toc,
            self.normalize_fonts,
            self.verify_streams,
            self.docx_page_breaks,
            threads_str,
            crate::logger::Level::from_index(self.log_level).as_config_str(),
            self.single_instance,
            self.reader_sidebar_open,
            geom_block,
            self.window_maximized,
        )
    }

    pub fn save(&self) -> Option<PathBuf> {
        let path = config_path()?;
        write_atomic(&path, &self.to_ini_string()).ok()?;
        Some(path)
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_preserves_reader_and_single_instance_flags() {
        let geom = WindowGeometry {
            pos: Some((-240, 110)),
            width: 1280,
            height: 820,
        };
        let cfg = AppConfig {
            theme_mode: 2,
            output_format_index: 1,
            single_instance: false,
            reader_sidebar_open: false,
            window_geometry: Some(geom),
            window_maximized: true,
            ..AppConfig::default()
        };
        let ini = cfg.to_ini_string();
        let mut parsed = AppConfig::default();
        assert!(parsed.single_instance);
        assert!(parsed.reader_sidebar_open);
        assert_eq!(parsed.window_geometry, None);
        assert!(!parsed.window_maximized);
        parsed.apply_ini(&ini, false);
        assert_eq!(parsed.theme_mode, 2);
        assert_eq!(parsed.output_format_index, 1);
        assert!(!parsed.single_instance);
        assert!(!parsed.reader_sidebar_open);
        assert_eq!(parsed.window_geometry, Some(geom));
        assert!(parsed.window_maximized);

        // Size-only geometry (e.g. Wayland where outer_position is unsupported) round-trips cleanly.
        let size_only = AppConfig {
            window_geometry: Some(WindowGeometry {
                pos: None,
                width: 1120,
                height: 760,
            }),
            ..AppConfig::default()
        };
        let mut parsed_size = AppConfig::default();
        parsed_size.apply_ini(&size_only.to_ini_string(), false);
        assert_eq!(
            parsed_size.window_geometry,
            Some(WindowGeometry {
                pos: None,
                width: 1120,
                height: 760,
            })
        );

        // Out-of-range dimensions and partial coordinates are handled safely.
        let mut bad_dims = AppConfig::default();
        bad_dims.apply_ini(
            "window_x=100\nwindow_width=70000\nwindow_height=50\nwindow_maximized=true\n",
            false,
        );
        assert_eq!(bad_dims.window_geometry, None);
        assert!(bad_dims.window_maximized);

        // Missing window_y drops only pos while keeping valid size.
        let mut partial_pos = AppConfig::default();
        partial_pos.apply_ini("window_x=100\nwindow_width=900\nwindow_height=600\n", false);
        assert_eq!(
            partial_pos.window_geometry,
            Some(WindowGeometry {
                pos: None,
                width: 900,
                height: 600,
            })
        );
    }

    #[test]
    fn write_atomic_persists_content_cleanly() {
        let dir = std::env::temp_dir().join(format!("ceb2pdf_cfg_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("ceb2pdf.ini");
        write_atomic(&target, "theme_mode=2\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "theme_mode=2\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
