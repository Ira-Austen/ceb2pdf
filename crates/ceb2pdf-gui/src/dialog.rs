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
    match rfd::FileDialog::new()
        .set_title("选择 CEB / CEBX 文件")
        .add_filter("方正 CEB / CEBX 文档", &["ceb", "CEB", "cebx", "CEBX"])
        .pick_files()
    {
        Some(files) if !files.is_empty() => PickOutcome::Selected(files),
        Some(_) => PickOutcome::Cancelled,
        None => PickOutcome::Cancelled,
    }
}

#[cfg(target_os = "linux")]
fn rfd_pick_folder(title: &str) -> PickOutcome<PathBuf> {
    match rfd::FileDialog::new().set_title(title).pick_folder() {
        Some(dir) => PickOutcome::Selected(dir),
        None => PickOutcome::Cancelled,
    }
}

#[cfg(target_os = "linux")]
fn run_picker_cmd(cmd: &mut Command) -> PickOutcome<String> {
    let Ok(out) = cmd.output() else {
        return PickOutcome::Unavailable;
    };
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if stdout.trim().is_empty() {
            return PickOutcome::Cancelled;
        }
        return PickOutcome::Selected(stdout);
    }
    match out.status.code() {
        // Exit code 1 with empty stderr indicates a normal user cancellation.
        Some(1) if out.stderr.trim_ascii().is_empty() => PickOutcome::Cancelled,
        // Any other status (e.g. 255 invalid option, missing DISPLAY, crash) means broken backend.
        _ => PickOutcome::Unavailable,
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
    match run_picker_cmd(&mut kdialog) {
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
        match run_picker_cmd(&mut cmd) {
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
    match run_picker_cmd(&mut yad) {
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
    match run_picker_cmd(&mut kdialog) {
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
        match run_picker_cmd(&mut cmd) {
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
    match run_picker_cmd(&mut yad) {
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
