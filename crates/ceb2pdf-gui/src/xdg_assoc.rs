//! Cross-platform pure-logic helpers for XDG MIME/desktop registration,
//! `file://` URI decoding, and XInput2 coordinate/wheel conversion.
//!
//! Kept free of Linux-only imports so all unit tests run on every OS target
//! (including Windows developer machines and macOS CI runners).

#[cfg(any(target_os = "linux", test))]
use std::path::Path;
use std::path::PathBuf;

#[cfg(any(target_os = "linux", test))]
pub const APP_ID: &str = "ceb2pdf";
#[cfg(any(target_os = "linux", test))]
pub const CEB_MIME_TYPES: &str = "application/x-ceb;application/x-cebx;";
#[cfg(any(target_os = "linux", test))]
pub const CEB_MIME_LIST: &[&str] = &["application/x-ceb", "application/x-cebx"];

/// Shared MIME info definition for Founder CEB / CEBX files.
///
/// Includes `<magic>` for `"Founder CEB"` and `<sub-class-of type="application/octet-stream"/>`
/// so GLib/xdgmime/Peony never misclassify `.ceb` as `text/plain` (which opens `pluma` on Kylin).
#[cfg(any(target_os = "linux", test))]
pub const CEB_MIME_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mime-info xmlns="http://www.freedesktop.org/standards/shared-mime-info">
  <mime-type type="application/x-ceb">
    <comment>Founder CEB Document</comment>
    <comment xml:lang="zh_CN">方正 CEB 版式文档</comment>
    <sub-class-of type="application/octet-stream"/>
    <magic priority="60">
      <match type="string" offset="0" value="Founder CEB"/>
    </magic>
    <glob weight="60" pattern="*.ceb"/>
    <generic-icon name="application-pdf"/>
  </mime-type>
  <mime-type type="application/x-cebx">
    <comment>Founder CEBX Document</comment>
    <comment xml:lang="zh_CN">方正 CEBX 版式文档</comment>
    <sub-class-of type="application/octet-stream"/>
    <glob weight="60" pattern="*.cebx"/>
    <generic-icon name="application-pdf"/>
  </mime-type>
</mime-info>
"#;

#[cfg(any(target_os = "linux", test))]
fn needs_desktop_quoting(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
            )
    })
}

#[cfg(any(target_os = "linux", test))]
fn escape_desktop_percent_only(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 4);
    for ch in path.chars() {
        match ch {
            '\r' | '\n' => continue,
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn escape_desktop_quoted(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        match ch {
            '\r' | '\n' => continue,
            '\\' => out.push_str("\\\\\\\\"),
            '"' => out.push_str("\\\\\""),
            '`' => out.push_str("\\\\`"),
            '$' => out.push_str("\\\\$"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}

/// Format an `Exec=` line for a `.desktop` file using `%U`.
///
/// Omits surrounding double quotes when the path contains no whitespace or shell/spec
/// reserved characters so naive Qt/Peony desktop parsers resolve the binary cleanly.
#[cfg(any(target_os = "linux", test))]
pub fn format_desktop_exec(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let cleaned: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
    if needs_desktop_quoting(&cleaned) {
        format!("\"{}\" %U", escape_desktop_quoted(&cleaned))
    } else {
        format!("{} %U", escape_desktop_percent_only(&cleaned))
    }
}

/// Format a `TryExec=` value when the path is non-empty.
#[cfg(any(target_os = "linux", test))]
pub fn format_try_exec(exe_path: &Path) -> Option<String> {
    let raw = exe_path.to_string_lossy();
    let cleaned: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
    if cleaned.trim().is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Build a fresh `[Desktop Entry]` document.
#[cfg(any(target_os = "linux", test))]
pub fn build_desktop_entry(
    exec_cmd: &str,
    try_exec: Option<&str>,
    icon_path: &Path,
    mime_types: Option<&str>,
    no_display: bool,
) -> String {
    let mut s = String::new();
    s.push_str("[Desktop Entry]\n");
    s.push_str("Type=Application\n");
    s.push_str("Name=ceb2pdf\n");
    s.push_str("Name[zh_CN]=ceb2pdf 阅读与转换\n");
    s.push_str("Comment=CEB / CEBX 阅读与转换\n");
    if let Some(te) = try_exec {
        s.push_str(&format!("TryExec={te}\n"));
    }
    s.push_str(&format!("Exec={exec_cmd}\n"));
    s.push_str(&format!("Icon={}\n", icon_path.display()));
    s.push_str("Terminal=false\n");
    s.push_str("StartupNotify=true\n");
    s.push_str("Categories=Office;Utility;\n");
    s.push_str(&format!("StartupWMClass={APP_ID}\n"));
    s.push_str(&format!("NoDisplay={no_display}\n"));
    if let Some(mt) = mime_types {
        s.push_str(&format!("MimeType={mt}\n"));
    }
    s
}

/// Update an existing `.desktop` file inside `[Desktop Entry]`, preserving other sections/keys.
#[cfg(any(target_os = "linux", test))]
pub fn update_existing_desktop_entry(
    existing: &str,
    icon_path: &Path,
    exec_cmd: Option<&str>,
    try_exec: Option<&str>,
    mime_types: Option<&str>,
    no_display: Option<bool>,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_desktop_entry = false;
    let mut saw_icon = false;
    let mut saw_name_zh = false;
    let mut saw_startup_notify = false;
    let mut saw_wm_class = false;
    let mut saw_exec = false;
    let mut saw_try_exec = false;
    let mut saw_mime = false;
    let mut saw_no_display = false;

    let flush_missing = |dst: &mut Vec<String>,
                         saw_icon: &mut bool,
                         saw_name_zh: &mut bool,
                         saw_startup_notify: &mut bool,
                         saw_wm_class: &mut bool,
                         saw_exec: &mut bool,
                         saw_try_exec: &mut bool,
                         saw_mime: &mut bool,
                         saw_no_display: &mut bool| {
        if !*saw_name_zh {
            dst.push("Name[zh_CN]=ceb2pdf 阅读与转换".to_string());
            *saw_name_zh = true;
        }
        if !*saw_icon {
            dst.push(format!("Icon={}", icon_path.display()));
            *saw_icon = true;
        }
        if !*saw_startup_notify {
            dst.push("StartupNotify=true".to_string());
            *saw_startup_notify = true;
        }
        if !*saw_wm_class {
            dst.push(format!("StartupWMClass={APP_ID}"));
            *saw_wm_class = true;
        }
        if let Some(te) = try_exec
            && !*saw_try_exec
        {
            dst.push(format!("TryExec={te}"));
            *saw_try_exec = true;
        }
        if let Some(cmd) = exec_cmd
            && !*saw_exec
        {
            dst.push(format!("Exec={cmd}"));
            *saw_exec = true;
        }
        if let Some(mt) = mime_types
            && !*saw_mime
        {
            dst.push(format!("MimeType={mt}"));
            *saw_mime = true;
        }
        if let Some(nd) = no_display
            && !*saw_no_display
        {
            dst.push(format!("NoDisplay={nd}"));
            *saw_no_display = true;
        }
    };

    for raw in existing.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_desktop_entry {
                flush_missing(
                    &mut lines,
                    &mut saw_icon,
                    &mut saw_name_zh,
                    &mut saw_startup_notify,
                    &mut saw_wm_class,
                    &mut saw_exec,
                    &mut saw_try_exec,
                    &mut saw_mime,
                    &mut saw_no_display,
                );
            }
            in_desktop_entry = trimmed == "[Desktop Entry]";
            lines.push(raw.to_string());
            continue;
        }
        if in_desktop_entry {
            if trimmed.starts_with("Name[zh_CN]=") {
                lines.push("Name[zh_CN]=ceb2pdf 阅读与转换".to_string());
                saw_name_zh = true;
                continue;
            }
            if trimmed.starts_with("Icon=") {
                lines.push(format!("Icon={}", icon_path.display()));
                saw_icon = true;
                continue;
            }
            if trimmed.starts_with("StartupNotify=") {
                lines.push("StartupNotify=true".to_string());
                saw_startup_notify = true;
                continue;
            }
            if trimmed.starts_with("StartupWMClass=") {
                lines.push(format!("StartupWMClass={APP_ID}"));
                saw_wm_class = true;
                continue;
            }
            if let Some(te) = try_exec
                && trimmed.starts_with("TryExec=")
            {
                lines.push(format!("TryExec={te}"));
                saw_try_exec = true;
                continue;
            }
            if let Some(cmd) = exec_cmd
                && trimmed.starts_with("Exec=")
            {
                lines.push(format!("Exec={cmd}"));
                saw_exec = true;
                continue;
            }
            if let Some(mt) = mime_types
                && trimmed.starts_with("MimeType=")
            {
                lines.push(format!("MimeType={mt}"));
                saw_mime = true;
                continue;
            }
            if let Some(nd) = no_display
                && trimmed.starts_with("NoDisplay=")
            {
                lines.push(format!("NoDisplay={nd}"));
                saw_no_display = true;
                continue;
            }
        }
        lines.push(raw.to_string());
    }

    if in_desktop_entry {
        flush_missing(
            &mut lines,
            &mut saw_icon,
            &mut saw_name_zh,
            &mut saw_startup_notify,
            &mut saw_wm_class,
            &mut saw_exec,
            &mut saw_try_exec,
            &mut saw_mime,
            &mut saw_no_display,
        );
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(any(target_os = "linux", test))]
fn split_desktop_list(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in value.split(';') {
        let t = part.trim();
        if !t.is_empty() && !out.iter().any(|existing: &String| existing == t) {
            out.push(t.to_string());
        }
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn format_desktop_list(items: &[String]) -> String {
    let mut out = items.join(";");
    if !out.is_empty() {
        out.push(';');
    }
    out
}

/// Non-destructively update `mimeapps.list` contents for the given MIME types and desktop ID.
///
/// Preserves all unrelated sections, MIME entries, and other registered applications.
#[cfg(any(target_os = "linux", test))]
pub fn update_mimeapps_content(
    existing: &str,
    desktop_id: &str,
    mime_types: &[&str],
    register: bool,
) -> String {
    const SEC_DEFAULT: &str = "Default Applications";
    const SEC_ADDED: &str = "Added Associations";
    const SEC_REMOVED: &str = "Removed Associations";

    // Preserve section ordering as encountered.
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut preamble: Vec<String> = Vec::new();
    let mut current_idx: Option<usize> = None;

    for raw in existing.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let name = trimmed[1..trimmed.len() - 1].to_string();
            if let Some(pos) = sections.iter().position(|(n, _)| n == &name) {
                current_idx = Some(pos);
            } else {
                sections.push((name, Vec::new()));
                current_idx = Some(sections.len() - 1);
            }
            continue;
        }
        if let Some(idx) = current_idx {
            sections[idx].1.push(raw.to_string());
        } else {
            preamble.push(raw.to_string());
        }
    }

    let ensure_section = |sections: &mut Vec<(String, Vec<String>)>, name: &str| -> usize {
        if let Some(pos) = sections.iter().position(|(n, _)| n == name) {
            pos
        } else {
            sections.push((name.to_string(), Vec::new()));
            sections.len() - 1
        }
    };

    let set_key_value = |lines: &mut Vec<String>, key: &str, value: Option<String>| {
        let prefix = format!("{key}=");
        let mut found = false;
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim_start().starts_with(&prefix) {
                if !found {
                    found = true;
                    if let Some(ref v) = value {
                        lines[i] = format!("{key}={v}");
                        i += 1;
                    } else {
                        lines.remove(i);
                    }
                } else {
                    lines.remove(i);
                }
            } else {
                i += 1;
            }
        }
        if !found && let Some(v) = value {
            // Insert before trailing blank lines so formatting stays clean.
            let insert_at = lines
                .iter()
                .rposition(|l| !l.trim().is_empty())
                .map(|p| p + 1)
                .unwrap_or(0);
            lines.insert(insert_at, format!("{key}={v}"));
        }
    };

    let read_key_value = |lines: &[String], key: &str| -> Option<String> {
        let prefix = format!("{key}=");
        lines
            .iter()
            .find_map(|l| l.trim_start().strip_prefix(&prefix).map(str::to_string))
    };

    if register {
        let def_idx = ensure_section(&mut sections, SEC_DEFAULT);
        for mime in mime_types {
            set_key_value(
                &mut sections[def_idx].1,
                mime,
                Some(format!("{desktop_id};")),
            );
        }

        let add_idx = ensure_section(&mut sections, SEC_ADDED);
        for mime in mime_types {
            let mut items = read_key_value(&sections[add_idx].1, mime)
                .map(|v| split_desktop_list(&v))
                .unwrap_or_default();
            if !items.iter().any(|x| x == desktop_id) {
                items.insert(0, desktop_id.to_string());
            }
            set_key_value(
                &mut sections[add_idx].1,
                mime,
                Some(format_desktop_list(&items)),
            );
        }

        if let Some(rem_idx) = sections.iter().position(|(n, _)| n == SEC_REMOVED) {
            for mime in mime_types {
                if let Some(val) = read_key_value(&sections[rem_idx].1, mime) {
                    let mut items = split_desktop_list(&val);
                    items.retain(|x| x != desktop_id);
                    let next = if items.is_empty() {
                        None
                    } else {
                        Some(format_desktop_list(&items))
                    };
                    set_key_value(&mut sections[rem_idx].1, mime, next);
                }
            }
        }
    } else {
        for sec_name in [SEC_DEFAULT, SEC_ADDED] {
            if let Some(idx) = sections.iter().position(|(n, _)| n == sec_name) {
                for mime in mime_types {
                    if let Some(val) = read_key_value(&sections[idx].1, mime) {
                        let mut items = split_desktop_list(&val);
                        items.retain(|x| x != desktop_id);
                        let next = if items.is_empty() {
                            None
                        } else {
                            Some(format_desktop_list(&items))
                        };
                        set_key_value(&mut sections[idx].1, mime, next);
                    }
                }
            }
        }
    }

    let mut out_blocks: Vec<String> = Vec::new();
    let trimmed_preamble: Vec<String> = preamble
        .into_iter()
        .skip_while(|l| l.trim().is_empty())
        .collect();
    if !trimmed_preamble.is_empty() {
        out_blocks.push(trimmed_preamble.join("\n"));
    }

    for (name, mut lines) in sections {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        // Drop empty [Removed Associations] / [Added Associations] / [Default Applications] only if empty after unregister.
        let mut block = String::new();
        block.push('[');
        block.push_str(&name);
        block.push(']');
        for line in lines {
            block.push('\n');
            block.push_str(&line);
        }
        out_blocks.push(block);
    }

    let mut result = out_blocks.join("\n\n");
    if !result.is_empty() {
        result.push('\n');
    }
    result
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

pub(crate) fn is_file_uri(arg: &str) -> bool {
    arg.get(.."file://".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

/// Decode a local `file://` URI into a filesystem `PathBuf`.
///
/// Supports `file:///path` and `file://localhost/path`; rejects non-local hosts and non-`file://` strings.
pub fn decode_file_uri(arg: &str) -> Option<PathBuf> {
    if !is_file_uri(arg) {
        return None;
    }
    let rest = &arg["file://".len()..];
    let slash = rest.find('/')?;
    let (host, path_part) = rest.split_at(slash);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let decoded = percent_decode_bytes(path_part);
    if decoded.is_empty() {
        return None;
    }

    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let s = String::from_utf8_lossy(&decoded);
        let bytes = s.as_bytes();
        // Convert Windows drive URIs like `/C:/dir/a.ceb` -> `C:/dir/a.ceb`.
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            Some(PathBuf::from(&s[1..]))
        } else {
            Some(PathBuf::from(s.into_owned()))
        }
    }
}

/// Convert an X11/XInput2 scroll wheel button detail (`4..=7`) to Slint logical scroll deltas.
#[cfg(any(target_os = "linux", test))]
pub fn xinput_wheel_delta(detail: u32) -> Option<(f32, f32)> {
    match detail {
        4 => Some((0.0, 60.0)),
        5 => Some((0.0, -60.0)),
        6 => Some((60.0, 0.0)),
        7 => Some((-60.0, 0.0)),
        _ => None,
    }
}

/// Convert an XInput2 fixed-point `FP1616` coordinate into Slint logical pixels.
#[cfg(any(target_os = "linux", test))]
pub fn fp1616_to_logical(raw: i32, scale_factor: f32) -> f32 {
    (raw as f32 / 65536.0) / scale_factor.max(0.5)
}

/// Build `YX_BANDED` scanline rectangles `(x, y, width, height)` for an X11 `SHAPE` rounded window mask.
#[cfg(any(target_os = "linux", test))]
pub fn build_rounded_window_rects(
    width: u16,
    height: u16,
    radius: u16,
) -> Vec<(i16, i16, u16, u16)> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let r = radius.min(width / 2).min(height / 2);
    if r == 0 {
        return vec![(0, 0, width, height)];
    }

    let r_f = r as f64;
    let r_sq = r_f * r_f;
    let inset_for_row = |top_y: u16| -> u16 {
        let dy = r_f - (top_y as f64 + 0.5);
        let chord = (r_sq - dy * dy).max(0.0).sqrt();
        (r_f - chord).floor().clamp(0.0, r_f) as u16
    };

    let mut rects = Vec::with_capacity((r as usize) * 2 + 1);
    for y in 0..r {
        let inset = inset_for_row(y);
        let w = width.saturating_sub(inset.saturating_mul(2));
        if w > 0 {
            rects.push((inset as i16, y as i16, w, 1));
        }
    }
    if height > r.saturating_mul(2) {
        rects.push((0, r as i16, width, height - r * 2));
    }
    for row in 0..r {
        let top_y = r - 1 - row;
        let y = height - r + row;
        let inset = inset_for_row(top_y);
        let w = width.saturating_sub(inset.saturating_mul(2));
        if w > 0 {
            rects.push((inset as i16, y as i16, w, 1));
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_desktop_exec_unquoted_for_clean_cjk_path() {
        let p = Path::new("/home/user/下载/ceb2pdf-linux-aarch64/ceb2pdf");
        assert_eq!(
            format_desktop_exec(p),
            "/home/user/下载/ceb2pdf-linux-aarch64/ceb2pdf %U"
        );
        assert_eq!(
            format_try_exec(p),
            Some("/home/user/下载/ceb2pdf-linux-aarch64/ceb2pdf".to_string())
        );
        assert_eq!(format_try_exec(Path::new("")), None);
        assert_eq!(format_try_exec(Path::new("   ")), None);
    }

    #[test]
    fn format_desktop_exec_quoted_and_escaped_for_spaces_and_reserved() {
        let p = Path::new("/opt/My Apps/100%$a\"`\\b/ceb2pdf");
        assert_eq!(
            format_desktop_exec(p),
            "\"/opt/My Apps/100%%\\\\$a\\\\\"\\\\`\\\\\\\\b/ceb2pdf\" %U"
        );
    }

    #[test]
    fn mime_xml_declares_founder_ceb_magic_and_octet_stream_subclass() {
        assert!(CEB_MIME_XML.contains("application/x-ceb"));
        assert!(CEB_MIME_XML.contains("application/x-cebx"));
        assert!(CEB_MIME_XML.contains(r#"<sub-class-of type="application/octet-stream"/>"#));
        assert!(CEB_MIME_XML.contains(r#"value="Founder CEB""#));
        assert!(CEB_MIME_XML.contains(r#"pattern="*.ceb""#));
        assert!(CEB_MIME_XML.contains(r#"pattern="*.cebx""#));
    }

    #[test]
    fn desktop_entry_update_adds_fields_and_updates_exec() {
        let existing = "\
[Desktop Entry]
Type=Application
Name=ceb2pdf
Exec=/old/path/ceb2pdf %F
Icon=/old/icon.png
NoDisplay=true
";
        let updated = update_existing_desktop_entry(
            existing,
            Path::new("/new/icon.png"),
            Some("/new/ceb2pdf %U"),
            Some("/new/ceb2pdf"),
            Some(CEB_MIME_TYPES),
            Some(false),
        );
        assert!(updated.contains("Name[zh_CN]=ceb2pdf 阅读与转换"));
        assert!(updated.contains("TryExec=/new/ceb2pdf"));
        assert!(updated.contains("Exec=/new/ceb2pdf %U"));
        assert!(updated.contains("Icon=/new/icon.png"));
        assert!(updated.contains("StartupNotify=true"));
        assert!(updated.contains("StartupWMClass=ceb2pdf"));
        assert!(updated.contains("MimeType=application/x-ceb;application/x-cebx;"));
        assert!(updated.contains("NoDisplay=false"));
    }

    #[test]
    fn build_desktop_entry_contains_expected_keys() {
        let entry = build_desktop_entry(
            "/home/user/下载/ceb2pdf %U",
            Some("/home/user/下载/ceb2pdf"),
            Path::new("/home/user/.local/share/icons/hicolor/128x128/apps/ceb2pdf.png"),
            Some(CEB_MIME_TYPES),
            false,
        );
        assert!(entry.contains("Name[zh_CN]=ceb2pdf 阅读与转换"));
        assert!(entry.contains("TryExec=/home/user/下载/ceb2pdf"));
        assert!(entry.contains("Exec=/home/user/下载/ceb2pdf %U"));
        assert!(entry.contains("StartupNotify=true"));
        assert!(entry.contains("NoDisplay=false"));
        assert!(entry.contains("MimeType=application/x-ceb;application/x-cebx;"));
    }

    #[test]
    fn mimeapps_round_trip_preserves_unrelated_entries() {
        let initial = "\
[Default Applications]
text/plain=pluma.desktop;
application/x-ceb=pluma.desktop;

[Added Associations]
text/plain=pluma.desktop;
application/x-ceb=pluma.desktop;

[Removed Associations]
application/x-ceb=ceb2pdf.desktop;other.desktop;

[Custom Section]
foo=bar
";
        let reg = update_mimeapps_content(initial, "ceb2pdf.desktop", CEB_MIME_LIST, true);
        assert!(reg.contains("text/plain=pluma.desktop;"));
        assert!(reg.contains("application/x-ceb=ceb2pdf.desktop;"));
        assert!(reg.contains("application/x-cebx=ceb2pdf.desktop;"));
        assert!(reg.contains("application/x-ceb=ceb2pdf.desktop;pluma.desktop;"));
        assert!(reg.contains("[Removed Associations]\napplication/x-ceb=other.desktop;"));
        assert!(reg.contains("[Custom Section]\nfoo=bar"));

        let unreg = update_mimeapps_content(&reg, "ceb2pdf.desktop", CEB_MIME_LIST, false);
        assert!(unreg.contains("text/plain=pluma.desktop;"));
        assert!(unreg.contains(
            "[Added Associations]\ntext/plain=pluma.desktop;\napplication/x-ceb=pluma.desktop;"
        ));
        assert!(!unreg.contains("application/x-ceb=ceb2pdf.desktop;"));
        assert!(!unreg.contains("application/x-cebx="));
        assert!(unreg.contains("[Custom Section]\nfoo=bar"));
    }

    #[test]
    fn decode_file_uri_handles_cjk_localhost_spaces_and_rejects_remote() {
        let cjk = decode_file_uri("file:///home/user/%E4%B8%8B%E8%BD%BD/03_edu_canteen.ceb");
        assert_eq!(
            cjk,
            Some(PathBuf::from("/home/user/下载/03_edu_canteen.ceb"))
        );

        let local = decode_file_uri("file://localhost/tmp/my%20doc.cebx");
        assert_eq!(local, Some(PathBuf::from("/tmp/my doc.cebx")));

        let local_case = decode_file_uri("FILE://LOCALHOST/tmp/a.ceb");
        assert_eq!(local_case, Some(PathBuf::from("/tmp/a.ceb")));

        assert_eq!(decode_file_uri("file://otherhost/tmp/a.ceb"), None);
        assert_eq!(decode_file_uri("file://abcdefgh中文/a.ceb"), None);
        assert_eq!(decode_file_uri("中文文件.ceb"), None);
        assert_eq!(decode_file_uri("/home/user/a.ceb"), None);
        assert_eq!(decode_file_uri("https://example.com/a.ceb"), None);

        #[cfg(not(unix))]
        {
            assert_eq!(
                decode_file_uri("file:///C:/Users/test/a%20b.ceb"),
                Some(PathBuf::from("C:/Users/test/a b.ceb"))
            );
        }
    }

    #[test]
    fn xinput_wheel_and_fp1616_conversions() {
        assert_eq!(xinput_wheel_delta(4), Some((0.0, 60.0)));
        assert_eq!(xinput_wheel_delta(5), Some((0.0, -60.0)));
        assert_eq!(xinput_wheel_delta(6), Some((60.0, 0.0)));
        assert_eq!(xinput_wheel_delta(7), Some((-60.0, 0.0)));
        assert_eq!(xinput_wheel_delta(1), None);

        assert!((fp1616_to_logical(65536 * 200, 2.0) - 100.0).abs() < 0.01);
        assert!((fp1616_to_logical(65536 * 100, 0.0) - 200.0).abs() < 0.01);
    }

    #[test]
    fn rounded_window_rects_zero_radius_and_symmetric_banded() {
        assert_eq!(build_rounded_window_rects(0, 100, 10), Vec::new());
        assert_eq!(
            build_rounded_window_rects(800, 600, 0),
            vec![(0, 0, 800, 600)]
        );

        let (w, h, r) = (1040u16, 712u16, 10u16);
        let rects = build_rounded_window_rects(w, h, r);
        assert_eq!(rects.len(), (r as usize) * 2 + 1);

        // Strictly YX_BANDED sorted and within bounds.
        let mut prev_end_y: i32 = -1;
        for &(x, y, rw, rh) in &rects {
            assert!(x >= 0 && y >= 0 && rw > 0 && rh > 0);
            assert!(x as u32 + rw as u32 <= w as u32);
            assert!(y as u32 + rh as u32 <= h as u32);
            assert!(y as i32 >= prev_end_y);
            prev_end_y = y as i32 + rh as i32;
        }

        // Middle band spans full width.
        let mid = rects[r as usize];
        assert_eq!(mid, (0, r as i16, w, h - r * 2));

        // Top insets decrease monotonically and match bottom insets symmetrically.
        let top = &rects[..r as usize];
        let bot = &rects[r as usize + 1..];
        for i in 0..r as usize {
            assert_eq!(top[i].0, bot[r as usize - 1 - i].0);
            assert_eq!(top[i].2, bot[r as usize - 1 - i].2);
            if i > 0 {
                assert!(top[i].0 <= top[i - 1].0);
                assert!(bot[i].0 >= bot[i - 1].0);
            }
        }
        assert!(top[0].0 > 0);
    }
}
