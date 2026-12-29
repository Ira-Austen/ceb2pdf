use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use ceb2pdf_core::ceb::section_type_name;
use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::toc::TocNode;
use ceb2pdf_core::{
    ConvertOptions, DocumentFormat, OutputFormat, ProtectionKind, convert_file_with_options,
    inspect_bytes, is_ceb_path,
};

const MAX_DIR_DEPTH: usize = 64;

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliFormat {
    Pdf,
    Docx,
    Md,
    PdfDocx,
    All,
}

impl From<CliFormat> for OutputFormat {
    fn from(v: CliFormat) -> Self {
        match v {
            CliFormat::Pdf => OutputFormat::Pdf,
            CliFormat::Docx => OutputFormat::Docx,
            CliFormat::Md => OutputFormat::Markdown,
            CliFormat::PdfDocx => OutputFormat::PdfAndDocx,
            CliFormat::All => OutputFormat::All,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "ceb2pdf-cli",
    version,
    about = "Cross-platform CLI converter from non-DRM Founder CEB/CEBX documents to standard PDF, editable DOCX, and Markdown"
)]
struct Cli {
    /// Input .ceb/.cebx file(s) or directory
    #[arg(required = true)]
    inputs: Vec<PathBuf>,

    /// Output file (for single input & single format) or output directory
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Target output format(s)
    #[arg(short, long, value_enum, default_value_t = CliFormat::Pdf)]
    format: CliFormat,

    /// Inspect CEB/CEBX container metadata, electronic seals, TOC bookmarks, and fonts without converting
    #[arg(long)]
    info: bool,

    /// Keep raw GBK-hex PDF font names instead of normalizing to standard CJK PostScript names
    #[arg(long)]
    no_normalize_fonts: bool,

    /// Do not composite Section 255 electronic seals/stamps into exported PDF/DOCX
    #[arg(long)]
    no_stamps: bool,

    /// Do not inject Section 8 TOC bookmarks into PDF /Outlines
    #[arg(long)]
    no_toc: bool,

    /// Verify every FlateDecode (zlib) and DCTDecode (JPEG) stream after conversion
    #[arg(long)]
    verify: bool,

    /// Password for password-protected CEB/CEBX/PDF files (/Filter /SECURITY_CEB, /Standard, or CEBX <LocalSecurity>)
    #[arg(short = 'p', long)]
    password: Option<String>,

    /// Recurse into subdirectories when an input is a directory
    #[arg(short, long)]
    recursive: bool,

    /// Print verbose diagnostic details (timing, MediaBox, seal placement coordinates) to stderr
    #[arg(short, long)]
    verbose: bool,

    /// Number of parallel worker threads for batch conversion (1..=16)
    #[arg(short = 'j', long, default_value_t = 1)]
    jobs: usize,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let files = collect_inputs(&cli.inputs, cli.recursive)?;
    if files.is_empty() {
        bail!("No .ceb or .cebx files found in the specified input(s)");
    }

    if cli.info {
        for (idx, path) in files.iter().enumerate() {
            if idx > 0 {
                println!();
            }
            print_info(path)?;
        }
        return Ok(());
    }

    let opts = ConvertOptions {
        format: cli.format.into(),
        pdf: PdfOptions {
            normalize_fonts: !cli.no_normalize_fonts,
            verify_streams: cli.verify,
            embed_stamps: !cli.no_stamps,
            embed_toc: !cli.no_toc,
            password: cli.password.clone(),
        },
        docx: DocxOptions::default(),
    };

    let multi_inputs = files.len() > 1 || cli.inputs.iter().any(|p| p.is_dir());
    let output_dir_override = prepare_output_override(cli.output.as_deref(), multi_inputs)?;
    let out_override = output_dir_override.as_deref();
    if multi_inputs {
        ceb2pdf_core::output::prepare_batch_outputs(
            files
                .iter()
                .map(|input| (input.as_path(), out_override, opts.format)),
        )?;
    }

    let ok_count = AtomicUsize::new(0);
    let err_count = AtomicUsize::new(0);
    let next_idx = AtomicUsize::new(0);
    let io_lock = Mutex::new(());
    let worker_count = cli.jobs.clamp(1, 16).min(files.len());

    let run_one = |input: &Path| {
        let started = std::time::Instant::now();
        let result = if multi_inputs {
            ceb2pdf_core::convert_file_to_directory(input, out_override, &opts)
        } else {
            convert_file_with_options(input, out_override, &opts)
        };
        match result {
            Ok(res) => {
                let elapsed_ms = started.elapsed().as_millis();
                ok_count.fetch_add(1, Ordering::Relaxed);
                let outs: Vec<String> = res
                    .written_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                let mut extras = Vec::new();
                if res.stats.stamps_embedded > 0 {
                    extras.push(format!("{} seal(s)", res.stats.stamps_embedded));
                }
                if res.stats.toc_entries_embedded > 0 {
                    extras.push(format!("{} bookmark(s)", res.stats.toc_entries_embedded));
                }
                if cli.verify {
                    extras.push(format!(
                        "verified {} flate + {} jpeg",
                        res.stats.flate_verified, res.stats.jpeg_verified
                    ));
                }
                let extra_str = if extras.is_empty() {
                    String::new()
                } else {
                    format!(", {}", extras.join(", "))
                };
                let _g = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                println!(
                    "OK: {} -> {} ({} pages, {} streams{})",
                    input.display(),
                    outs.join(" | "),
                    res.stats.page_count,
                    res.stats.stream_count,
                    extra_str
                );
                if cli.verbose {
                    eprintln!(
                        "DEBUG: {} elapsed={}ms objects={} pages={} streams={} seals={} toc={}",
                        input.display(),
                        elapsed_ms,
                        res.stats.object_count,
                        res.stats.page_count,
                        res.stats.stream_count,
                        res.stats.stamps_embedded,
                        res.stats.toc_entries_embedded
                    );
                    for (si, pl) in res.stats.stamp_placements.iter().enumerate() {
                        eprintln!(
                            "DEBUG:   seal[{}] page={} signer={} bmp={}x{} rect=({:.1}, {:.1})-({:.1}, {:.1}) mb=[{:.1}, {:.1}, {:.1}, {:.1}] pdf=(x={:.2}, y={:.2}, w={:.2}, h={:.2})",
                            si,
                            pl.page,
                            pl.signer.as_deref().unwrap_or("Unknown"),
                            pl.bmp_width,
                            pl.bmp_height,
                            pl.rect_left,
                            pl.rect_top,
                            pl.rect_right,
                            pl.rect_bottom,
                            pl.media_box[0],
                            pl.media_box[1],
                            pl.media_box[2],
                            pl.media_box[3],
                            pl.pdf_x,
                            pl.pdf_y,
                            pl.pdf_w,
                            pl.pdf_h
                        );
                    }
                }
                for w in &res.warnings {
                    eprintln!("WARN: {}: {}", input.display(), w);
                }
            }
            Err(e) => {
                err_count.fetch_add(1, Ordering::Relaxed);
                let _g = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                eprintln!("ERR: {}: {:#}", input.display(), e);
            }
        }
    };

    if worker_count == 1 {
        for input in &files {
            run_one(input);
        }
    } else {
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= files.len() {
                            break;
                        }
                        run_one(&files[i]);
                    }
                });
            }
        });
    }

    let ok_total = ok_count.load(Ordering::Relaxed);
    let err_total = err_count.load(Ordering::Relaxed);
    if err_total > 0 {
        bail!("Converted {} file(s), {} failed", ok_total, err_total);
    }
    Ok(())
}

/// Ensure multi-input `-o <dir>` targets are created as directories before conversion so
/// `convert_file_with_options` never treats a nonexistent output directory as a single file.
fn prepare_output_override(output: Option<&Path>, multi_inputs: bool) -> Result<Option<PathBuf>> {
    let Some(out) = output else {
        return Ok(None);
    };
    if multi_inputs {
        if out.is_file() {
            bail!(
                "Output path {} is an existing file, expected a directory for multiple inputs",
                out.display()
            );
        }
        fs::create_dir_all(out)
            .with_context(|| format!("Failed to create output directory {}", out.display()))?;
    }
    Ok(Some(out.to_path_buf()))
}

fn print_info(path: &Path) -> Result<()> {
    let raw = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let info = inspect_bytes(&raw)?;
    println!("File: {}", path.display());
    match info.format {
        DocumentFormat::Ceb => {
            println!(
                "CEB Version: {}.{:02}",
                info.version_major, info.version_minor
            );
        }
        DocumentFormat::Cebx => {
            let subset = info
                .cebx_subset
                .as_deref()
                .map(|s| format!(" ({})", s))
                .unwrap_or_default();
            println!(
                "CEBX Version: {}.{}{}",
                info.version_major, info.version_minor, subset
            );
        }
    }
    let protection = match (info.format, info.protection_kind()) {
        (DocumentFormat::Cebx, ProtectionKind::Drm) => {
            "DRM-protected CEBX (DRMSecurity - NOT supported)"
        }
        (DocumentFormat::Cebx, ProtectionKind::CebxLocalSecurity) => {
            "Password-protected CEBX (<LocalSecurity>)"
        }
        (DocumentFormat::Cebx, _) => "Non-DRM public CEBX",
        (DocumentFormat::Ceb, ProtectionKind::Drm) => {
            "DRM-protected (Section 10 / Apabi Rights - NOT supported)"
        }
        (DocumentFormat::Ceb, ProtectionKind::CebSecurity) => {
            "Password-protected CEB (/Filter /SECURITY_CEB)"
        }
        (DocumentFormat::Ceb, ProtectionKind::PdfStandard) => {
            "Password-protected PDF (/Filter /Standard)"
        }
        (DocumentFormat::Ceb, _) => "Non-DRM public CEB",
    };
    println!("Protection: {}", protection);
    if let Some(alg) = info.stream_algorithm {
        println!("Stream Cipher: {}", alg.name());
    }
    if !info.sections.is_empty() {
        println!("Sections ({}):", info.sections.len());
    }
    for s in &info.sections {
        if s.section_type == 255 {
            let sub: String = s.sub_id.iter().map(|b| format!("{:02x}", b)).collect();
            println!(
                "  type={:3} ({}) id={} offset=0x{:x} size={} bytes",
                s.section_type,
                section_type_name(s.section_type),
                sub,
                s.offset,
                s.size
            );
        } else {
            println!(
                "  type={:3} ({}) offset=0x{:x} size={} bytes",
                s.section_type,
                section_type_name(s.section_type),
                s.offset,
                s.size
            );
        }
    }
    if !info.stamps.is_empty() {
        println!("Electronic Seals ({}):", info.stamps.len());
        for (i, st) in info.stamps.iter().enumerate() {
            let w_pt = st.rect.right - st.rect.left;
            let h_pt = st.rect.bottom - st.rect.top;
            println!(
                "  [{}] page={} signer={} bmp={}x{} rect=({:.1}, {:.1})-({:.1}, {:.1}) [{:.1}x{:.1} pt]",
                i + 1,
                st.page,
                st.signer.as_deref().unwrap_or("Unknown"),
                st.width,
                st.height,
                st.rect.left,
                st.rect.top,
                st.rect.right,
                st.rect.bottom,
                w_pt,
                h_pt
            );
        }
    }
    if !info.toc_tree.is_empty() {
        println!(
            "Catalog / TOC Bookmarks ({} entries):",
            info.toc_entries.len()
        );
        print_toc_nodes(&info.toc_tree, 1);
    }
    if let Some(meta) = info.metadata {
        let non_empty: Vec<&str> = meta
            .fields
            .iter()
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if !non_empty.is_empty() {
            println!("Metadata: {:?}", non_empty);
        }
    }
    if let Some(pdf) = info.pdf {
        println!("Embedded PDF: {}", pdf.pdf_version);
        println!(
            "  Encrypt Filter: {}",
            pdf.encrypt_filter.as_deref().unwrap_or("None")
        );
        println!(
            "  Objects: {}, Pages: {}, Streams: {}",
            pdf.object_count, pdf.page_count, pdf.stream_count
        );
        if !pdf.fonts.is_empty() {
            println!("  Fonts: {}", pdf.fonts.join(", "));
        }
    }
    Ok(())
}

fn print_toc_nodes(nodes: &[TocNode], depth: usize) {
    let indent = "  ".repeat(depth);
    for node in nodes {
        println!("{}- {} (p.{})", indent, node.entry.title, node.entry.page);
        if !node.children.is_empty() {
            print_toc_nodes(&node.children, depth + 1);
        }
    }
}

fn collect_inputs(inputs: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            collect_dir(p, recursive, 0, &mut out)?;
        } else {
            out.push(p.clone());
        }
    }
    Ok(out)
}

fn collect_dir(dir: &Path, recursive: bool, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    if depth > MAX_DIR_DEPTH {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))? {
        let entry = entry?;
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if recursive {
                collect_dir(&path, true, depth + 1, out)?;
            }
        } else if ft.is_file() && is_ceb_path(&path) {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ceb2pdf_cli_test_{}_{}",
                name,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prepare_output_override_creates_dir_for_multi_inputs_and_rejects_file() {
        let tmp = TempDir::new("out_dir");
        let new_dir = tmp.0.join("nested_out");
        assert!(!new_dir.exists());
        let res = prepare_output_override(Some(&new_dir), true).unwrap();
        assert_eq!(res.as_deref(), Some(new_dir.as_path()));
        assert!(new_dir.is_dir());

        let file = tmp.0.join("existing.txt");
        fs::write(&file, b"hi").unwrap();
        assert!(prepare_output_override(Some(&file), true).is_err());
        assert!(prepare_output_override(Some(&file), false).is_ok());
    }

    #[test]
    fn collect_dir_filters_extensions_and_respects_depth() {
        let tmp = TempDir::new("collect");
        fs::write(tmp.0.join("a.CEB"), b"").unwrap();
        fs::write(tmp.0.join("b.cebx"), b"").unwrap();
        fs::write(tmp.0.join("c.pdf"), b"").unwrap();
        let sub = tmp.0.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("d.ceb"), b"").unwrap();

        let mut flat = Vec::new();
        collect_dir(&tmp.0, false, 0, &mut flat).unwrap();
        assert_eq!(flat.len(), 2);

        let mut rec = Vec::new();
        collect_dir(&tmp.0, true, 0, &mut rec).unwrap();
        assert_eq!(rec.len(), 3);

        let mut capped = Vec::new();
        collect_dir(&tmp.0, true, MAX_DIR_DEPTH + 1, &mut capped).unwrap();
        assert!(capped.is_empty());
    }

    #[test]
    fn cli_parses_jobs_flag() {
        let cli = Cli::try_parse_from(["ceb2pdf-cli", "-j", "4", "a.ceb", "b.ceb"]).unwrap();
        assert_eq!(cli.jobs, 4);
        assert_eq!(cli.inputs.len(), 2);
    }
}
