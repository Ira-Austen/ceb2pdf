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

/// Normalize Windows paths by converting `/` to `\` and stripping verbatim `\\?\`
/// prefixes from local drive paths (`\\?\C:\...` -> `C:\...`).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn normalize_win_path_str(raw: &str) -> String {
    let mut s = raw.replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\")
        && rest.len() >= 3
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && rest.as_bytes()[2] == b'\\'
    {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{}", rest);
    }
    s
}

#[cfg(target_os = "windows")]
pub(crate) fn normalize_win_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let norm = normalize_win_path_str(&raw);
    if norm == raw.as_ref() {
        path.to_path_buf()
    } else {
        PathBuf::from(norm)
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn normalize_win_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Spawn a detached helper command on Linux and reap its exit status on a background
/// thread so short-lived launchers like `xdg-open` never linger as zombie processes.
#[cfg(target_os = "linux")]
fn spawn_reaped(mut cmd: Command, label: &str) -> bool {
    match cmd.spawn() {
        Ok(mut child) => {
            let label = label.to_string();
            let _ = std::thread::Builder::new()
                .name("reap-launcher".to_string())
                .spawn(move || {
                    if let Err(e) = child.wait() {
                        log_debug!("dialog", "wait({label}) failed: {e}");
                    }
                });
            true
        }
        Err(e) => {
            log_warn!("dialog", "{label} spawn failed: {e}");
            false
        }
    }
}

/// Open a generated file with the OS default application (PDF viewer / Word / WPS).
pub fn open_file(path: &Path) {
    let path = normalize_win_path(path);
    log_debug!("dialog", "open_file: {}", path.display());
    #[cfg(target_os = "windows")]
    {
        if let Err(e) = Command::new("explorer.exe").arg(&path).spawn() {
            log_warn!("dialog", "explorer.exe spawn failed: {}", e);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Err(e) = Command::new("open").arg(&path).spawn() {
            log_warn!("dialog", "open spawn failed: {}", e);
        }
    }

    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(&path);
        spawn_reaped(cmd, "xdg-open");
    }
}

/// Reveal and highlight a file in the native OS file manager
/// (Windows Explorer, macOS Finder, UOS DDE File Manager, Kylin Peony, or xdg-open).
pub fn reveal_in_file_manager(path: &Path) {
    let path = normalize_win_path(path);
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
        if let Err(e) = Command::new("open").arg("-R").arg(&path).spawn() {
            log_warn!("dialog", "open -R failed: {}", e);
        }
    }

    #[cfg(target_os = "linux")]
    {
        // UOS 20 DDE file manager
        let mut dde = Command::new("dde-file-manager");
        dde.arg("--show-item").arg(&path);
        if spawn_reaped(dde, "dde-file-manager") {
            return;
        }
        // Kylin V10 SP1 UKUI Peony file manager
        let mut peony = Command::new("peony");
        peony.arg("--show-items").arg(&path);
        if spawn_reaped(peony, "peony") {
            return;
        }
        if let Some(parent) = path.parent() {
            let mut xdg = Command::new("xdg-open");
            xdg.arg(parent);
            spawn_reaped(xdg, "xdg-open parent");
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

/// On Linux (especially Kylin V10 SP1 / UKUI / UOS where `kdialog`/`zenity` may not be
/// installed and `xdg-desktop-portal` may be absent), try a resilient native picker chain:
/// 1. `kdialog` (Qt5 native)
/// 2. self `--internal-gtk-dialog` (runtime `dlopen("libgtk-3.so.0")`, zero link deps)
/// 3. `zenity` / `qarma` / `yad` (explicitly omitting `--no-markup` for Zenity 3.32)
/// 4. `python3` GUI fallback (`PyQt5` -> `PySide2` -> `gi.Gtk` -> `tkinter`)
/// 5. `rfd` (`xdg-desktop-portal`, treating `< 500ms` empty return as `Unavailable`)
///
/// If every OS backend reports `Unavailable`, the caller opens the built-in Slint browser.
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
        return PickOutcome::Unavailable;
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
        return PickOutcome::Unavailable;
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
fn run_picker_cmd(
    backend: &str,
    cmd: &mut Command,
    strict_exit_codes: bool,
) -> PickOutcome<Vec<u8>> {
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
        let stdout = out.stdout;
        let line_count = stdout
            .split(|&b| b == b'\n')
            .filter(|line| !trim_ascii_ws(line).is_empty())
            .count();
        if line_count == 0 {
            log_info!(
                "dialog",
                "picker={} exit=0 elapsed={}ms outcome=Cancelled(empty)",
                backend,
                elapsed_ms
            );
            return PickOutcome::Cancelled;
        }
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
        // Helpers with strict exit-code contracts (gtk3-dlopen, python3) always exit 1 on cancel
        // and 2 when unavailable — ignore benign GTK/Qt theme warnings on stderr.
        Some(1) if strict_exit_codes => {
            if stderr.is_empty() {
                log_info!(
                    "dialog",
                    "picker={} exit=1 elapsed={}ms outcome=Cancelled",
                    backend,
                    elapsed_ms
                );
            } else {
                log_info!(
                    "dialog",
                    "picker={} exit=1 elapsed={}ms outcome=Cancelled stderr={:?}",
                    backend,
                    elapsed_ms,
                    stderr
                );
            }
            PickOutcome::Cancelled
        }
        // External CLI pickers (kdialog/zenity/qarma/yad) may emit benign GTK/Qt warnings on stderr.
        // Only treat an instant (<250ms) exit 1 with non-benign stderr as Unavailable.
        Some(1) if stderr.is_empty() || elapsed_ms >= 250 || is_benign_gui_stderr(&stderr) => {
            if stderr.is_empty() {
                log_info!(
                    "dialog",
                    "picker={} exit=1 elapsed={}ms outcome=Cancelled",
                    backend,
                    elapsed_ms
                );
            } else {
                log_info!(
                    "dialog",
                    "picker={} exit=1 elapsed={}ms outcome=Cancelled stderr={:?}",
                    backend,
                    elapsed_ms,
                    stderr
                );
            }
            PickOutcome::Cancelled
        }
        // Any other status (e.g. 2 unavailable, 255 invalid option, crash) means broken backend.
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

/// Returns true when every non-empty stderr line looks like a harmless GTK/GLib/Qt/Fontconfig
/// warning rather than a fatal CLI option or display connection error.
#[cfg(any(target_os = "linux", test))]
fn is_benign_gui_stderr(stderr: &str) -> bool {
    let mut saw_line = false;
    for raw in stderr.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        saw_line = true;
        let lower = line.to_ascii_lowercase();
        let benign = lower.contains("gtk-warning")
            || lower.contains("gtk-message")
            || lower.contains("gtk-critical")
            || lower.contains("glib-gobject-warning")
            || lower.contains("glib-gio-warning")
            || lower.contains("gdk-warning")
            || lower.contains("dbind-warning")
            || lower.contains("at-spi")
            || lower.contains("atk-bridge")
            || lower.contains("libpng warning")
            || lower.contains("fontconfig warning")
            || lower.contains("qsocketnotifier")
            || lower.contains("qt.qpa.")
            || lower.contains("kf.")
            || lower.contains("theme parsing error")
            || lower.contains("failed to load module");
        if !benign {
            return false;
        }
    }
    saw_line
}

#[cfg(target_os = "linux")]
fn try_self_gtk_dialog(mode: &str, title: &str, dir: &str) -> PickOutcome<Vec<u8>> {
    let Ok(exe) = std::env::current_exe() else {
        return PickOutcome::Unavailable;
    };
    let mut cmd = Command::new(exe);
    cmd.env("GTK_USE_PORTAL", "0")
        .args(["--internal-gtk-dialog", mode, title, dir]);
    let label = format!("gtk3-dlopen({mode})");
    run_picker_cmd(&label, &mut cmd, true)
}

#[cfg(target_os = "linux")]
const PYTHON_PICKER_SCRIPT: &str = r#"
import os, sys
mode, title, start_dir = sys.argv[1], sys.argv[2], sys.argv[3]
os.environ["GTK_USE_PORTAL"] = "0"

def emit(paths):
    paths = [p for p in paths if p]
    if not paths:
        sys.exit(1)
    for p in paths:
        print(p)
    sys.exit(0)

# 1. PyQt5 / PySide2
for mod_name in ("PyQt5.QtWidgets", "PySide2.QtWidgets"):
    try:
        mod = __import__(mod_name, fromlist=["QApplication", "QFileDialog"])
        app = mod.QApplication.instance() or mod.QApplication([])
        if mode == "folder":
            p = mod.QFileDialog.getExistingDirectory(None, title, start_dir)
            emit([p])
        else:
            files, _ = mod.QFileDialog.getOpenFileNames(
                None, title, start_dir,
                "方正 CEB / CEBX 文档 (*.ceb *.CEB *.cebx *.CEBX);;所有文件 (*)"
            )
            emit(files)
    except Exception:
        pass

# 2. PyGObject GTK3
try:
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk
    action = Gtk.FileChooserAction.SELECT_FOLDER if mode == "folder" else Gtk.FileChooserAction.OPEN
    dlg = Gtk.FileChooserDialog(title=title, action=action)
    dlg.add_buttons("取消", Gtk.ResponseType.CANCEL, "选择" if mode == "folder" else "打开", Gtk.ResponseType.OK)
    if start_dir and os.path.isdir(start_dir):
        dlg.set_current_folder(start_dir)
    if mode != "folder":
        dlg.set_select_multiple(True)
        f1 = Gtk.FileFilter(); f1.set_name("方正 CEB / CEBX 文档 (*.ceb, *.cebx)")
        for pat in ("*.ceb", "*.CEB", "*.cebx", "*.CEBX"): f1.add_pattern(pat)
        dlg.add_filter(f1)
        f2 = Gtk.FileFilter(); f2.set_name("所有文件"); f2.add_pattern("*")
        dlg.add_filter(f2)
    resp = dlg.run()
    res = [dlg.get_filename()] if (resp == Gtk.ResponseType.OK and mode == "folder") else (dlg.get_filenames() if resp == Gtk.ResponseType.OK else [])
    dlg.destroy()
    while Gtk.events_pending(): Gtk.main_iteration()
    emit(res)
except Exception:
    pass

# 3. Tkinter
try:
    import tkinter as tk
    from tkinter import filedialog
    root = tk.Tk(); root.withdraw()
    if mode == "folder":
        p = filedialog.askdirectory(title=title, initialdir=start_dir)
        root.destroy()
        emit([p])
    else:
        files = filedialog.askopenfilenames(
            title=title, initialdir=start_dir,
            filetypes=[("方正 CEB / CEBX 文档", "*.ceb *.CEB *.cebx *.CEBX"), ("所有文件", "*.*")]
        )
        root.destroy()
        emit(list(files))
except Exception as e:
    sys.stderr.write(str(e) + "\n")
    sys.exit(2)
sys.exit(2)
"#;

#[cfg(target_os = "linux")]
fn try_python_dialog(mode: &str, title: &str, dir: &str) -> PickOutcome<Vec<u8>> {
    let mut cmd = Command::new("python3");
    cmd.env("GTK_USE_PORTAL", "0")
        .args(["-c", PYTHON_PICKER_SCRIPT, mode, title, dir]);
    let label = format!("python3({mode})");
    run_picker_cmd(&label, &mut cmd, true)
}

#[cfg(target_os = "linux")]
fn trim_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(target_os = "linux")]
fn parse_lines(stdout: Vec<u8>) -> PickOutcome<Vec<PathBuf>> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let paths: Vec<PathBuf> = stdout
        .split(|&b| b == b'\n')
        .map(trim_ascii_ws)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(OsString::from_vec(s.to_vec())))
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
    match run_picker_cmd("kdialog(files)", &mut kdialog, false) {
        PickOutcome::Selected(s) => return parse_lines(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 2. Self-spawned runtime-dlopen GTK3 dialog (no external CLI binary required)
    match try_self_gtk_dialog("files", "选择 CEB / CEBX 文件", &dir) {
        PickOutcome::Selected(s) => return parse_lines(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 3. zenity / qarma (GTK native — explicitly omit --no-markup for Zenity 3.32 compatibility)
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
        match run_picker_cmd(&label, &mut cmd, false) {
            PickOutcome::Selected(s) => return parse_lines(s),
            PickOutcome::Cancelled => return PickOutcome::Cancelled,
            PickOutcome::Unavailable => {}
        }
    }

    // 4. yad
    let mut yad = Command::new("yad");
    yad.args([
        "--file",
        "--multiple",
        "--separator=\n",
        "--title=选择 CEB / CEBX 文件",
        "--file-filter=方正 CEB / CEBX 文档 | *.ceb *.CEB *.cebx *.CEBX",
        "--file-filter=所有文件 | *",
    ]);
    match run_picker_cmd("yad(files)", &mut yad, false) {
        PickOutcome::Selected(s) => return parse_lines(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 5. python3 GUI fallback (PyQt5 / PySide2 / gi.Gtk / tkinter)
    match try_python_dialog("files", "选择 CEB / CEBX 文件", &dir) {
        PickOutcome::Selected(s) => parse_lines(s),
        PickOutcome::Cancelled => PickOutcome::Cancelled,
        PickOutcome::Unavailable => PickOutcome::Unavailable,
    }
}

#[cfg(target_os = "linux")]
fn try_cli_pick_folder(title: &str, parent_x11_id: Option<u32>) -> PickOutcome<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let dir = start_dir();
    let parse_one = |s: Vec<u8>| {
        let p = trim_ascii_ws(&s);
        if p.is_empty() {
            PickOutcome::Cancelled
        } else {
            PickOutcome::Selected(PathBuf::from(OsString::from_vec(p.to_vec())))
        }
    };

    // 1. kdialog
    let mut kdialog = Command::new("kdialog");
    if let Some(xid) = parent_x11_id {
        kdialog.args(["--attach", &xid.to_string()]);
    }
    kdialog.args(["--getexistingdirectory", &dir, "--title", title]);
    match run_picker_cmd("kdialog(folder)", &mut kdialog, false) {
        PickOutcome::Selected(s) => return parse_one(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 2. Self-spawned runtime-dlopen GTK3 dialog
    match try_self_gtk_dialog("folder", title, &dir) {
        PickOutcome::Selected(s) => return parse_one(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 3. zenity / qarma (omit --no-markup)
    for bin in ["zenity", "qarma"] {
        let mut cmd = Command::new(bin);
        cmd.args([
            "--file-selection",
            "--directory",
            &format!("--title={}", title),
        ]);
        let label = format!("{bin}(folder)");
        match run_picker_cmd(&label, &mut cmd, false) {
            PickOutcome::Selected(s) => return parse_one(s),
            PickOutcome::Cancelled => return PickOutcome::Cancelled,
            PickOutcome::Unavailable => {}
        }
    }

    // 4. yad
    let mut yad = Command::new("yad");
    yad.args(["--file", "--directory", &format!("--title={}", title)]);
    match run_picker_cmd("yad(folder)", &mut yad, false) {
        PickOutcome::Selected(s) => return parse_one(s),
        PickOutcome::Cancelled => return PickOutcome::Cancelled,
        PickOutcome::Unavailable => {}
    }

    // 5. python3 GUI fallback
    match try_python_dialog("folder", title, &dir) {
        PickOutcome::Selected(s) => parse_one(s),
        PickOutcome::Cancelled => PickOutcome::Cancelled,
        PickOutcome::Unavailable => PickOutcome::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::is_benign_gui_stderr;

    #[test]
    fn benign_gtk_and_qt_warnings_recognized() {
        let gtk_stderr = "\
Gtk-Message: 12:55:01.123: Failed to load module \"canberra-gtk-module\"\n\
(ceb2pdf:1234): Gtk-WARNING **: 12:55:01.456: Theme parsing error: gtk.css:10:5: Expected semicolon\n\
(ceb2pdf:1234): dbind-WARNING **: 12:55:01.500: Couldn't connect to accessibility bus\n\
libpng warning: iCCP: known incorrect sRGB profile";
        assert!(is_benign_gui_stderr(gtk_stderr));

        let qt_stderr = "QSocketNotifier: Can only be used with threads started with QThread";
        assert!(is_benign_gui_stderr(qt_stderr));
    }

    #[test]
    fn real_cli_errors_not_marked_benign() {
        assert!(!is_benign_gui_stderr(""));
        assert!(!is_benign_gui_stderr("zenity: Unknown option --no-markup"));
        assert!(!is_benign_gui_stderr("cannot open display: :99"));
        assert!(!is_benign_gui_stderr(
            "Gtk-WARNING **: theme issue\nFatal: segmentation fault"
        ));
    }

    #[test]
    fn normalize_win_path_strips_verbatim_prefix_and_normalizes_slashes() {
        assert_eq!(
            super::normalize_win_path_str(r"\\?\C:\Users\test/doc.ceb"),
            r"C:\Users\test\doc.ceb"
        );
        assert_eq!(
            super::normalize_win_path_str(r"\\?\UNC\server\share/doc.ceb"),
            r"\\server\share\doc.ceb"
        );
        assert_eq!(
            super::normalize_win_path_str(r"D:/work/file.pdf"),
            r"D:\work\file.pdf"
        );
        assert_eq!(
            super::normalize_win_path_str(r"\\?\Volume{abc}\foo.ceb"),
            r"\\?\Volume{abc}\foo.ceb"
        );
    }
}
