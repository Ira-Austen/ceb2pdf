//! Cross-platform single-instance IPC for WPS-style multi-tab opening.
//!
//! - **Windows**: Named Pipe `\\.\pipe\ceb2pdf-ipc-<user_hash>` (`windows-sys`),
//!   using `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, overlapped I/O timeouts,
//!   and `WaitNamedPipeW` retries on concurrent launches.
//! - **Linux / macOS**: Unix Domain Socket (`$XDG_RUNTIME_DIR/ceb2pdf-<8hex>.sock`, fallback
//!   `/tmp/ceb2pdf-<8hex>.sock` when unset or path exceeds `sun_path` limit). Always probes with
//!   `connect()` first; only unlinks on `ErrorKind::ConnectionRefused` (anti-zombie rule).

use std::path::PathBuf;

const MAX_IPC_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcCommand {
    pub mode_convert: bool,
    pub paths: Vec<PathBuf>,
}

impl IpcCommand {
    pub fn encode(&self) -> String {
        let mut out = String::new();
        out.push_str(if self.mode_convert {
            "MODE=convert\n"
        } else {
            "MODE=reader\n"
        });
        for p in &self.paths {
            let s = p.to_string_lossy().replace(['\r', '\n'], "");
            out.push_str("PATH=");
            out.push_str(&s);
            out.push('\n');
        }
        out.push_str("END\n");
        out
    }

    pub fn decode(raw: &str) -> Self {
        let mut mode_convert = false;
        let mut paths = Vec::new();
        for line in raw.lines() {
            let line = line.trim_end_matches('\r');
            if line == "END" {
                break;
            }
            if let Some(m) = line.strip_prefix("MODE=") {
                mode_convert = m == "convert";
            } else if let Some(p) = line.strip_prefix("PATH=") {
                if !p.is_empty() {
                    paths.push(PathBuf::from(p));
                }
            }
        }
        Self {
            mode_convert,
            paths,
        }
    }
}

pub enum InstanceRole {
    /// Successfully handed off command to an already-running primary instance; exit now.
    ForwardedToPrimary,
    /// We are the primary instance; keep this guard alive so the listener cleans up on exit.
    Primary(InstanceGuard),
}

pub struct InstanceGuard {
    #[cfg(unix)]
    sock_path: Option<PathBuf>,
    #[cfg(not(unix))]
    _marker: (),
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(ref p) = self.sock_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub fn default_channel_name() -> String {
    #[cfg(unix)]
    let scope = {
        let uid = unsafe { libc::geteuid() };
        format!("uid-{uid}")
    };
    #[cfg(not(unix))]
    let scope = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string());

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in scope.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("ceb2pdf-{:08x}", (hash ^ (hash >> 32)) as u32)
}

/// Try sending `cmd` to an existing primary instance. If none is reachable, become the primary
/// instance and spawn a background listener invoking `on_command`.
pub fn try_handoff_or_listen<F>(cmd: &IpcCommand, on_command: F) -> InstanceRole
where
    F: Fn(IpcCommand) + Send + Sync + 'static,
{
    let channel = default_channel_name();
    try_handoff_or_listen_named(&channel, cmd, on_command)
}

pub fn try_handoff_or_listen_named<F>(
    channel: &str,
    cmd: &IpcCommand,
    on_command: F,
) -> InstanceRole
where
    F: Fn(IpcCommand) + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win::try_handoff_or_listen(channel, cmd, on_command)
    }
    #[cfg(unix)]
    {
        unix::try_handoff_or_listen(channel, cmd, on_command)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = (channel, cmd, on_command);
        InstanceRole::Primary(InstanceGuard { _marker: () })
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::Arc;
    use std::thread;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
        GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::{InstanceGuard, InstanceRole, IpcCommand, MAX_IPC_BYTES};

    const IPC_TIMEOUT_MS: u32 = 2000;

    fn pipe_path(channel: &str) -> Vec<u16> {
        let s = format!(r"\\.\pipe\{}", channel);
        OsStr::new(&s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn write_all_handle(h: HANDLE, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    h,
                    data.as_ptr(),
                    data.len() as u32,
                    &mut written,
                    ptr::null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                return false;
            }
            data = &data[written as usize..];
        }
        true
    }

    fn send_to_existing(pipe_w: &[u16], cmd: &IpcCommand) -> bool {
        let mut h = INVALID_HANDLE_VALUE;
        for attempt in 0..4 {
            h = unsafe {
                CreateFileW(
                    pipe_w.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                break;
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY && attempt < 3 {
                unsafe { WaitNamedPipeW(pipe_w.as_ptr(), 400) };
                continue;
            }
            return false;
        }
        if h == INVALID_HANDLE_VALUE {
            return false;
        }

        let payload = cmd.encode();
        let wrote_ok = write_all_handle(h, payload.as_bytes());
        let mut ack_ok = false;
        if wrote_ok {
            let _ = unsafe { FlushFileBuffers(h) };
            let mut ack = [0u8; 8];
            let mut read_n: u32 = 0;
            let r = unsafe {
                ReadFile(
                    h,
                    ack.as_mut_ptr(),
                    ack.len() as u32,
                    &mut read_n,
                    ptr::null_mut(),
                )
            };
            if r != 0 {
                ack_ok = ack[..read_n as usize].starts_with(b"OK\n");
            }
        }
        unsafe { CloseHandle(h) };
        wrote_ok && ack_ok
    }

    fn create_pipe_instance(pipe_w: &[u16], first: bool) -> (HANDLE, u32) {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                pipe_w.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                ptr::null(),
            )
        };
        let err = if h == INVALID_HANDLE_VALUE {
            unsafe { GetLastError() }
        } else {
            0
        };
        (h, err)
    }

    fn read_overlapped_timeout(h: HANDLE, event: HANDLE, dst: &mut [u8]) -> Option<usize> {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        let mut read_n: u32 = 0;
        let r = unsafe {
            ReadFile(
                h,
                dst.as_mut_ptr(),
                dst.len() as u32,
                &mut read_n,
                &mut ov,
            )
        };
        if r != 0 {
            return Some(read_n as usize);
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return None;
        }
        let wait = unsafe { WaitForSingleObject(event, IPC_TIMEOUT_MS) };
        if wait != WAIT_OBJECT_0 {
            unsafe {
                CancelIo(h);
                let _ = GetOverlappedResult(h, &ov, &mut read_n, 1);
            }
            return None;
        }
        let done = unsafe { GetOverlappedResult(h, &ov, &mut read_n, 0) };
        if done != 0 {
            Some(read_n as usize)
        } else {
            None
        }
    }

    fn write_overlapped_timeout(h: HANDLE, event: HANDLE, data: &[u8]) {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        let mut written: u32 = 0;
        let r = unsafe {
            WriteFile(
                h,
                data.as_ptr(),
                data.len() as u32,
                &mut written,
                &mut ov,
            )
        };
        if r == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
            if unsafe { WaitForSingleObject(event, IPC_TIMEOUT_MS) } == WAIT_OBJECT_0 {
                unsafe {
                    let _ = GetOverlappedResult(h, &ov, &mut written, 0);
                }
            } else {
                unsafe {
                    CancelIo(h);
                    let _ = GetOverlappedResult(h, &ov, &mut written, 1);
                }
            }
        }
    }

    fn has_end_sentinel(buf: &[u8]) -> bool {
        buf == b"END\n" || buf.ends_with(b"\nEND\n")
    }

    pub fn try_handoff_or_listen<F>(channel: &str, cmd: &IpcCommand, on_command: F) -> InstanceRole
    where
        F: Fn(IpcCommand) + Send + Sync + 'static,
    {
        let pipe_w = pipe_path(channel);
        if send_to_existing(&pipe_w, cmd) {
            return InstanceRole::ForwardedToPrimary;
        }

        // Synchronously claim the first pipe instance so concurrent launches cannot both win.
        let (first_h, first_err) = create_pipe_instance(&pipe_w, true);
        if first_h == INVALID_HANDLE_VALUE {
            if first_err == ERROR_ACCESS_DENIED || first_err == ERROR_PIPE_BUSY {
                for _ in 0..5 {
                    unsafe { WaitNamedPipeW(pipe_w.as_ptr(), 300) };
                    if send_to_existing(&pipe_w, cmd) {
                        return InstanceRole::ForwardedToPrimary;
                    }
                }
            }
            log_warn!("ipc", "CreateNamedPipeW failed: win32={}", first_err);
            return InstanceRole::Primary(InstanceGuard { _marker: () });
        }

        let cb = Arc::new(on_command);
        let pipe_bg = pipe_w.clone();
        let initial_handle = first_h as usize;
        let _ = thread::Builder::new()
            .name("ceb-ipc-win".to_string())
            .spawn(move || {
                let mut current_h = initial_handle as HANDLE;
                let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
                loop {
                    let h = if current_h != INVALID_HANDLE_VALUE {
                        let tmp = current_h;
                        current_h = INVALID_HANDLE_VALUE;
                        tmp
                    } else {
                        let (next_h, _) = create_pipe_instance(&pipe_bg, false);
                        if next_h == INVALID_HANDLE_VALUE {
                            break;
                        }
                        next_h
                    };

                    let mut ov_conn: OVERLAPPED = unsafe { std::mem::zeroed() };
                    ov_conn.hEvent = event;
                    let connected = unsafe { ConnectNamedPipe(h, &mut ov_conn) };
                    let last_err = unsafe { GetLastError() };
                    let ok_conn = if connected != 0 || last_err == ERROR_PIPE_CONNECTED {
                        true
                    } else if last_err == ERROR_IO_PENDING {
                        let mut dummy = 0u32;
                        loop {
                            let w = unsafe { WaitForSingleObject(event, 1000) };
                            if w == WAIT_OBJECT_0 {
                                break unsafe { GetOverlappedResult(h, &ov_conn, &mut dummy, 0) != 0 };
                            }
                        }
                    } else {
                        false
                    };
                    if !ok_conn {
                        unsafe { CloseHandle(h) };
                        continue;
                    }

                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let Some(read_n) = read_overlapped_timeout(h, event, &mut chunk) else {
                            break;
                        };
                        if read_n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read_n]);
                        if has_end_sentinel(&buf) || buf.len() >= MAX_IPC_BYTES {
                            break;
                        }
                    }
                    let completed = has_end_sentinel(&buf);
                    if completed {
                        write_overlapped_timeout(h, event, b"OK\n");
                        let _ = unsafe { FlushFileBuffers(h) };
                    }
                    unsafe {
                        let _ = DisconnectNamedPipe(h);
                        CloseHandle(h);
                    }

                    if completed {
                        let text = String::from_utf8_lossy(&buf);
                        cb(IpcCommand::decode(&text));
                    }
                }
                if !event.is_null() {
                    unsafe { CloseHandle(event) };
                }
            });

        InstanceRole::Primary(InstanceGuard { _marker: () })
    }
}

#[cfg(unix)]
mod unix {
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::{InstanceGuard, InstanceRole, IpcCommand, MAX_IPC_BYTES};

    const MAX_SUN_PATH_LEN: usize = 100;
    const IPC_TIMEOUT: Duration = Duration::from_secs(2);

    fn socket_path(channel: &str) -> PathBuf {
        let fname = format!("{channel}.sock");
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
            let candidate = PathBuf::from(dir).join(&fname);
            if candidate.as_os_str().len() <= MAX_SUN_PATH_LEN {
                return candidate;
            }
        }
        let tmp_candidate = std::env::temp_dir().join(&fname);
        if tmp_candidate.as_os_str().len() <= MAX_SUN_PATH_LEN {
            return tmp_candidate;
        }
        PathBuf::from("/tmp").join(fname)
    }

    enum ConnectOutcome {
        Sent,
        Refused,
        OtherError,
    }

    fn send_to_existing(path: &PathBuf, cmd: &IpcCommand) -> ConnectOutcome {
        let mut stream = match UnixStream::connect(path) {
            Ok(s) => s,
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                return ConnectOutcome::Refused;
            }
            Err(_) => return ConnectOutcome::OtherError,
        };
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));
        let payload = cmd.encode();
        if stream.write_all(payload.as_bytes()).is_err() {
            return ConnectOutcome::OtherError;
        }
        let _ = stream.flush();
        let mut reader = BufReader::new(stream.take(64));
        let mut ack = String::new();
        if reader.read_line(&mut ack).is_ok() && ack.starts_with("OK") {
            ConnectOutcome::Sent
        } else {
            ConnectOutcome::OtherError
        }
    }

    pub fn try_handoff_or_listen<F>(channel: &str, cmd: &IpcCommand, on_command: F) -> InstanceRole
    where
        F: Fn(IpcCommand) + Send + Sync + 'static,
    {
        let path = socket_path(channel);
        // Anti-zombie rule: only remove socket when connect explicitly returns ConnectionRefused.
        match send_to_existing(&path, cmd) {
            ConnectOutcome::Sent => return InstanceRole::ForwardedToPrimary,
            ConnectOutcome::Refused => {
                if std::fs::symlink_metadata(&path).is_ok() {
                    let _ = std::fs::remove_file(&path);
                }
            }
            ConnectOutcome::OtherError => {
                log_warn!("ipc", "socket {} returned transient/other error; not unlinking", path.display());
            }
        }

        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                log_warn!("ipc", "UnixListener::bind({}) failed: {}", path.display(), e);
                return InstanceRole::Primary(InstanceGuard { sock_path: None });
            }
        };
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

        let cb = Arc::new(on_command);
        let _ = thread::Builder::new()
            .name("ceb-ipc-unix".to_string())
            .spawn(move || {
                for incoming in listener.incoming().flatten() {
                    let _ = incoming.set_read_timeout(Some(IPC_TIMEOUT));
                    let _ = incoming.set_write_timeout(Some(IPC_TIMEOUT));
                    let mut raw = String::new();
                    {
                        let mut reader = BufReader::new((&incoming).take(MAX_IPC_BYTES as u64));
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 {
                            raw.push_str(&line);
                            if line.trim_end() == "END" {
                                break;
                            }
                            line.clear();
                        }
                    }
                    let completed = raw == "END\n" || raw.ends_with("\nEND\n");
                    if completed {
                        let mut s = incoming;
                        let _ = s.write_all(b"OK\n");
                        let _ = s.flush();
                        cb(IpcCommand::decode(&raw));
                    }
                }
            });

        InstanceRole::Primary(InstanceGuard {
            sock_path: Some(path),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn ipc_command_encode_decode_roundtrip() {
        let cmd = IpcCommand {
            mode_convert: false,
            paths: vec![
                PathBuf::from(r"C:\docs\WEEKEND"),
                PathBuf::from(r"C:\docs\a.ceb"),
                PathBuf::from(r"C:\docs\b.cebx"),
            ],
        };
        assert_eq!(IpcCommand::decode(&cmd.encode()), cmd);

        let conv = IpcCommand {
            mode_convert: true,
            paths: vec![PathBuf::from("/tmp/测试.ceb")],
        };
        assert_eq!(IpcCommand::decode(&conv.encode()), conv);
    }

    #[test]
    fn single_instance_primary_receives_secondary_handoff_with_end_in_path() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ch = format!("ceb2pdf-t-{}-{}", std::process::id(), nanos);
        let (tx, rx) = mpsc::channel();

        let primary = try_handoff_or_listen_named(
            &ch,
            &IpcCommand {
                mode_convert: false,
                paths: Vec::new(),
            },
            move |cmd| {
                let _ = tx.send(cmd);
            },
        );
        let _guard = match primary {
            InstanceRole::Primary(g) => g,
            InstanceRole::ForwardedToPrimary => panic!("expected primary role"),
        };

        let sent = IpcCommand {
            mode_convert: false,
            paths: vec![
                PathBuf::from(r"C:\docs\WEEKEND"),
                PathBuf::from("demo_file.ceb"),
            ],
        };
        let secondary = try_handoff_or_listen_named(&ch, &sent, |_| {});
        assert!(matches!(secondary, InstanceRole::ForwardedToPrimary));

        let received = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("primary should receive secondary command");
        assert_eq!(received, sent);
    }
}
