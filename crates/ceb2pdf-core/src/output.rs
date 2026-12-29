//! Shared output planning and replacement for the CLI, converter and reader.
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

use crate::OutputFormat;

pub struct OutputPaths {
    pub pdf: Option<PathBuf>,
    pub docx: Option<PathBuf>,
    pub markdown: Option<PathBuf>,
}

impl OutputPaths {
    pub(crate) fn resolve(input: &Path, output: Option<&Path>, format: OutputFormat) -> Self {
        if !matches!(format, OutputFormat::PdfAndDocx | OutputFormat::All)
            && let Some(file) = output
            && !file.is_dir()
        {
            return Self::for_format(format, |_| file.to_owned());
        }
        Self::in_directory(input, output, format)
    }

    /// A directory stays a directory even if it disappears after the batch was checked.
    pub fn in_directory(input: &Path, output: Option<&Path>, format: OutputFormat) -> Self {
        let dir = output.or_else(|| input.parent()).unwrap_or(Path::new("."));
        Self::for_format(format, |ext| {
            let mut name = input
                .file_stem()
                .unwrap_or_else(|| "output".as_ref())
                .to_owned();
            name.push(".");
            name.push(ext);
            dir.join(name)
        })
    }

    fn for_format(format: OutputFormat, path: impl Fn(&str) -> PathBuf) -> Self {
        let multi = matches!(format, OutputFormat::PdfAndDocx | OutputFormat::All);
        Self {
            pdf: (multi || format == OutputFormat::Pdf).then(|| path("pdf")),
            docx: (multi || format == OutputFormat::Docx).then(|| path("docx")),
            markdown: matches!(format, OutputFormat::Markdown | OutputFormat::All)
                .then(|| path("md")),
        }
    }
}

/// Batch overrides always denote directories. Reject conflicting targets before any worker starts.
pub fn prepare_batch_outputs<'a>(
    jobs: impl IntoIterator<Item = (&'a Path, Option<&'a Path>, OutputFormat)>,
) -> Result<()> {
    let mut directories = HashMap::new();
    let mut owners = HashMap::new();
    for (input, output, format) in jobs {
        let dir = output
            .or_else(|| input.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let canonical = match directories.entry(dir) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                if output.is_some() {
                    fs::create_dir_all(dir).with_context(|| {
                        format!("Failed to create output directory {}", dir.display())
                    })?;
                }
                e.insert(fs::canonicalize(dir).with_context(|| {
                    format!("Failed to resolve output directory {}", dir.display())
                })?)
            }
        };
        let plan = OutputPaths::in_directory(input, Some(canonical), format);
        for target in [plan.pdf, plan.docx, plan.markdown].into_iter().flatten() {
            // Be conservative on platforms whose default volumes are case-insensitive.
            #[cfg(any(windows, target_os = "macos"))]
            let key = PathBuf::from(target.to_string_lossy().to_lowercase());
            #[cfg(not(any(windows, target_os = "macos")))]
            let key = target.clone();
            if let Some(previous) = owners.insert(key, input) {
                bail!(
                    "Output conflict: {} and {} both write {}",
                    previous.display(),
                    input.display(),
                    target.display()
                );
            }
        }
    }
    Ok(())
}

/// Publish only a complete file. Never truncate the old destination if replacement fails.
pub fn write_bytes_atomic(target: &Path, data: &[u8]) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let (tmp, mut file) = loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = target.with_file_name(format!(".ceb2pdf-{:x}-{seq:x}.tmp", std::process::id()));
        if tmp == target {
            continue;
        }
        match fs::File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to create temporary file for {}", target.display())
                });
            }
        }
    };
    let written = file.write_all(data).and_then(|()| file.flush());
    drop(file);
    if let Err(e) = written.and_then(|()| fs::rename(&tmp, target)) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("Failed to write {}", target.display()));
    }
    Ok(())
}
