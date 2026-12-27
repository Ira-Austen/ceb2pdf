//! Deduplicated, directory-safe background export helpers for the reader.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;

use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::{ConvertOptions, OutputFormat, convert_file_with_options};
use slint::Timer;

use crate::AppWindow;

use super::ReaderState;

fn output_ext(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Docx => "docx",
        OutputFormat::Markdown => "md",
        _ => "pdf",
    }
}

fn format_label(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Docx => "Word",
        OutputFormat::Markdown => "Markdown",
        _ => "PDF",
    }
}

fn resolve_export_file_path(
    input_path: &Path,
    custom_output_dir: Option<&Path>,
    format: OutputFormat,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(dir) = custom_output_dir else {
        return Ok(None);
    };
    // Explicitly ensure the target directory exists so `convert_file_with_options`
    // never mistakes a deleted/unmounted directory for an extensionless output file.
    fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("无法创建输出目录 {}：{}", dir.display(), e))?;
    let stem = input_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    Ok(Some(dir.join(format!("{}.{}", stem, output_ext(format)))))
}

struct ExportGuard {
    set: Arc<Mutex<HashSet<(PathBuf, u8)>>>,
    key: (PathBuf, u8),
}

impl Drop for ExportGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.key);
        }
    }
}

fn format_key(format: OutputFormat) -> u8 {
    match format {
        OutputFormat::Pdf => 0,
        OutputFormat::Docx => 1,
        OutputFormat::Markdown => 2,
        OutputFormat::PdfAndDocx => 3,
        OutputFormat::All => 4,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn start_export(
    state: Arc<Mutex<ReaderState>>,
    in_flight: Arc<Mutex<HashSet<(PathBuf, u8)>>>,
    ui_weak: slint::Weak<AppWindow>,
    toast_timer: Rc<Timer>,
    input_path: PathBuf,
    password: Option<String>,
    format: OutputFormat,
    custom_output_dir: Option<PathBuf>,
    pdf_opts_template: PdfOptions,
    docx_opts: DocxOptions,
) {
    let label = format_label(format);
    let key = (input_path.clone(), format_key(format));
    {
        let mut g = in_flight.lock().unwrap();
        if !g.insert(key.clone()) {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_reader_toast_text(format!("正在导出 {}，请稍候...", label).into());
                ui.set_reader_toast_has_output(false);
                ui.set_reader_toast_visible(true);
            }
            return;
        }
    }

    let explicit_out = match resolve_export_file_path(&input_path, custom_output_dir.as_deref(), format) {
        Ok(p) => p,
        Err(err) => {
            if let Ok(mut g) = in_flight.lock() {
                g.remove(&key);
            }
            toast_timer.stop();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_reader_toast_text(format!("导出失败：{}", err).into());
                ui.set_reader_toast_has_output(false);
                ui.set_reader_toast_visible(true);
            }
            return;
        }
    };

    toast_timer.stop();
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_reader_toast_text(format!("正在导出 {}...", label).into());
        ui.set_reader_toast_has_output(false);
        ui.set_reader_toast_visible(true);
    }

    let opts = ConvertOptions {
        format,
        pdf: PdfOptions {
            password,
            ..pdf_opts_template
        },
        docx: docx_opts,
    };

    // Keep a weak handle so the background thread can stop the lingering timer on completion
    // via a shared AtomicU64 generation counter stored in `ReaderState`.
    let export_toast_seq = {
        let mut st = state.lock().unwrap();
        st.toast_seq = st.toast_seq.wrapping_add(1);
        st.toast_seq
    };
    let _ = toast_timer;

    thread::spawn(move || {
        let _guard = ExportGuard {
            set: Arc::clone(&in_flight),
            key,
        };
        let res = convert_file_with_options(&input_path, explicit_out.as_deref(), &opts);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            match res {
                Ok(conv) => {
                    let first = conv.written_files.first().cloned();
                    let name = first
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Ok(mut st) = state.lock() {
                        st.last_toast_path = first.clone();
                        st.toast_seq = st.toast_seq.max(export_toast_seq).wrapping_add(1);
                    }
                    ui.set_reader_toast_text(format!("已导出：{}", name).into());
                    ui.set_reader_toast_has_output(first.is_some());
                    ui.set_reader_toast_visible(true);
                }
                Err(e) => {
                    let msg = format!("{:#}", e);
                    log_error!("reader", "export failed: {}", msg);
                    if let Ok(mut st) = state.lock() {
                        st.last_toast_path = None;
                        st.toast_seq = st.toast_seq.max(export_toast_seq).wrapping_add(1);
                    }
                    ui.set_reader_toast_text(format!("导出失败：{}", msg).into());
                    ui.set_reader_toast_has_output(false);
                    ui.set_reader_toast_visible(true);
                }
            }
        });
    });
}
