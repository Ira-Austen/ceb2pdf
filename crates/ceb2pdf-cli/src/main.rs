use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use ceb2pdf_core::ceb::section_type_name;
use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::toc::TocNode;
use ceb2pdf_core::{
    ConvertOptions, DocumentFormat, OutputFormat, convert_file_with_options, inspect_bytes,
};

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
    let mut ok_count = 0usize;
    let mut err_count = 0usize;

    for input in &files {
        let out_override = match cli.output.as_deref() {
            Some(out) if multi_inputs => Some(out),
            Some(out) => Some(out),
            None => None,
        };
        let started = std::time::Instant::now();
        match convert_file_with_options(input, out_override, &opts) {
            Ok(res) => {
                let elapsed_ms = started.elapsed().as_millis();
                ok_count += 1;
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
                err_count += 1;
                eprintln!("ERR: {}: {:#}", input.display(), e);
            }
        }
    }

    if err_count > 0 {
        bail!("Converted {} file(s), {} failed", ok_count, err_count);
    }
    Ok(())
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
    let protection = match info.format {
        DocumentFormat::Cebx => {
            if info.is_drm {
                "DRM-protected CEBX (DRMSecurity - NOT supported)"
            } else if info
                .pdf
                .as_ref()
                .and_then(|p| p.encrypt_filter.as_deref())
                == Some("CEBX_LOCAL_SECURITY")
            {
                "Password-protected CEBX (<LocalSecurity>)"
            } else {
                "Non-DRM public CEBX"
            }
        }
        DocumentFormat::Ceb => {
            if info.is_drm {
                "DRM-protected (Section 10 / Apabi Rights - NOT supported)"
            } else {
                match info.pdf.as_ref().and_then(|p| p.encrypt_filter.as_deref()) {
                    Some("SECURITY_CEB") => "Password-protected CEB (/Filter /SECURITY_CEB)",
                    Some("Standard") => "Password-protected PDF (/Filter /Standard)",
                    _ => "Non-DRM public CEB",
                }
            }
        }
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
        println!("Catalog / TOC Bookmarks ({} entries):", info.toc_entries.len());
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
            collect_dir(p, recursive, &mut out)?;
        } else {
            out.push(p.clone());
        }
    }
    Ok(out)
}

fn collect_dir(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if recursive {
                collect_dir(&path, true, out)?;
            }
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx"))
        {
            out.push(path);
        }
    }
    Ok(())
}
