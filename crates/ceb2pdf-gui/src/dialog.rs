use std::path::{Path, PathBuf};
use std::process::Command;

/// Open native file picker to select one or more `.ceb` or `.cebx` files.
/// On Linux (UOS 20 / Kylin V10 SP1), tries XDG Desktop Portal first and only falls back
/// to `kdialog` / `zenity` if the portal returns immediately (unavailable), not on user cancel.
pub fn pick_ceb_files() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    let started = std::time::Instant::now();

    if let Some(files) = rfd::FileDialog::new()
        .set_title("选择 CEB / CEBX 文件")
        .add_filter("方正 CEB / CEBX 文档", &["ceb", "CEB", "cebx", "CEBX"])
        .pick_files()
    {
        if !files.is_empty() {
            return files;
        }
        return Vec::new();
    }

    #[cfg(target_os = "linux")]
    {
        if started.elapsed().as_millis() < 150 {
            if let Some(files) = linux_fallback_pick_files() {
                return files;
            }
        }
    }

    Vec::new()
}

/// Open native folder picker (for batch input directory or custom output directory).
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    let started = std::time::Instant::now();

    if let Some(dir) = rfd::FileDialog::new().set_title(title).pick_folder() {
        return Some(dir);
    }

    #[cfg(target_os = "linux")]
    {
        if started.elapsed().as_millis() < 150 {
            if let Some(dir) = linux_fallback_pick_folder(title) {
                return Some(dir);
            }
        }
    }

    None
}

/// Open a generated file with the OS default application (PDF viewer / Word / WPS).
pub fn open_file(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer.exe").arg(path).spawn();
    }

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }

    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

/// Reveal and highlight a file in the native OS file manager
/// (Windows Explorer, macOS Finder, UOS DDE File Manager, Kylin Peony, or xdg-open).
pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }

    #[cfg(target_os = "linux")]
    {
        // UOS 20 DDE file manager
        if Command::new("dde-file-manager")
            .arg("--show-item")
            .arg(path)
            .spawn()
            .is_ok()
        {
            return;
        }
        // Kylin V10 SP1 UKUI Peony file manager
        if Command::new("peony")
            .arg("--show-items")
            .arg(path)
            .spawn()
            .is_ok()
        {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_fallback_pick_files() -> Option<Vec<PathBuf>> {
    // Try kdialog (Qt/DDE/UKUI)
    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            "--multiple",
            "--separate-output",
            ".",
            "*.ceb *.CEB *.cebx *.CEBX|方正 CEB / CEBX 文档",
        ])
        .output()
    {
        if out.status.success() {
            let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            if !paths.is_empty() {
                return Some(paths);
            }
        }
    }

    // Try zenity (GTK)
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--multiple",
            "--separator=\n",
            "--title=选择 CEB / CEBX 文件",
            "--file-filter=方正 CEB / CEBX 文档 (*.ceb, *.cebx) | *.ceb *.CEB *.cebx *.CEBX",
        ])
        .output()
    {
        if out.status.success() {
            let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            if !paths.is_empty() {
                return Some(paths);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_fallback_pick_folder(title: &str) -> Option<PathBuf> {
    if let Ok(out) = Command::new("kdialog")
        .args(["--getexistingdirectory", ".", "--title", title])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    if let Ok(out) = Command::new("zenity")
        .args(["--file-selection", "--directory", "--title", title])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}
