//! Lightweight pure-Rust portable diagnostic logger and panic/crash recorder.
//! Zero extra crate dependencies; `GLIBC <= 2.28` safe.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB before rotating to ceb2pdf.log.1
const LOG_FILE_NAME: &str = "ceb2pdf.log";
const ROTATED_FILE_NAME: &str = "ceb2pdf.log.1";
const CRASH_FILE_NAME: &str = "ceb2pdf-last-error.log";

/// Severity rank: lower number is more severe (`Error=0, Warn=1, Info=2, Debug=3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl Level {
    pub fn from_index(idx: i32) -> Self {
        match idx.clamp(0, 3) {
            0 => Level::Error,
            1 => Level::Warn,
            2 => Level::Info,
            _ => Level::Debug,
        }
    }

    pub fn to_index(self) -> i32 {
        self as u8 as i32
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "0" | "error" | "err" => Some(Level::Error),
            "1" | "warn" | "warning" => Some(Level::Warn),
            "2" | "info" => Some(Level::Info),
            "3" | "debug" | "trace" => Some(Level::Debug),
            _ => None,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO ",
            Level::Warn => "WARN ",
            Level::Error => "ERROR",
        }
    }
}

struct LoggerState {
    file: Mutex<Option<(File, u64)>>,
    log_path: Option<PathBuf>,
    crash_log_path: Option<PathBuf>,
    verbose: bool,
    max_level: AtomicU8,
    start: Instant,
}

static STATE: OnceLock<LoggerState> = OnceLock::new();

fn env_log_level() -> Option<Level> {
    for var in ["CEB2PDF_LOG", "RUST_LOG"] {
        if let Ok(val) = std::env::var(var) {
            if let Some(level) = Level::parse_str(&val) {
                return Some(level);
            }
            let lower = val.to_ascii_lowercase();
            if lower.contains("debug") || lower.contains("trace") {
                return Some(Level::Debug);
            }
            if lower.contains("info") {
                return Some(Level::Info);
            }
            if lower.contains("warn") {
                return Some(Level::Warn);
            }
            if lower.contains("error") {
                return Some(Level::Error);
            }
        }
    }
    None
}

fn candidate_log_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = crate::config::portable_dir() {
        dirs.push(p);
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(xdg).join("ceb2pdf"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        dirs.push(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("ceb2pdf"),
        );
    }
    dirs.push(std::env::temp_dir().join("ceb2pdf"));
    dirs
}

fn rotate_if_needed(dir: &Path, max_bytes: u64) {
    let log_path = dir.join(LOG_FILE_NAME);
    let Ok(meta) = fs::metadata(&log_path) else {
        return;
    };
    if meta.len() <= max_bytes {
        return;
    }
    let rotated = dir.join(ROTATED_FILE_NAME);
    let _ = fs::remove_file(&rotated);
    let _ = fs::rename(&log_path, &rotated);
}

fn open_log_file_in(dir: &Path) -> Option<(File, PathBuf, PathBuf)> {
    fs::create_dir_all(dir).ok()?;
    rotate_if_needed(dir, MAX_LOG_BYTES);
    let log_path = dir.join(LOG_FILE_NAME);
    let crash_path = dir.join(CRASH_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()?;
    Some((file, log_path, crash_path))
}

/// Initialize the global portable logger. Safe to call once at startup.
///
/// Effective level priority:
/// 1. `cli_verbose` (`--debug` / `--verbose` / `-v`) -> `Debug`
/// 2. `CEB2PDF_LOG` / `RUST_LOG` environment variable
/// 3. `configured_level` (loaded from `ceb2pdf.ini`)
/// 4. Default `Info`
pub fn init(cli_verbose: bool, configured_level: Option<Level>) -> Option<PathBuf> {
    let env_level = env_log_level();
    let initial_level = if cli_verbose {
        Level::Debug
    } else if let Some(lvl) = env_level {
        lvl
    } else if let Some(lvl) = configured_level {
        lvl
    } else {
        Level::Info
    };
    let verbose = cli_verbose || matches!(env_level, Some(Level::Debug)) || cfg!(debug_assertions);
    let state = STATE.get_or_init(|| {
        let mut opened = None;
        for dir in candidate_log_dirs() {
            if let Some(res) = open_log_file_in(&dir) {
                opened = Some(res);
                break;
            }
        }
        let (file, log_path, crash_log_path) = match opened {
            Some((f, lp, cp)) => {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                (Some((f, len)), Some(lp), Some(cp))
            }
            None => (None, None, None),
        };
        LoggerState {
            file: Mutex::new(file),
            log_path,
            crash_log_path,
            verbose,
            max_level: AtomicU8::new(initial_level as u8),
            start: Instant::now(),
        }
    });
    state.log_path.clone()
}

pub fn set_level(level: Level) {
    if let Some(state) = STATE.get() {
        state.max_level.store(level as u8, Ordering::Relaxed);
    }
}

pub fn current_level() -> Level {
    STATE
        .get()
        .map(|s| Level::from_index(s.max_level.load(Ordering::Relaxed) as i32))
        .unwrap_or(Level::Info)
}

pub fn is_enabled(level: Level) -> bool {
    let max = STATE
        .get()
        .map(|s| s.max_level.load(Ordering::Relaxed))
        .unwrap_or(Level::Info as u8);
    (level as u8) <= max
}

pub fn log_file_path() -> Option<PathBuf> {
    STATE.get().and_then(|s| s.log_path.clone())
}

pub fn is_verbose() -> bool {
    STATE
        .get()
        .map(|s| s.verbose)
        .unwrap_or(cfg!(debug_assertions))
}

/// Install a panic hook that writes the panic payload, location, thread name, and backtrace
/// into `ceb2pdf.log`, overwrites `ceb2pdf-last-error.log`, and prints to `stderr`.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let ts = format_utc_timestamp(SystemTime::now());
        let bt = Backtrace::force_capture();

        let report = format!(
            "=== PANIC [{ts}] ceb2pdf v{} ({}/{}) ===\n\
             thread: {thread_name}\n\
             location: {location}\n\
             message: {payload}\n\
             backtrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );

        // Write the standalone crash report BEFORE locking the shared log file so a panic
        // raised while holding `state.file` can never deadlock before recording the backtrace.
        write_crash_report(&report);
        log_msg_panic_safe(
            Level::Error,
            "panic",
            &format!("thread={thread_name} at {location}: {payload}"),
        );
        let _ = writeln!(std::io::stderr(), "{report}");
        prev(info);
    }));
}

/// Record a fatal top-level error to `ceb2pdf.log`, `ceb2pdf-last-error.log`, and `stderr`.
pub fn record_fatal_error(context: &str, err: &anyhow::Error) {
    let ts = format_utc_timestamp(SystemTime::now());
    let detail = format!("{err:#}");
    let report = format!(
        "=== FATAL ERROR [{ts}] ceb2pdf v{} ({}/{}) ===\n\
         context: {context}\n\
         error: {detail}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    log_msg(Level::Error, context, &detail);
    write_crash_report(&report);
}

fn write_crash_report(report: &str) {
    if let Some(state) = STATE.get()
        && let Some(ref path) = state.crash_log_path
    {
        let _ = fs::write(path, report);
    }
}

fn log_msg_panic_safe(level: Level, module: &str, message: &str) {
    let ts = format_utc_timestamp(SystemTime::now());
    let elapsed_secs = STATE
        .get()
        .map(|s| s.start.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    let line = format!(
        "[{ts}] [+{elapsed_secs:.3}s] [{}] [{module}] {message}\n",
        level.tag()
    );
    if let Some(state) = STATE.get()
        && let Ok(mut guard) = state.file.try_lock()
        && let Some((ref mut f, ref mut bytes_written)) = *guard
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
        *bytes_written = bytes_written.saturating_add(line.len() as u64);
    }
}

fn rotate_open_log(guard: &mut Option<(File, u64)>, lp: &Path) {
    let Some((f, bytes_written)) = guard.take() else {
        return;
    };
    let mut f = f;
    let _ = f.flush();
    // Drop the open handle before renaming so Windows does not fail with a sharing violation.
    drop(f);

    let rotated = lp.parent().map(|dir| dir.join(ROTATED_FILE_NAME));
    if let Some(ref rot) = rotated {
        let _ = fs::remove_file(rot);
        let _ = fs::rename(lp, rot);
    }

    if let Ok(new_f) = OpenOptions::new().create(true).append(true).open(lp) {
        let size = new_f.metadata().map(|m| m.len()).unwrap_or(0);
        *guard = Some((new_f, size));
    } else {
        let _ = bytes_written;
    }
}

pub fn log_msg(level: Level, module: &str, message: &str) {
    if !is_enabled(level) {
        return;
    }
    let ts = format_utc_timestamp(SystemTime::now());
    let (elapsed_secs, verbose) = match STATE.get() {
        Some(s) => (s.start.elapsed().as_secs_f64(), s.verbose),
        None => (0.0, cfg!(debug_assertions)),
    };
    let line = format!(
        "[{ts}] [+{elapsed_secs:.3}s] [{}] [{module}] {message}\n",
        level.tag()
    );

    if let Some(state) = STATE.get() {
        let mut guard = state.file.lock().unwrap_or_else(|e| e.into_inner());
        let needs_rotate = guard
            .as_ref()
            .is_some_and(|(_, bytes_written)| *bytes_written > MAX_LOG_BYTES)
            && state.log_path.is_some();
        if needs_rotate && let Some(ref lp) = state.log_path {
            rotate_open_log(&mut guard, lp);
        }
        if let Some((ref mut f, ref mut bytes_written)) = *guard {
            if f.write_all(line.as_bytes()).is_ok() {
                *bytes_written = bytes_written.saturating_add(line.len() as u64);
            }
            let _ = f.flush();
        }
    }

    if verbose || matches!(level, Level::Warn | Level::Error) {
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
}

/// Format a `SystemTime` as `YYYY-MM-DD HH:MM:SS.mmmZ` using Howard Hinnant's civil-from-days algorithm.
pub fn format_utc_timestamp(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[allow(unused_macros)]
macro_rules! log_debug {
    ($module:expr, $($arg:tt)*) => {
        if $crate::logger::is_enabled($crate::logger::Level::Debug) {
            $crate::logger::log_msg($crate::logger::Level::Debug, $module, &format!($($arg)*));
        }
    };
}

macro_rules! log_info {
    ($module:expr, $($arg:tt)*) => {
        if $crate::logger::is_enabled($crate::logger::Level::Info) {
            $crate::logger::log_msg($crate::logger::Level::Info, $module, &format!($($arg)*));
        }
    };
}

#[allow(unused_macros)]
macro_rules! log_warn {
    ($module:expr, $($arg:tt)*) => {
        if $crate::logger::is_enabled($crate::logger::Level::Warn) {
            $crate::logger::log_msg($crate::logger::Level::Warn, $module, &format!($($arg)*));
        }
    };
}

macro_rules! log_error {
    ($module:expr, $($arg:tt)*) => {
        if $crate::logger::is_enabled($crate::logger::Level::Error) {
            $crate::logger::log_msg($crate::logger::Level::Error, $module, &format!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn format_utc_timestamp_known_dates() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00.000Z");
        // 2024-02-29 12:34:56.789Z (leap year)
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_210_096) + Duration::from_millis(789);
        assert_eq!(format_utc_timestamp(leap), "2024-02-29 12:34:56.789Z");
        // 2026-12-27 00:00:00.000Z
        let d2026 = UNIX_EPOCH + Duration::from_secs(1_798_329_600);
        assert_eq!(format_utc_timestamp(d2026), "2026-12-27 00:00:00.000Z");
    }

    #[test]
    fn rotate_if_needed_moves_oversized_log() {
        let dir = std::env::temp_dir().join(format!("ceb2pdf_log_rot_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join(LOG_FILE_NAME);
        let rot_path = dir.join(ROTATED_FILE_NAME);
        fs::write(&log_path, vec![b'a'; 128]).unwrap();

        rotate_if_needed(&dir, 64);
        assert!(!log_path.exists());
        assert_eq!(fs::metadata(&rot_path).unwrap().len(), 128);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_open_log_rotates_active_handle_and_reopens() {
        let dir = std::env::temp_dir().join(format!(
            "ceb2pdf_log_active_rot_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join(LOG_FILE_NAME);
        let rot_path = dir.join(ROTATED_FILE_NAME);

        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        let old_msg = b"old log content before rotation\n";
        f.write_all(old_msg).unwrap();
        f.flush().unwrap();

        let mut guard = Some((f, old_msg.len() as u64));
        rotate_open_log(&mut guard, &log_path);

        assert_eq!(fs::read(&rot_path).unwrap(), old_msg);
        let (reopened, size) = guard.as_mut().expect("log file must be reopened");
        assert_eq!(*size, 0);
        let new_msg = b"new log line after rotation\n";
        reopened.write_all(new_msg).unwrap();
        reopened.flush().unwrap();
        drop(guard);

        assert_eq!(fs::read(&log_path).unwrap(), new_msg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_level_parsing_and_roundtrip() {
        assert_eq!(Level::parse_str("error"), Some(Level::Error));
        assert_eq!(Level::parse_str("WARN"), Some(Level::Warn));
        assert_eq!(Level::parse_str("warning"), Some(Level::Warn));
        assert_eq!(Level::parse_str("Info"), Some(Level::Info));
        assert_eq!(Level::parse_str("debug"), Some(Level::Debug));
        assert_eq!(Level::parse_str("trace"), Some(Level::Debug));
        assert_eq!(Level::parse_str("2"), Some(Level::Info));
        assert_eq!(Level::parse_str("nope"), None);

        for idx in 0..=3 {
            let lvl = Level::from_index(idx);
            assert_eq!(lvl.to_index(), idx);
            assert_eq!(Level::parse_str(lvl.as_config_str()), Some(lvl));
        }
        assert_eq!(Level::from_index(-5), Level::Error);
        assert_eq!(Level::from_index(99), Level::Debug);
        assert!((Level::Error as u8) < (Level::Warn as u8));
        assert!((Level::Warn as u8) < (Level::Info as u8));
        assert!((Level::Info as u8) < (Level::Debug as u8));
    }
}
