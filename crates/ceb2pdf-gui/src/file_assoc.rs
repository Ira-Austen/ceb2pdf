//! Cross-platform user-level `.ceb` / `.cebx` right-click "Open With" registration.
//!
//! - **Windows**: writes `HKCU\Software\Classes` only (zero UAC/admin rights) and calls
//!   `SHChangeNotify(SHCNE_ASSOCCHANGED)`. Never tampers with protected `UserChoice`.
//! - **Linux (Kylin V10 SP1 / UOS 20 / XDG)**: writes `~/.local/share/mime/packages/ceb2pdf.xml`
//!   and updates `~/.local/share/applications/ceb2pdf.desktop` (`NoDisplay=false` + `MimeType=`).
//! - **macOS**: verifies `.app` bundle `Info.plist` and invokes `lsregister -f <app_bundle>`.

use anyhow::Result;

#[derive(Debug, Clone)]
pub struct AssocStatus {
    pub supported: bool,
    pub registered: bool,
    pub needs_path_update: bool,
    pub detail: String,
}

pub fn probe_status() -> AssocStatus {
    #[cfg(target_os = "windows")]
    {
        win::probe_status()
    }
    #[cfg(target_os = "linux")]
    {
        linux::probe_status()
    }
    #[cfg(target_os = "macos")]
    {
        mac::probe_status()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        AssocStatus {
            supported: false,
            registered: false,
            needs_path_update: false,
            detail: "当前平台暂不支持自动注册打开方式".to_string(),
        }
    }
}

pub fn register_open_with() -> Result<AssocStatus> {
    #[cfg(target_os = "windows")]
    {
        win::register_open_with()
    }
    #[cfg(target_os = "linux")]
    {
        linux::register_open_with()
    }
    #[cfg(target_os = "macos")]
    {
        mac::register_open_with()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!("当前平台暂不支持自动注册打开方式")
    }
}

pub fn unregister_open_with() -> Result<AssocStatus> {
    #[cfg(target_os = "windows")]
    {
        win::unregister_open_with()
    }
    #[cfg(target_os = "linux")]
    {
        linux::unregister_open_with()
    }
    #[cfg(target_os = "macos")]
    {
        mac::unregister_open_with()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!("当前平台暂不支持自动取消注册")
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    use super::AssocStatus;

    const PROG_ID_KEY: &str = r"Software\Classes\ceb2pdf.Document";
    const CEB_EXT_KEY: &str = r"Software\Classes\.ceb\OpenWithProgids";
    const CEBX_EXT_KEY: &str = r"Software\Classes\.cebx\OpenWithProgids";

    fn app_reg_key() -> String {
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "ceb2pdf.exe".to_string());
        format!(r"Software\Classes\Applications\{exe_name}")
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn current_exe_command() -> Result<(String, String)> {
        let exe = std::env::current_exe()?;
        let exe_str = exe.display().to_string();
        let cmd = format!("\"{}\" \"%1\"", exe_str);
        Ok((exe_str, cmd))
    }

    fn set_reg_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<()> {
        let subkey_w = to_wide(subkey);
        let mut hkey: HKEY = ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_WRITE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegCreateKeyExW({}) failed: win32={}", subkey, status);
        }
        let name_w = name.map(to_wide);
        let val_w = to_wide(value);
        let byte_len = (val_w.len() * 2) as u32;
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                0,
                REG_SZ,
                val_w.as_ptr() as *const u8,
                byte_len,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if set_status != ERROR_SUCCESS {
            bail!("RegSetValueExW({}) failed: win32={}", subkey, set_status);
        }
        Ok(())
    }

    fn query_reg_sz(subkey: &str, name: Option<&str>) -> Option<String> {
        let subkey_w = to_wide(subkey);
        let mut hkey: HKEY = ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if status != ERROR_SUCCESS {
            return None;
        }
        let name_w = name.map(to_wide);
        let mut byte_len: u32 = 0;
        let mut reg_type: u32 = 0;
        let q1 = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                ptr::null(),
                &mut reg_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if q1 != ERROR_SUCCESS || byte_len == 0 || !matches!(reg_type, REG_SZ | REG_EXPAND_SZ) {
            unsafe { RegCloseKey(hkey) };
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let mut actual_bytes = byte_len;
        let q2 = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                ptr::null(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut actual_bytes,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if q2 != ERROR_SUCCESS || !matches!(reg_type, REG_SZ | REG_EXPAND_SZ) {
            return None;
        }
        let valid_len = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_len];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..end]))
    }

    fn reg_value_exists(subkey: &str, name: &str) -> bool {
        let subkey_w = to_wide(subkey);
        let mut hkey: HKEY = ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) }
            != ERROR_SUCCESS
        {
            return false;
        }
        let name_w = to_wide(name);
        let mut byte_len: u32 = 0;
        let mut reg_type: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null(),
                &mut reg_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        unsafe { RegCloseKey(hkey) };
        status == ERROR_SUCCESS
    }

    fn delete_tree(subkey: &str) -> Result<()> {
        let subkey_w = to_wide(subkey);
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            bail!("RegDeleteTreeW({}) failed: win32={}", subkey, status);
        }
        Ok(())
    }

    fn notify_shell() {
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                ptr::null(),
                ptr::null(),
            );
        }
    }

    pub fn probe_status() -> AssocStatus {
        let app_key = app_reg_key();
        let prog_cmd = query_reg_sz(&format!(r"{PROG_ID_KEY}\shell\open\command"), None);
        let app_cmd = query_reg_sz(&format!(r"{app_key}\shell\open\command"), None);
        let has_ext_entry = reg_value_exists(CEB_EXT_KEY, "ceb2pdf.Document")
            && reg_value_exists(CEBX_EXT_KEY, "ceb2pdf.Document");
        let registered_cmd = if has_ext_entry {
            prog_cmd.or(app_cmd)
        } else {
            None
        };
        let Ok((_exe, expected_cmd)) = current_exe_command() else {
            return AssocStatus {
                supported: true,
                registered: registered_cmd.is_some(),
                needs_path_update: false,
                detail: "已检测 Windows 注册表".to_string(),
            };
        };
        match registered_cmd {
            Some(cmd) => {
                let needs_update = !cmd.eq_ignore_ascii_case(&expected_cmd);
                let detail = if needs_update {
                    "已注册，但程序路径已移动，建议点击「更新关联路径」"
                } else {
                    "已注册到当前用户右键「打开方式」（无需管理员权限）"
                };
                AssocStatus {
                    supported: true,
                    registered: true,
                    needs_path_update: needs_update,
                    detail: detail.to_string(),
                }
            }
            None => AssocStatus {
                supported: true,
                registered: false,
                needs_path_update: false,
                detail: "未注册（点击下方按钮后，右键 .ceb / .cebx → 打开方式即可选择 ceb2pdf）"
                    .to_string(),
            },
        }
    }

    pub fn register_open_with() -> Result<AssocStatus> {
        let (exe, cmd) = current_exe_command()?;
        let icon = format!("\"{}\",0", exe);
        let app_key = app_reg_key();

        set_reg_sz(
            &app_key,
            Some("FriendlyAppName"),
            "ceb2pdf - CEB/CEBX 阅读与转换",
        )?;
        set_reg_sz(&format!(r"{app_key}\DefaultIcon"), None, &icon)?;
        set_reg_sz(&format!(r"{app_key}\shell\open\command"), None, &cmd)?;
        set_reg_sz(&format!(r"{app_key}\SupportedTypes"), Some(".ceb"), "")?;
        set_reg_sz(&format!(r"{app_key}\SupportedTypes"), Some(".cebx"), "")?;

        set_reg_sz(PROG_ID_KEY, None, "方正 CEB / CEBX 文档")?;
        set_reg_sz(&format!(r"{PROG_ID_KEY}\DefaultIcon"), None, &icon)?;
        set_reg_sz(&format!(r"{PROG_ID_KEY}\shell\open\command"), None, &cmd)?;

        set_reg_sz(CEB_EXT_KEY, Some("ceb2pdf.Document"), "")?;
        set_reg_sz(CEBX_EXT_KEY, Some("ceb2pdf.Document"), "")?;

        notify_shell();
        log_info!("file_assoc", "registered Windows HKCU OpenWith for {}", exe);
        Ok(probe_status())
    }

    pub fn unregister_open_with() -> Result<AssocStatus> {
        let app_key = app_reg_key();
        delete_tree(PROG_ID_KEY)?;
        delete_tree(&app_key)?;
        for ext_key in [CEB_EXT_KEY, CEBX_EXT_KEY] {
            let subkey_w = to_wide(ext_key);
            let mut hkey: HKEY = ptr::null_mut();
            let open_status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    KEY_WRITE,
                    &mut hkey,
                )
            };
            if open_status == ERROR_SUCCESS {
                let val_w = to_wide("ceb2pdf.Document");
                let del_status = unsafe { RegDeleteValueW(hkey, val_w.as_ptr()) };
                unsafe { RegCloseKey(hkey) };
                if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
                    bail!("RegDeleteValueW({}) failed: win32={}", ext_key, del_status);
                }
            } else if open_status != ERROR_FILE_NOT_FOUND && open_status != ERROR_ACCESS_DENIED {
                bail!("RegOpenKeyExW({}) failed: win32={}", ext_key, open_status);
            }
        }
        notify_shell();
        log_info!("file_assoc", "unregistered Windows HKCU OpenWith");
        Ok(probe_status())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use anyhow::Result;

    use super::AssocStatus;
    use crate::linux_desktop;

    pub fn probe_status() -> AssocStatus {
        let (registered, needs_update, _exec_line) = linux_desktop::probe_linux_file_assoc();
        let detail = if registered && needs_update {
            "已注册，但启动路径已变化，建议点击「更新关联路径」"
        } else if registered {
            "已注册用户级 MIME 与 .desktop（无需 root，Peony / DDE 右键可用）"
        } else {
            "未注册（点击下方按钮写入 ~/.local/share/mime 与 .desktop）"
        };
        AssocStatus {
            supported: true,
            registered,
            needs_path_update: needs_update,
            detail: detail.to_string(),
        }
    }

    pub fn register_open_with() -> Result<AssocStatus> {
        let desktop = linux_desktop::register_linux_file_assoc()?;
        log_info!("file_assoc", "registered Linux MIME + desktop: {}", desktop);
        Ok(probe_status())
    }

    pub fn unregister_open_with() -> Result<AssocStatus> {
        linux_desktop::unregister_linux_file_assoc()?;
        log_info!("file_assoc", "unregistered Linux MIME association");
        Ok(probe_status())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use anyhow::{Result, bail};

    use super::AssocStatus;

    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

    fn app_bundle_path() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let macos_dir = exe.parent()?;
        let contents = macos_dir.parent()?;
        let bundle = contents.parent()?;
        if macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
            && contents.file_name().and_then(|n| n.to_str()) == Some("Contents")
            && bundle
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            Some(bundle.to_path_buf())
        } else {
            None
        }
    }

    fn is_registered_in_launch_services(bundle: &std::path::Path) -> bool {
        let needle = bundle.to_string_lossy();
        Command::new(LSREGISTER)
            .arg("-dump")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| {
                super::lsregister_contains_bundle(
                    &String::from_utf8_lossy(&o.stdout),
                    needle.as_ref(),
                )
            })
    }

    pub fn probe_status() -> AssocStatus {
        let Some(bundle) = app_bundle_path() else {
            return AssocStatus {
                supported: false,
                registered: false,
                needs_path_update: false,
                detail: "请通过 ceb2pdf.app 包运行以启用 macOS 打开方式注册".to_string(),
            };
        };
        let plist = bundle.join("Contents/Info.plist");
        let has_doc_types = fs::read_to_string(&plist)
            .map(|s| s.contains("CFBundleDocumentTypes") && s.contains("ceb"))
            .unwrap_or(false);
        let registered = has_doc_types && is_registered_in_launch_services(&bundle);
        AssocStatus {
            supported: true,
            registered,
            needs_path_update: false,
            detail: if !has_doc_types {
                "当前 .app 缺少 CFBundleDocumentTypes 声明".to_string()
            } else if registered {
                "已注册到 macOS LaunchServices（右键打开方式可用）".to_string()
            } else {
                "未在 LaunchServices 中注册（点击按钮可立即注册）".to_string()
            },
        }
    }

    pub fn register_open_with() -> Result<AssocStatus> {
        let Some(bundle) = app_bundle_path() else {
            bail!("未在 ceb2pdf.app 包内运行");
        };
        let out = Command::new(LSREGISTER)
            .args(["-f", &bundle.display().to_string()])
            .output()?;
        if !out.status.success() {
            bail!(
                "lsregister failed ({:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(probe_status())
    }

    pub fn unregister_open_with() -> Result<AssocStatus> {
        let Some(bundle) = app_bundle_path() else {
            bail!("未在 ceb2pdf.app 包内运行");
        };
        let out = Command::new(LSREGISTER)
            .args(["-u", &bundle.display().to_string()])
            .output()?;
        if !out.status.success() {
            bail!(
                "lsregister -u failed ({:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(probe_status())
    }
}

#[cfg(any(target_os = "macos", test))]
fn lsregister_contains_bundle(dump: &str, bundle_path: &str) -> bool {
    dump.lines().any(|raw| {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("path:") else {
            return false;
        };
        let value = rest.trim();
        value == bundle_path
            || value
                .strip_prefix(bundle_path)
                .is_some_and(|tail| tail.starts_with(" ("))
    })
}

#[cfg(test)]
mod tests {
    use super::lsregister_contains_bundle;

    #[test]
    fn lsregister_matches_exact_bundle_path_only() {
        let dump = "\
bundle id:   (0x1234)
path:        /Applications/ceb2pdf.app.bak (0x10)
path:        /Applications/ceb2pdf.app (0x20)
";
        assert!(lsregister_contains_bundle(
            dump,
            "/Applications/ceb2pdf.app"
        ));
        assert!(!lsregister_contains_bundle(dump, "/Applications/ceb2pdf"));
        let only_bak = "path:        /Applications/ceb2pdf.app.bak (0x10)\n";
        assert!(!lsregister_contains_bundle(
            only_bak,
            "/Applications/ceb2pdf.app"
        ));
    }
}
