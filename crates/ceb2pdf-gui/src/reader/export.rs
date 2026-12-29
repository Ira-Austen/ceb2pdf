//! Deduplicated, directory-safe background export helpers for the reader.

use ceb2pdf_core::output::{OutputPaths, write_bytes_atomic};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::{ConvertOptions, OutputFormat, convert_file_to_directory};

use super::ReaderManager;
use crate::{AppWindow, ReaderToastKind};

fn format_label(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Docx => "Word",
        OutputFormat::Markdown => "Markdown",
        _ => "PDF",
    }
}

fn can_reuse_reader_pdf(format: OutputFormat, pdf_opts: &PdfOptions) -> bool {
    format == OutputFormat::Pdf
        && pdf_opts.normalize_fonts
        && pdf_opts.embed_stamps
        && pdf_opts.embed_toc
        && !pdf_opts.verify_streams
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

impl ReaderManager {
    pub fn export_active_tab(
        &self,
        format: OutputFormat,
        custom_output_dir: Option<PathBuf>,
        pdf_opts_template: PdfOptions,
        docx_opts: DocxOptions,
    ) {
        let (input_path, password, doc_pdf_bytes) = {
            let st = self.state.lock().unwrap();
            let Some(tab) = st.active_tab() else {
                return;
            };
            if tab.status != 1 {
                return;
            }
            let pdf_bytes = tab.doc.as_ref().map(|d| Arc::clone(&d.pdf_bytes));
            (tab.path.clone(), tab.unlocked_password.clone(), pdf_bytes)
        };

        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let label = format_label(format);
        let key = (input_path.clone(), format_key(format));
        if !self.in_flight_exports.lock().unwrap().insert(key.clone()) {
            ui.invoke_show_reader_toast(
                format!("正在导出 {label}，请稍候...").into(),
                ReaderToastKind::Progress,
            );
            return;
        }
        let guard = ExportGuard {
            set: Arc::clone(&self.in_flight_exports),
            key,
        };

        ui.invoke_show_reader_toast(
            format!("正在导出 {label}...").into(),
            ReaderToastKind::Progress,
        );

        let reuse_pdf = can_reuse_reader_pdf(format, &pdf_opts_template);
        let opts = ConvertOptions {
            format,
            pdf: PdfOptions {
                password,
                ..pdf_opts_template
            },
            docx: docx_opts,
        };

        let ui_weak = self.ui_weak.clone();
        thread::spawn(move || {
            let _guard = guard;
            // Perform directory creation and file writing entirely off the UI thread.
            let res: anyhow::Result<Option<PathBuf>> = (|| {
                let output_dir = custom_output_dir.as_deref();
                if let Some(dir) = output_dir {
                    fs::create_dir_all(dir).map_err(|e| {
                        anyhow::anyhow!("无法创建输出目录 {}：{}", dir.display(), e)
                    })?;
                }
                if reuse_pdf && let Some(bytes) = doc_pdf_bytes {
                    let target =
                        OutputPaths::in_directory(&input_path, output_dir, OutputFormat::Pdf)
                            .pdf
                            .expect("PDF output requested");
                    write_bytes_atomic(&target, &bytes)?;
                    return Ok(Some(target));
                }
                let conv = convert_file_to_directory(&input_path, output_dir, &opts)?;
                Ok(conv.written_files.into_iter().next())
            })();
            // Release the in-flight key before notifying the UI so an immediate retry
            // triggered after seeing the completion/error toast is never rejected.
            drop(_guard);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(output) => show_export_result(&ui, output),
                    Err(err) => show_export_error(&ui, err),
                }
            });
        });
    }
}

fn show_export_result(ui: &AppWindow, output: Option<PathBuf>) {
    let Some(path) = output else {
        ui.invoke_show_reader_toast("导出完成".into(), ReaderToastKind::Message);
        return;
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let message = format!("已导出：{name}");
    let open_path = path.clone();
    ui.on_reader_toast_open_output(move || crate::dialog::open_file(&open_path));
    ui.on_reader_toast_reveal_output(move || crate::dialog::reveal_in_file_manager(&path));
    ui.invoke_show_reader_toast(message.into(), ReaderToastKind::Output);
}

fn show_export_error(ui: &AppWindow, err: anyhow::Error) {
    log_error!("reader", "export failed: {err:#}");
    ui.invoke_show_reader_toast(
        format!("导出失败：{err:#}").into(),
        ReaderToastKind::Message,
    );
}
