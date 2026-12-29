use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use ceb2pdf_core::is_ceb_path;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app_state::{
    AppState, BrowserMode, FileBrowserState, RawBrowserEntry, default_browse_dir,
    enqueue_reader_open, format_size, persist_config, resolve_shortcut_dir,
};
use crate::{AppWindow, FileBrowserEntry};

pub fn open_builtin_file_browser(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    mode: BrowserMode,
    title: &str,
) {
    let mut st = state.lock().unwrap();
    st.browser.mode = mode;
    st.browser.selected.clear();
    if !st.browser.current_dir.is_dir() {
        st.browser.current_dir = default_browse_dir();
    }
    ui.set_file_browser_mode(mode.as_i32());
    ui.set_file_browser_select_files(mode.is_file_mode());
    ui.set_file_browser_title(title.into());
    reload_builtin_browser(ui, &mut st);
    ui.set_file_browser_open(true);
}

pub fn reload_builtin_browser(ui: &AppWindow, st: &mut AppState) {
    let dir = st.browser.current_dir.clone();
    let mode = st.browser.mode;
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(RawBrowserEntry {
                    name,
                    path: p,
                    is_dir: true,
                    size_text: String::new(),
                });
            } else if is_ceb_path(&p) {
                files.push(RawBrowserEntry {
                    name,
                    path: p,
                    is_dir: false,
                    size_text: format_size(meta.len()),
                });
            }
        }
    }

    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());

    let ceb_count = files.len();
    let mut entries = dirs;
    if mode.is_file_mode() {
        entries.append(&mut files);
    }
    st.browser.entries = entries;

    ui.set_file_browser_dir_ceb_count(if !mode.is_file_mode() && ceb_count > 0 {
        format!("含 {ceb_count} 个 CEB/CEBX 文件").into()
    } else {
        SharedString::default()
    });
    sync_builtin_browser_ui(ui, &st.browser);
}

pub fn sync_builtin_browser_ui(ui: &AppWindow, browser: &FileBrowserState) {
    ui.set_file_browser_dir(browser.current_dir.display().to_string().into());
    ui.set_file_browser_selected_count(browser.selected.len() as i32);
    let model: Vec<FileBrowserEntry> = browser
        .entries
        .iter()
        .map(|e| FileBrowserEntry {
            name: e.name.clone().into(),
            path: e.path.display().to_string().into(),
            is_dir: e.is_dir,
            size_text: e.size_text.clone().into(),
            selected: !e.is_dir && browser.selected.contains(&e.path),
        })
        .collect();
    ui.set_file_browser_entries(ModelRc::from(Rc::new(VecModel::from(model))));
}

pub fn wire_file_browser_callbacks<F>(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    enqueue_paths: F,
) where
    F: Fn(Vec<PathBuf>) + Clone + 'static,
{
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_navigate(move |target| {
            let target_str = target.to_string();
            let dir = resolve_shortcut_dir(&target_str);
            if dir.is_dir() {
                let mut st = state_fb.lock().unwrap();
                st.browser.current_dir = dir;
                if let Some(ui) = ui_weak.upgrade() {
                    reload_builtin_browser(&ui, &mut st);
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_up(move || {
            let mut st = state_fb.lock().unwrap();
            if let Some(parent) = st.browser.current_dir.parent().map(Path::to_path_buf)
                && parent.is_dir()
            {
                st.browser.current_dir = parent;
                if let Some(ui) = ui_weak.upgrade() {
                    reload_builtin_browser(&ui, &mut st);
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_toggle_item(move |idx| {
            let mut st = state_fb.lock().unwrap();
            let Some(entry) = st.browser.entries.get(idx as usize) else {
                return;
            };
            if entry.is_dir {
                let next_dir = entry.path.clone();
                st.browser.current_dir = next_dir;
                if let Some(ui) = ui_weak.upgrade() {
                    reload_builtin_browser(&ui, &mut st);
                }
            } else if st.browser.mode.is_file_mode() {
                let p = entry.path.clone();
                if !st.browser.selected.remove(&p) {
                    st.browser.selected.insert(p);
                }
                if let Some(ui) = ui_weak.upgrade() {
                    sync_builtin_browser_ui(&ui, &st.browser);
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_select_all(move || {
            let mut st = state_fb.lock().unwrap();
            if !st.browser.mode.is_file_mode() {
                return;
            }
            let file_paths: Vec<PathBuf> = st
                .browser
                .entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            let all_selected = !file_paths.is_empty()
                && file_paths.iter().all(|p| st.browser.selected.contains(p));
            if all_selected {
                for p in file_paths {
                    st.browser.selected.remove(&p);
                }
            } else {
                for p in file_paths {
                    st.browser.selected.insert(p);
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_builtin_browser_ui(&ui, &st.browser);
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_confirm(move || {
            let (mode, dir, mut selected_files) = {
                let mut st = state_fb.lock().unwrap();
                let files: Vec<PathBuf> = st.browser.selected.drain().collect();
                (st.browser.mode, st.browser.current_dir.clone(), files)
            };
            selected_files.sort();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_file_browser_open(false);
                match mode {
                    BrowserMode::AddFiles => {
                        if !selected_files.is_empty() {
                            log_info!(
                                "dialog",
                                "built-in browser selected {} file(s)",
                                selected_files.len()
                            );
                            enqueue_paths(selected_files);
                        }
                    }
                    BrowserMode::AddFolder => {
                        log_info!(
                            "dialog",
                            "built-in browser selected folder: {}",
                            dir.display()
                        );
                        enqueue_paths(vec![dir]);
                    }
                    BrowserMode::OutputDir => {
                        log_info!(
                            "dialog",
                            "built-in browser selected output dir: {}",
                            dir.display()
                        );
                        let disp = dir.display().to_string();
                        let mut st = state_fb.lock().unwrap();
                        st.custom_output_dir = Some(dir);
                        ui.set_output_dir_display(disp.into());
                        ui.set_has_custom_output_dir(true);
                        persist_config(&ui, &st);
                    }
                    BrowserMode::ReaderOpenFiles => {
                        if !selected_files.is_empty() {
                            log_info!(
                                "dialog",
                                "built-in browser selected {} file(s) for reader",
                                selected_files.len()
                            );
                            enqueue_reader_open(selected_files);
                            ui.invoke_reader_drain_pending_opens();
                        }
                    }
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_cancel(move || {
            if let Ok(mut st) = state_fb.lock() {
                st.browser.selected.clear();
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_file_browser_open(false);
            }
        });
    }
}
