use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-light".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        embed_windows_icon();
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
    Some(res)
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
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
