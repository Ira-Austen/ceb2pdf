use std::fs;
use std::path::PathBuf;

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
        }
    }
}

pub fn portable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();

    // On macOS, keep ceb2pdf.ini / logs beside ceb2pdf.app rather than inside the signed bundle.
    if cfg!(target_os = "macos")
        && dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
    {
        if let Some(contents) = dir.parent() {
            if contents.file_name().and_then(|n| n.to_str()) == Some("Contents") {
                if let Some(app_bundle) = contents.parent() {
                    if app_bundle
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
                    {
                        if let Some(bundle_parent) = app_bundle.parent() {
                            dir = bundle_parent.to_path_buf();
                        }
                    }
                }
            }
        }
    }

    // On Linux portable archives (<pkg>/bin/ceb2pdf + <pkg>/run.sh), place config & logs at <pkg>/.
    if cfg!(target_os = "linux") && dir.file_name().and_then(|n| n.to_str()) == Some("bin") {
        if let Some(pkg_root) = dir.parent() {
            if pkg_root.join("run.sh").exists() {
                dir = pkg_root.to_path_buf();
            }
        }
    }

    Some(dir)
}

pub fn config_path() -> Option<PathBuf> {
    portable_dir().map(|d| d.join("ceb2pdf.ini"))
}

impl AppConfig {
    pub fn load() -> (Self, Option<PathBuf>) {
        let path = config_path();
        let mut cfg = Self::default();

        if let Some(ref p) = path {
            if let Ok(content) = fs::read_to_string(p) {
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
                                cfg.theme_mode = v.clamp(0, 2);
                            }
                        }
                        "output_format_index" => {
                            if let Ok(v) = val.parse::<i32>() {
                                cfg.output_format_index = v.clamp(0, 3);
                            }
                        }
                        "custom_output_dir" => {
                            if !val.is_empty() {
                                let dir = PathBuf::from(val);
                                if dir.is_dir() {
                                    cfg.custom_output_dir = Some(dir);
                                }
                            }
                        }
                        "embed_stamps" => {
                            if let Some(b) = parse_bool(val) {
                                cfg.embed_stamps = b;
                            }
                        }
                        "embed_toc" => {
                            if let Some(b) = parse_bool(val) {
                                cfg.embed_toc = b;
                            }
                        }
                        "normalize_fonts" => {
                            if let Some(b) = parse_bool(val) {
                                cfg.normalize_fonts = b;
                            }
                        }
                        "verify_streams" => {
                            if let Some(b) = parse_bool(val) {
                                cfg.verify_streams = b;
                            }
                        }
                        "docx_page_breaks" => {
                            if let Some(b) = parse_bool(val) {
                                cfg.docx_page_breaks = b;
                            }
                        }
                        "worker_threads" => {
                            if let Ok(v) = val.parse::<i32>() {
                                if v >= 1 {
                                    cfg.worker_threads = Some(v);
                                }
                            }
                        }
                        "log_level" => {
                            if let Some(lvl) = crate::logger::Level::parse_str(val) {
                                cfg.log_level = lvl.to_index();
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        (cfg, path)
    }

    pub fn save(&self) -> Option<PathBuf> {
        let path = config_path()?;
        let output_dir_str = self
            .custom_output_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let threads_str = self
            .worker_threads
            .map(|n| n.max(1).to_string())
            .unwrap_or_default();

        let text = format!(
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
             log_level={}\n",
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
        );

        fs::write(&path, text).ok()?;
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
