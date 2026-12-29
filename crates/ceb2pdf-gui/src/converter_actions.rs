use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, Mutex};

use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::{ConvertOptions, OutputFormat};
use slint::ComponentHandle;

use crate::AppWindow;
use crate::app_state::{AppState, BrowserMode, format_elapsed, persist_config};
use crate::dialog::{self, PickOutcome};
use crate::dialog_runner::spawn_picker;
use crate::file_browser::open_builtin_file_browser;
use crate::task_view::sync_ui;
use crate::worker::{BatchJob, WorkerEvent};

pub fn wire_converter_callbacks<F>(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    dialog_busy: &Arc<AtomicBool>,
    x11_win_id: &Arc<AtomicU32>,
    enqueue_paths: F,
) where
    F: Fn(Vec<PathBuf>) + Clone + Send + 'static,
{
    let ui_weak = ui.as_weak();
    {
        let enqueue = enqueue_paths.clone();
        let state_fb = Arc::clone(state);
        let busy = Arc::clone(dialog_busy);
        let x11_id = Arc::clone(x11_win_id);
        let weak = ui_weak.clone();
        ui.on_add_files(move || {
            let enqueue = enqueue.clone();
            let state_done = Arc::clone(&state_fb);
            spawn_picker(
                &busy,
                &x11_id,
                &weak,
                dialog::pick_ceb_files,
                move |ui, outcome| match outcome {
                    PickOutcome::Selected(files) if !files.is_empty() => enqueue(files),
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS file pickers unavailable; opening built-in Slint file browser"
                        );
                        open_builtin_file_browser(
                            &ui,
                            &state_done,
                            BrowserMode::AddFiles,
                            "选择 CEB / CEBX 文件",
                        );
                    }
                    _ => {}
                },
            );
        });
    }
    {
        let enqueue = enqueue_paths;
        let state_fb = Arc::clone(state);
        let busy = Arc::clone(dialog_busy);
        let x11_id = Arc::clone(x11_win_id);
        let weak = ui_weak.clone();
        ui.on_add_folder(move || {
            let enqueue = enqueue.clone();
            let state_done = Arc::clone(&state_fb);
            spawn_picker(
                &busy,
                &x11_id,
                &weak,
                |parent| dialog::pick_folder("选择包含 CEB / CEBX 文件的文件夹", parent),
                move |ui, outcome| match outcome {
                    PickOutcome::Selected(dir) => enqueue(vec![dir]),
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS folder pickers unavailable; opening built-in Slint folder browser"
                        );
                        open_builtin_file_browser(
                            &ui,
                            &state_done,
                            BrowserMode::AddFolder,
                            "选择包含 CEB / CEBX 文件的文件夹",
                        );
                    }
                    PickOutcome::Cancelled => {}
                },
            );
        });
    }
    {
        let state = Arc::clone(state);
        let busy = Arc::clone(dialog_busy);
        let x11_id = Arc::clone(x11_win_id);
        let weak = ui_weak.clone();
        ui.on_browse_output_dir(move || {
            let st_done = Arc::clone(&state);
            spawn_picker(
                &busy,
                &x11_id,
                &weak,
                |parent| dialog::pick_folder("选择导出目录", parent),
                move |ui, outcome| match outcome {
                    PickOutcome::Selected(dir) => {
                        let disp = dir.display().to_string();
                        let mut st = st_done.lock().unwrap();
                        st.custom_output_dir = Some(dir);
                        ui.set_output_dir_display(disp.into());
                        ui.set_has_custom_output_dir(true);
                        persist_config(&ui, &st);
                    }
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS folder pickers unavailable; opening built-in Slint browser for output dir"
                        );
                        open_builtin_file_browser(
                            &ui,
                            &st_done,
                            BrowserMode::OutputDir,
                            "选择导出目录",
                        );
                    }
                    PickOutcome::Cancelled => {}
                },
            );
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_clear_tasks(move || {
            let mut st = state.lock().unwrap();
            for task in &st.tasks {
                st.controller.cancel_task(task.id);
            }
            if let Some(ui) = weak.upgrade()
                && ui.get_is_converting()
            {
                st.controller.abort_batch();
                ui.set_is_paused(false);
            }
            st.tasks.clear();
            st.selected_id = -1;
            if st.active_filter == 4 {
                st.active_filter = 0;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_active_filter(st.active_filter);
                sync_ui(&ui, &mut st);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_reset_output_dir(move || {
            let mut st = state.lock().unwrap();
            st.custom_output_dir = None;
            if let Some(ui) = weak.upgrade() {
                ui.set_output_dir_display("与源文件同目录".into());
                ui.set_has_custom_output_dir(false);
                persist_config(&ui, &st);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_filter_changed(move |idx| {
            let mut st = state.lock().unwrap();
            st.active_filter = idx;
            if let Some(ui) = weak.upgrade() {
                sync_ui(&ui, &mut st);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_select_task(move |id| {
            let mut st = state.lock().unwrap();
            let already = st.selected_id == id;
            st.selected_id = id;
            if let Some(ui) = weak.upgrade() {
                sync_ui(&ui, &mut st);
                if already {
                    ui.set_active_tab(1);
                }
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_remove_task(move |id| {
            let mut st = state.lock().unwrap();
            st.controller.cancel_task(id);
            st.tasks.retain(|t| t.id != id);
            if st.selected_id == id {
                st.selected_id = st.tasks.first().map(|t| t.id).unwrap_or(-1);
            }
            if st.active_filter == 4 && !st.tasks.iter().any(|t| t.status == 3) {
                st.active_filter = 0;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_active_filter(st.active_filter);
                sync_ui(&ui, &mut st);
            }
        });
    }
    {
        let state = Arc::clone(state);
        ui.on_cancel_task(move |id| {
            let st = state.lock().unwrap();
            st.controller.cancel_task(id);
        });
    }
    {
        let state = Arc::clone(state);
        ui.on_open_task_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(first) = st
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.written_files.first())
            {
                dialog::open_file(first);
            }
        });
    }
    {
        let state = Arc::clone(state);
        ui.on_open_task_second_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(second) = st
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.written_files.get(1))
            {
                dialog::open_file(second);
            }
        });
    }
    {
        let state = Arc::clone(state);
        ui.on_reveal_task_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(first) = st
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.written_files.first())
            {
                dialog::reveal_in_file_manager(first);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_toggle_pause(move || {
            let st = state.lock().unwrap();
            let next = !st.controller.is_paused();
            st.controller.set_paused(next);
            if let Some(ui) = weak.upgrade() {
                ui.set_is_paused(next);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_start_batch(move || {
            if let Some(ui) = weak.upgrade() {
                launch_jobs(&ui, &state, &weak, None);
            }
        });
    }
    {
        let state = Arc::clone(state);
        let weak = ui_weak;
        ui.on_retry_task(move |id| {
            if let Some(ui) = weak.upgrade() {
                launch_jobs(&ui, &state, &weak, Some(vec![id]));
            }
        });
    }
}

fn launch_jobs(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    ui_weak: &slint::Weak<AppWindow>,
    target_ids: Option<Vec<i32>>,
) {
    if ui.get_is_converting() {
        return;
    }
    let format = match ui.get_output_format_index() {
        0 => OutputFormat::Pdf,
        1 => OutputFormat::Docx,
        2 => OutputFormat::PdfAndDocx,
        _ => OutputFormat::Markdown,
    };
    let badge = match format {
        OutputFormat::Pdf => "PDF",
        OutputFormat::Docx => "DOC",
        OutputFormat::PdfAndDocx => "P+W",
        OutputFormat::Markdown | OutputFormat::All => "MD",
    }
    .to_string();

    let raw_pwd = ui.get_opt_password().to_string();
    let password = if raw_pwd.is_empty() {
        None
    } else {
        Some(raw_pwd)
    };
    let opts = ConvertOptions {
        format,
        pdf: PdfOptions {
            normalize_fonts: ui.get_opt_normalize_fonts(),
            verify_streams: ui.get_opt_verify_streams(),
            embed_stamps: ui.get_opt_embed_stamps(),
            embed_toc: ui.get_opt_embed_toc(),
            password,
        },
        docx: DocxOptions {
            preserve_page_breaks: ui.get_opt_docx_page_breaks(),
        },
    };
    let threads = ui.get_worker_threads().max(1) as usize;

    let jobs: Vec<BatchJob> = {
        let mut st = state.lock().unwrap();
        st.controller.reset();
        let out_dir = st.custom_output_dir.clone();
        let mut list = Vec::new();
        for task in &mut st.tasks {
            let selected = match &target_ids {
                Some(ids) => ids.contains(&task.id),
                None => true,
            };
            if selected && task.status != 1 {
                task.status = 0;
                task.progress = 0.0;
                task.status_detail.clear();
                task.warning_text.clear();
                task.elapsed_text.clear();
                task.written_files.clear();
                task.output_badge = badge.clone();
                list.push(BatchJob {
                    id: task.id,
                    input_path: task.path.clone(),
                    output_dir: out_dir.clone(),
                    options: opts.clone(),
                });
            }
        }
        if st.active_filter == 4 && !st.tasks.iter().any(|t| t.status == 3) {
            st.active_filter = 0;
        }
        list
    };

    if jobs.is_empty() {
        return;
    }

    ui.set_is_converting(true);
    ui.set_is_paused(false);
    {
        let mut st = state.lock().unwrap();
        ui.set_active_filter(st.active_filter);
        sync_ui(ui, &mut st);
    }

    let st_cb = Arc::clone(state);
    let weak_cb = ui_weak.clone();
    let st = state.lock().unwrap();
    st.controller.start_batch(jobs, threads, move |event| {
        let st_ev = Arc::clone(&st_cb);
        let weak_ev = weak_cb.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let mut st = st_ev.lock().unwrap();
            match event {
                WorkerEvent::Started { id } => {
                    if let Some(t) = st.tasks.iter_mut().find(|t| t.id == id) {
                        t.status = 1;
                        t.progress = 0.15;
                    }
                }
                WorkerEvent::Progress {
                    id,
                    progress,
                    detail,
                } => {
                    if let Some(t) = st.tasks.iter_mut().find(|t| t.id == id) {
                        t.progress = progress;
                        t.status_detail = detail;
                    }
                }
                WorkerEvent::Finished {
                    id,
                    written_files,
                    elapsed_ms,
                    summary,
                    warnings,
                } => {
                    if let Some(t) = st.tasks.iter_mut().find(|t| t.id == id) {
                        t.status = 2;
                        t.progress = 1.0;
                        t.written_files = written_files;
                        t.status_detail = summary;
                        t.warning_text = warnings.join("；");
                        t.elapsed_text = format_elapsed(elapsed_ms);
                    }
                }
                WorkerEvent::Failed { id, error } => {
                    if let Some(t) = st.tasks.iter_mut().find(|t| t.id == id) {
                        t.status = 3;
                        t.progress = 0.0;
                        t.status_detail = error;
                    }
                }
                WorkerEvent::Cancelled { id } => {
                    if let Some(t) = st.tasks.iter_mut().find(|t| t.id == id) {
                        t.status = 0;
                        t.progress = 0.0;
                        t.status_detail = "已取消".to_string();
                    }
                }
                WorkerEvent::BatchDone => {
                    if let Some(ui) = weak_ev.upgrade() {
                        ui.set_is_converting(false);
                        ui.set_is_paused(false);
                    }
                }
            }
            if st.active_filter == 4 && !st.tasks.iter().any(|t| t.status == 3) {
                st.active_filter = 0;
            }
            if let Some(ui) = weak_ev.upgrade() {
                ui.set_active_filter(st.active_filter);
                sync_ui(&ui, &mut st);
            }
        });
    });
}
