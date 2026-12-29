use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-light".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            embed_windows_icon();
        } else {
            println!(
                "cargo:warning=Skipping Windows icon/version resource embedding for non-MSVC target env"
            );
        }
    }
}

/// Convert `assets/app.ico` into a standard 32-bit Win32 `.res` resource file and link it
/// directly into `ceb2pdf.exe` with zero external build dependencies.
fn embed_windows_icon() {
    let ico_path = Path::new("assets/app.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let ico = match fs::read(ico_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            println!("cargo:warning=Could not read {}: {}", ico_path.display(), e);
            return;
        }
    };

    let Some(res_bytes) = ico_to_win32_res(&ico) else {
        println!("cargo:warning=Invalid ICO file: {}", ico_path.display());
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("app.res");
    fs::write(&res_path, res_bytes).expect("Failed to write app.res");
    println!("cargo:rustc-link-arg-bin=ceb2pdf={}", res_path.display());
}

fn ico_to_win32_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let res_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || res_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut res = Vec::with_capacity(ico.len() + 512);
    // Required 32-byte null resource entry at the start of every Win32 .res file.
    push_res_entry(&mut res, 0, 0, 0, 0, &[]);

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&ico[0..6]);

    for i in 0..count {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(size)?;
        if end > ico.len() {
            return None;
        }
        let icon_id = (i + 1) as u16;
        // RT_ICON = 3
        push_res_entry(&mut res, 3, icon_id, 0x1030, 0x0409, &ico[offset..end]);
        // GRPICONDIRENTRY = first 12 bytes of ICONDIRENTRY + u16 icon resource id.
        group_dir.extend_from_slice(&entry[0..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, resource id = 1 (default application icon).
    push_res_entry(&mut res, 14, 1, 0x1030, 0x0409, &group_dir);

    // RT_VERSION = 16, resource id = 1 (VS_VERSION_INFO for Explorer "Open With" description).
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let ver_bytes = build_vs_version_info(&version);
    push_res_entry(&mut res, 16, 1, 0x0030, 0x0409, &ver_bytes);

    Some(res)
}

fn parse_version_quad(version: &str) -> [u16; 4] {
    let mut parts = [0u16; 4];
    for (i, seg) in version.split(['.', '-', '+']).take(4).enumerate() {
        parts[i] = seg.parse::<u16>().unwrap_or(0);
    }
    parts
}

fn push_utf16_nul(out: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

fn align4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn build_version_block(
    key: &str,
    value_is_text: bool,
    value: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength (patched at end)
    let w_val_len: u16 = if value_is_text {
        (value.len() / 2) as u16
    } else {
        value.len() as u16
    };
    buf.extend_from_slice(&w_val_len.to_le_bytes());
    buf.extend_from_slice(&(u16::from(value_is_text)).to_le_bytes()); // wType
    push_utf16_nul(&mut buf, key);
    align4(&mut buf);
    buf.extend_from_slice(value);
    for child in children {
        align4(&mut buf);
        buf.extend_from_slice(child);
    }
    let total_len = buf.len() as u16;
    buf[0..2].copy_from_slice(&total_len.to_le_bytes());
    buf
}

fn build_string_entry(key: &str, val: &str) -> Vec<u8> {
    let mut v = Vec::new();
    push_utf16_nul(&mut v, val);
    build_version_block(key, true, &v, &[])
}

fn build_vs_version_info(version: &str) -> Vec<u8> {
    let [maj, min, pat, bld] = parse_version_quad(version);
    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes()); // dwSignature
    fixed.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwStrucVersion
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes()); // dwFileVersionMS
    fixed.extend_from_slice(&(((pat as u32) << 16) | (bld as u32)).to_le_bytes()); // dwFileVersionLS
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes()); // dwProductVersionMS
    fixed.extend_from_slice(&(((pat as u32) << 16) | (bld as u32)).to_le_bytes()); // dwProductVersionLS
    fixed.extend_from_slice(&0x0000_003Fu32.to_le_bytes()); // dwFileFlagsMask
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    fixed.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // VOS_NT_WINDOWS32
    fixed.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // VFT_APP
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    let file_ver_str = format!("{maj}.{min}.{pat}.{bld}");
    let entries = vec![
        build_string_entry("CompanyName", "ceb2pdf"),
        build_string_entry("FileDescription", "ceb2pdf - CEB/CEBX 阅读与转换"),
        build_string_entry("FileVersion", &file_ver_str),
        build_string_entry("InternalName", "ceb2pdf"),
        build_string_entry("OriginalFilename", "ceb2pdf.exe"),
        build_string_entry("ProductName", "ceb2pdf"),
        build_string_entry("ProductVersion", version),
    ];
    // 0409 (US English) + 04B0 (Unicode)
    let string_table = build_version_block("040904B0", true, &[], &entries);
    let string_file_info = build_version_block("StringFileInfo", true, &[], &[string_table]);

    // Translation: lang=0x0409, charset=0x04B0
    let trans_val = [0x09u8, 0x04, 0xB0, 0x04];
    let var_entry = build_version_block("Translation", false, &trans_val, &[]);
    let var_file_info = build_version_block("VarFileInfo", true, &[], &[var_entry]);

    build_version_block(
        "VS_VERSION_INFO",
        false,
        &fixed,
        &[string_file_info, var_file_info],
    )
}

fn push_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Numeric TYPE marker
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Numeric NAME marker
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&language_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
