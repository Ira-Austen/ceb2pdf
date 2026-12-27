use std::path::{Path, PathBuf};
use std::process::Command;

/// Result of a native file/folder picker call.
/// Distinguishes user cancellation from missing/broken dialog backends so the UI
/// neither double-prompts on cancel nor silently ignores broken pickers on Kylin/UOS.
#[derive(Debug)]
pub enum PickOutcome<T> {
    Selected(T),
    Cancelled,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Unavailable,
}

/// Open native file picker to select one or more `.ceb` or `.cebx` files.
pub fn pick_ceb_files(parent_x11_id: Option<u32>) -> PickOutcome<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        linux_pick_files(parent_x11_id)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = parent_x11_id;
        match rfd::FileDialog::new()
            .set_title("选择 CEB / CEBX 文件")
            .add_filter("方正 CEB / CEBX 文档", &["ceb", "CEB", "cebx", "CEBX"])
            .pick_files()
        {
            Some(files) if !files.is_empty() => PickOutcome::Selected(files),
            _ => PickOutcome::Cancelled,
        }
    }
}

/// Open native folder picker (for batch input directory or custom output directory).
pub fn pick_folder(title: &str, parent_x11_id: Option<u32>) -> PickOutcome<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        linux_pick_folder(title, parent_x11_id)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = parent_x11_id;
        match rfd::FileDialog::new().set_title(title).pick_folder() {
            Some(dir) => PickOutcome::Selected(dir),
            None => PickOutcome::Cancelled,
        }
    }
}

/// Open a generated file with the OS default application (PDF viewer / Word / WPS).
pub fn open_file(path: &Path) {
    log_debug!("dialog", "open_file: {}", path.display());
    #[cfg(target_os = "windows")]
    {
        if let Err(e) = Command::new("explorer.exe").arg(path).spawn() {
            log_warn!("dialog", "explorer.exe spawn failed: {}", e);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Err(e) = Command::new("open").arg(path).spawn() {
            log_warn!("dialog", "open spawn failed: {}", e);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Err(e) = Command::new("xdg-open").arg(path).spawn() {
            log_warn!("dialog", "xdg-open spawn failed: {}", e);
        }
    }
}

/// Reveal and highlight a file in the native OS file manager
/// (Windows Explorer, macOS Finder, UOS DDE File Manager, Kylin Peony, or xdg-open).
pub fn reveal_in_file_manager(path: &Path) {
    log_debug!("dialog", "reveal_in_file_manager: {}", path.display());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        if let Err(e) = Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
        {
            log_warn!("dialog", "explorer.exe /select failed: {}", e);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Err(e) = Command::new("open").arg("-R").arg(path).spawn() {
            log_warn!("dialog", "open -R failed: {}", e);
        }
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
            if let Err(e) = Command::new("xdg-open").arg(parent).spawn() {
                log_warn!("dialog", "xdg-open parent dir failed: {}", e);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn start_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string())
}

/// On Kylin V10 SP1 / UKUI / UOS, `rfd 0.15`'s internal `zenity` fallback passes
/// `--no-markup` to `zenity --file-selection`, which fails immediately on Zenity 3.32
/// (`--no-markup is not supported for this dialog`). Prefer native CLI pickers directly
/// on domestic desktops, and fall back to `rfd` portal only when none are available.
#[cfg(target_os = "linux")]
fn linux_pick_files(parent_x11_id: Option<u32>) -> PickOutcome<Vec<PathBuf>> {
    if crate::linux_desktop::is_domestic_desktop() {
        let cli = try_cli_pick_files(parent_x11_id);
        if !matches!(cli, PickOutcome::Unavailable) {
            return cli;
        }
        let started = std::time::Instant::now();
        let res = rfd_pick_files();
        if matches!(res, PickOutcome::Selected(_)) {
            return res;
        }
        if started.elapsed().as_millis() < 500 {
            return PickOutcome::Unavailable;
        }
        return PickOutcome::Cancelled;
    }

    let started = std::time::Instant::now();
    let res = rfd_pick_files();
    if matches!(res, PickOutcome::Selected(_)) {
        return res;
    }
    if started.elapsed().as_millis() < 500 {
        let cli = try_cli_pick_files(parent_x11_id);
        if !matches!(cli, PickOutcome::Unavailable) {
            return cli;
        }
    }
    PickOutcome::Cancelled
}

#[cfg(target_os = "linux")]
fn linux_pick_folder(title: &str, parent_x11_id: Option<u32>) -> PickOutcome<PathBuf> {
    if crate::linux_desktop::is_domestic_desktop() {
        let cli = try_cli_pick_folder(title, parent_x11_id);
        if !matches!(cli, PickOutcome::Unavailable) {
            return cli;
        }
        let started = std::time::Instant::now();
        let res = rfd_pick_folder(title);
        if matches!(res, PickOutcome::Selected(_)) {
            return res;
        }
        if started.elapsed().as_millis() < 500 {
            return PickOutcome::Unavailable;
        }
        return PickOutcome::Cancelled;
    }

    let started = std::time::Instant::now();
    let res = rfd_pick_folder(title);
    if matches!(res, PickOutcome::Selected(_)) {
        return res;
    }
    if started.elapsed().as_millis() < 500 {
        let cli = try_cli_pick_folder(title, parent_x11_id);
        if !matches!(cli, PickOutcome::Unavailable) {
            return cli;
        }
    }
    PickOutcome::Cancelled
}

#[cfg(target_os = "linux")]
fn rfd_pick_files() -> PickOutcome<Vec<PathBuf>> {
    let started = std::time::Instant::now();
    let res = match rfd::FileDialog::new()
        .set_title("选择 CEB / CEBX 文件")
        .add_filter("方正 CEB / CEBX 文档", &["ceb", "CEB", "cebx", "CEBX"])
        .pick_files()
    {
        Some(files) if !files.is_empty() => PickOutcome::Selected(files),
        Some(_) => PickOutcome::Cancelled,
        None => PickOutcome::Cancelled,
    };
    let summary = match &res {
        PickOutcome::Selected(v) => format!("Selected({})", v.len()),
        PickOutcome::Cancelled => "Cancelled".to_string(),
        PickOutcome::Unavailable => "Unavailable".to_string(),
    };
    log_info!(
        "dialog",
        "picker=rfd(files) elapsed={}ms outcome={}",
        started.elapsed().as_millis(),
        summary
    );
    res
}

#[cfg(target_os = "linux")]
fn rfd_pick_folder(title: &str) -> PickOutcome<PathBuf> {
    let started = std::time::Instant::now();
    let res = match rfd::FileDialog::new().set_title(title).pick_folder() {
        Some(dir) => PickOutcome::Selected(dir),
        None => PickOutcome::Cancelled,
    };
    let summary = match &res {
        PickOutcome::Selected(_) => "Selected(1)",
        PickOutcome::Cancelled => "Cancelled",
        PickOutcome::Unavailable => "Unavailable",
    };
    log_info!(
        "dialog",
        "picker=rfd(folder) elapsed={}ms outcome={}",
        started.elapsed().as_millis(),
        summary
    );
    res
}

#[cfg(target_os = "linux")]
fn run_picker_cmd(backend: &str, cmd: &mut Command) -> PickOutcome<String> {
    let started = std::time::Instant::now();
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            log_debug!("dialog", "picker={} unavailable ({})", backend, e);
            return PickOutcome::Unavailable;
        }
    };
    let elapsed_ms = started.elapsed().as_millis();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if stdout.trim().is_empty() {
            log_info!(
                "dialog",
                "picker={} exit=0 elapsed={}ms outcome=Cancelled(empty)",
                backend,
                elapsed_ms
            );
            return PickOutcome::Cancelled;
        }
        let line_count = stdout.lines().filter(|s| !s.trim().is_empty()).count();
        log_info!(
            "dialog",
            "picker={} exit=0 elapsed={}ms outcome=Selected({})",
            backend,
            elapsed_ms,
            line_count
        );
        return PickOutcome::Selected(stdout);
    }
    match out.status.code() {
        // Exit code 1 with empty stderr indicates a normal user cancellation.
        Some(1) if stderr.is_empty() => {
            log_info!(
                "dialog",
                "picker={} exit=1 elapsed={}ms outcome=Cancelled",
                backend,
                elapsed_ms
            );
            PickOutcome::Cancelled
        }
        // Any other status (e.g. 255 invalid option, missing DISPLAY, crash) means broken backend.
        code => {
            log_warn!(
                "dialog",
                "picker={} exit={:?} elapsed={}ms outcome=Unavailable stderr={:?}",
                backend,
                code,
                elapsed_ms,
                stderr
            );
            PickOutcome::Unavailable
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_lines(stdout: String) -> PickOutcome<Vec<PathBuf>> {
    let paths: Vec<PathBuf> = stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        PickOutcome::Cancelled
    } else {
        PickOutcome::Selected(paths)
    }
}

#[cfg(target_os = "linux")]
fn try_cli_pick_files(parent_x11_id: Option<u32>) -> PickOutcome<Vec<PathBuf>> {
    let dir = start_dir();

    // 1. kdialog (Qt native — best fit for UKUI/Kylin and DDE/UOS)
    let mut kdialog = Command::new("kdialog");
    if let Some(xid) = parent_x11_id {
        kdialog.args(["--attach", &xid.to_string()]);
    }
    kdialog.args([
        "--title",
        "选择 CEB / CEBX 文件",
        "--getopenfilename",
        "--multiple",
        "--separate-output",
        &dir,
        "*.ceb *.CEB *.cebx *.CEBX|方正 CEB / CEBX 文档\n*|所有文件",
    ]);
    match run_picker_cmd("kdialog(files)", &mut kdialog) {
        PickOutcome::Selected(s) => return parse_lines(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 2. zenity (GTK native — explicitly omit --no-markup for Zenity 3.32 compatibility)
    for bin in ["zenity", "qarma"] {
        let mut cmd = Command::new(bin);
        cmd.args([
            "--file-selection",
            "--multiple",
            "--separator=\n",
            "--title=选择 CEB / CEBX 文件",
            "--file-filter=方正 CEB / CEBX 文档 (*.ceb, *.cebx) | *.ceb *.CEB *.cebx *.CEBX",
            "--file-filter=所有文件 | *",
        ]);
        let label = format!("{bin}(files)");
        match run_picker_cmd(&label, &mut cmd) {
            PickOutcome::Selected(s) => return parse_lines(s),
            PickOutcome::Cancelled => return PickOutcome::Cancelled,
            PickOutcome::Unavailable => {}
        }
    }

    // 3. yad
    let mut yad = Command::new("yad");
    yad.args([
        "--file",
        "--multiple",
        "--separator=\n",
        "--title=选择 CEB / CEBX 文件",
        "--file-filter=方正 CEB / CEBX 文档 | *.ceb *.CEB *.cebx *.CEBX",
        "--file-filter=所有文件 | *",
    ]);
    match run_picker_cmd("yad(files)", &mut yad) {
        PickOutcome::Selected(s) => parse_lines(s),
        PickOutcome::Cancelled => PickOutcome::Cancelled,
        PickOutcome::Unavailable => PickOutcome::Unavailable,
    }
}

#[cfg(target_os = "linux")]
fn try_cli_pick_folder(title: &str, parent_x11_id: Option<u32>) -> PickOutcome<PathBuf> {
    let dir = start_dir();

    // 1. kdialog
    let mut kdialog = Command::new("kdialog");
    if let Some(xid) = parent_x11_id {
        kdialog.args(["--attach", &xid.to_string()]);
    }
    kdialog.args(["--getexistingdirectory", &dir, "--title", title]);
    match run_picker_cmd("kdialog(folder)", &mut kdialog) {
        PickOutcome::Selected(s) => {
            let p = s.trim();
            return if p.is_empty() {
                PickOutcome::Cancelled
            } else {
                PickOutcome::Selected(PathBuf::from(p))
            };
        }
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 2. zenity / qarma (omit --no-markup)
    for bin in ["zenity", "qarma"] {
        let mut cmd = Command::new(bin);
        cmd.args([
            "--file-selection",
            "--directory",
            &format!("--title={}", title),
        ]);
        let label = format!("{bin}(folder)");
        match run_picker_cmd(&label, &mut cmd) {
            PickOutcome::Selected(s) => {
                let p = s.trim();
                return if p.is_empty() {
                    PickOutcome::Cancelled
                } else {
                    PickOutcome::Selected(PathBuf::from(p))
                };
            }
            PickOutcome::Cancelled => return PickOutcome::Cancelled,
            PickOutcome::Unavailable => {}
        }
    }

    // 3. yad
    let mut yad = Command::new("yad");
    yad.args(["--file", "--directory", &format!("--title={}", title)]);
    match run_picker_cmd("yad(folder)", &mut yad) {
        PickOutcome::Selected(s) => {
            let p = s.trim();
            if p.is_empty() {
                PickOutcome::Cancelled
            } else {
                PickOutcome::Selected(PathBuf::from(p))
            }
        }
        PickOutcome::Cancelled => PickOutcome::Cancelled,
        PickOutcome::Unavailable => PickOutcome::Unavailable,
    }
}
