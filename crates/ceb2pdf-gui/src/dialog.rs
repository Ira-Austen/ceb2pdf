use std::path::{Path, PathBuf};
use std::process::Command;

/// Open native file picker to select one or more `.ceb` files.
/// On Linux (UOS 20 / Kylin V10 SP1), tries XDG Desktop Portal first and gracefully falls back to `kdialog` / `zenity`.
pub fn pick_ceb_files() -> Vec<PathBuf> {
    if let Some(files) = rfd::FileDialog::new()
        .set_title("选择 CEB 文件")
        .add_filter("方正 CEB 文档", &["ceb", "CEB"])
        .pick_files()
    {
        if !files.is_empty() {
            return files;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(files) = linux_fallback_pick_files() {
            return files;
        }
    }

    Vec::new()
}

/// Open native folder picker (for batch input directory or custom output directory).
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    if let Some(dir) = rfd::FileDialog::new().set_title(title).pick_folder() {
        return Some(dir);
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = linux_fallback_pick_folder(title) {
            return Some(dir);
        }
    }

    None
}

/// Open a generated file with the OS default application (PDF viewer / Word / WPS).
pub fn open_file(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn();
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
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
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
            "*.ceb *.CEB|方正 CEB 文档",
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
            "--title=选择 CEB 文件",
            "--file-filter=方正 CEB 文档 (*.ceb) | *.ceb *.CEB",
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
