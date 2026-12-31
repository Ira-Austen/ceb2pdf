#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod logger;
mod app_state;
mod config;
mod converter_actions;
mod dialog;
mod dialog_runner;
mod file_assoc;
mod file_browser;
mod icon;
#[cfg(target_os = "linux")]
mod linux_desktop;
#[cfg(target_os = "linux")]
mod linux_gtk_dialog;
#[cfg(target_os = "linux")]
mod linux_watchers;
#[cfg(target_os = "macos")]
mod macos_open_file;
mod reader;
mod single_instance;
mod task_view;
mod window_events;
mod window_geometry;
mod worker;
mod xdg_assoc;

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::Result;
use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::{OutputFormat, inspect_bytes, is_ceb_path};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::app_state::{
    AppState, BrowserMode, TaskRecord, apply_theme, collect_ceb_dir, drain_reader_opens,
    enqueue_reader_open, log_startup_env, persist_config, platform_ui_font, resolve_cli_path,
    should_open_in_reader, sync_assoc_status,
};
use crate::converter_actions::wire_converter_callbacks;
use crate::dialog::PickOutcome;
use crate::dialog_runner::spawn_picker;
use crate::file_browser::{open_builtin_file_browser, wire_file_browser_callbacks};
use crate::task_view::sync_ui;
use crate::window_events::{
    WindowEventDeps, spawn_initial_window_setup, wire_window_controls, wire_winit_window_events,
};

slint::include_modules!();

enum IpcDispatch {
    Pending(Vec<single_instance::IpcCommand>),
    Ready(Box<dyn Fn(single_instance::IpcCommand) + Send + Sync>),
}

struct LaunchOptions {
    initial_files: Vec<PathBuf>,
    force_software: bool,
    force_gpu: bool,
    force_wayland: bool,
    force_native_titlebar: bool,
    force_custom_titlebar: bool,
    force_convert: bool,
    force_new_window: bool,
    cli_verbose: bool,
    unresolved_args: Vec<String>,
}

fn parse_cli_args(args: &[OsString]) -> LaunchOptions {
    let mut opts = LaunchOptions {
        initial_files: Vec::new(),
        force_software: false,
        force_gpu: false,
        force_wayland: false,
        force_native_titlebar: false,
        force_custom_titlebar: false,
        force_convert: false,
        force_new_window: false,
        cli_verbose: false,
        unresolved_args: Vec::new(),
    };
    for arg in args {
        let s = arg.to_str();
        match s {
            Some("--software-render") => opts.force_software = true,
            Some("--gpu-render") => opts.force_gpu = true,
            Some("--wayland") => opts.force_wayland = true,
            Some("--native-titlebar") => opts.force_native_titlebar = true,
            Some("--custom-titlebar") => opts.force_custom_titlebar = true,
            Some("--convert") => opts.force_convert = true,
            Some("--new-window") => opts.force_new_window = true,
            Some("--debug" | "--verbose" | "-v") => opts.cli_verbose = true,
            _ => {
                if let Some(p) = resolve_cli_path(arg) {
                    opts.initial_files.push(p);
                } else if !s.is_some_and(|t| t.starts_with('-')) {
                    opts.unresolved_args
                        .push(arg.to_string_lossy().into_owned());
                }
            }
        }
    }
    opts
}

fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();

    #[cfg(target_os = "linux")]
    if args.first().and_then(|s| s.to_str()) == Some("--internal-gtk-dialog") {
        let str_args: Vec<String> = args[1..]
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        std::process::exit(linux_gtk_dialog::run_helper_from_args(&str_args));
    }

    let launch = parse_cli_args(&args);
    let (cfg, cfg_path) = config::AppConfig::load();
    let log_path = logger::init(
        launch.cli_verbose,
        Some(logger::Level::from_index(cfg.log_level)),
    );
    logger::install_panic_hook();
    for bad in &launch.unresolved_args {
        log_info!("startup", "unresolved CLI path argument: {:?}", bad);
    }

    let ipc_cmd = single_instance::IpcCommand {
        mode_convert: launch.force_convert,
        paths: launch.initial_files.clone(),
    };
    let ipc_handler: Arc<Mutex<IpcDispatch>> =
        Arc::new(Mutex::new(IpcDispatch::Pending(Vec::new())));
    let _instance_guard = if cfg.single_instance && !launch.force_new_window {
        let slot = Arc::clone(&ipc_handler);
        match single_instance::try_handoff_or_listen(&ipc_cmd, move |cmd| {
            let mut guard = match slot.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            match &mut *guard {
                IpcDispatch::Pending(q) => q.push(cmd),
                IpcDispatch::Ready(cb) => cb(cmd),
            }
        }) {
            single_instance::InstanceRole::ForwardedToPrimary => {
                log_info!(
                    "startup",
                    "forwarded {} path(s) (mode_convert={}) to running primary instance; exiting",
                    launch.initial_files.len(),
                    launch.force_convert
                );
                return Ok(());
            }
            single_instance::InstanceRole::Primary(g) => Some(g),
        }
    } else {
        None
    };

    if let Err(err) = run_app(cfg, cfg_path, launch, ipc_handler, log_path) {
        logger::record_fatal_error("main", &err);
        return Err(err);
    }
    Ok(())
}

fn select_backend(
    use_software: bool,
    force_gpu: bool,
    force_wayland: bool,
    use_custom_titlebar: bool,
) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::winit::platform::wayland::WindowAttributesExtWayland;
        use slint::winit_030::winit::platform::x11::{WindowAttributesExtX11, WindowType};

        let mut ev_builder = slint::winit_030::winit::event_loop::EventLoop::<
            slint::winit_030::SlintEvent,
        >::with_user_event();
        let using_wayland =
            linux_desktop::configure_unix_event_loop(&mut ev_builder, force_wayland);
        let mut selector = slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_event_loop_builder(ev_builder)
            .with_winit_window_attributes_hook(move |attrs| {
                let attrs = attrs
                    .with_transparent(false)
                    .with_decorations(!use_custom_titlebar);
                let attrs = WindowAttributesExtX11::with_name(attrs, "ceb2pdf", "ceb2pdf")
                    .with_x11_window_type(vec![WindowType::Normal]);
                WindowAttributesExtWayland::with_name(attrs, "ceb2pdf", "")
            });
        if use_software {
            selector = selector.renderer_name("software".into());
        } else if force_gpu {
            selector = selector.renderer_name("femtovg".into());
        }
        selector.select()?;

        // Only set xdg_app_id on Wayland: on X11 Slint clears WM_CLASS instance if set.
        if using_wayland {
            let _ = slint::set_xdg_app_id("ceb2pdf");
        }
        Ok(using_wayland)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (force_gpu, force_wayland, use_custom_titlebar);
        if use_software {
            slint::BackendSelector::new()
                .backend_name("winit".into())
                .renderer_name("software".into())
                .select()?;
        }
        Ok(false)
    }
}

fn spawn_enqueue_and_inspect(
    raw_paths: Vec<PathBuf>,
    state: Arc<Mutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
) {
    // Expand directories off the UI thread so dropping large trees stays responsive.
    thread::spawn(move || {
        let mut expanded = Vec::new();
        for p in raw_paths {
            if p.is_dir() {
                collect_ceb_dir(&p, &mut expanded);
            } else {
                expanded.push(p);
            }
        }
        let st_add = Arc::clone(&state);
        let weak_add = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let mut added: Vec<(i32, PathBuf)> = Vec::new();
            let mut skipped = 0usize;
            {
                let mut st = st_add.lock().unwrap();
                for path in expanded {
                    if !is_ceb_path(&path) || st.tasks.iter().any(|t| t.path == path) {
                        skipped += 1;
                        continue;
                    }
                    let id = st.next_id;
                    st.next_id += 1;
                    let file_name = path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let file_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    st.tasks.push(TaskRecord {
                        id,
                        path: path.clone(),
                        file_name,
                        file_size,
                        status: 0,
                        progress: 0.0,
                        status_detail: String::new(),
                        warning_text: String::new(),
                        elapsed_text: String::new(),
                        output_badge: "PDF".to_string(),
                        written_files: Vec::new(),
                        info: None,
                        info_rev: 0,
                    });
                    if st.selected_id < 0 {
                        st.selected_id = id;
                    }
                    added.push((id, path));
                }
                if let Some(ui) = weak_add.upgrade() {
                    sync_ui(&ui, &mut st);
                }
            }
            log_info!(
                "queue",
                "enqueue_paths: added={} skipped={}",
                added.len(),
                skipped
            );
            if added.is_empty() {
                return;
            }

            // Bounded inspection pool (1..=4 threads) instead of one thread per dropped file.
            let pool_size = added.len().min(4);
            let queue = Arc::new(Mutex::new(VecDeque::from(added)));
            for _ in 0..pool_size {
                let q = Arc::clone(&queue);
                let st_bg = Arc::clone(&st_add);
                let weak_bg = weak_add.clone();
                thread::spawn(move || {
                    while let Some((id, path)) = q.lock().ok().and_then(|mut g| g.pop_front()) {
                        let inspected = inspect_task_file(id, &path);
                        let st_done = Arc::clone(&st_bg);
                        let weak_done = weak_bg.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            let mut st = st_done.lock().unwrap();
                            if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                                task.info = inspected;
                                task.info_rev = task.info_rev.wrapping_add(1);
                            }
                            if let Some(ui) = weak_done.upgrade() {
                                sync_ui(&ui, &mut st);
                            }
                        });
                    }
                });
            }
        });
    });
}

fn inspect_task_file(id: i32, path: &PathBuf) -> Option<ceb2pdf_core::CebInfo> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            log_warn!(
                "inspect",
                "id={} file={} read failed: {}",
                id,
                path.display(),
                e
            );
            return None;
        }
    };
    match inspect_bytes(&bytes) {
        Ok(info) => {
            let pages = info.pdf.as_ref().map(|p| p.page_count).unwrap_or(0);
            let filter = info
                .pdf
                .as_ref()
                .and_then(|p| p.encrypt_filter.as_deref())
                .unwrap_or("None");
            log_info!(
                "inspect",
                "id={} file={} format={:?} v{}.{:02} pages={} filter={} stamps={} toc={}",
                id,
                path.display(),
                info.format,
                info.version_major,
                info.version_minor,
                pages,
                filter,
                info.stamps.len(),
                info.toc_entries.len()
            );
            for (si, s) in info.stamps.iter().enumerate() {
                let w = s.rect.right - s.rect.left;
                let h = s.rect.bottom - s.rect.top;
                log_debug!(
                    "inspect",
                    "  seal[{}] id={} page={} signer={:?} bmp={}x{} rect=({:.1}, {:.1})-({:.1}, {:.1}) size={:.1}x{:.1}pt",
                    si,
                    id,
                    s.page,
                    s.signer,
                    s.width,
                    s.height,
                    s.rect.left,
                    s.rect.top,
                    s.rect.right,
                    s.rect.bottom,
                    w,
                    h
                );
            }
            Some(info)
        }
        Err(e) => {
            log_warn!(
                "inspect",
                "id={} file={} inspect failed: {:#}",
                id,
                path.display(),
                e
            );
            None
        }
    }
}

fn run_app(
    cfg: config::AppConfig,
    cfg_path: Option<PathBuf>,
    launch: LaunchOptions,
    ipc_handler: Arc<Mutex<IpcDispatch>>,
    log_path: Option<PathBuf>,
) -> Result<()> {
    let env_backend_set = std::env::var("SLINT_BACKEND").is_ok();
    let use_software = launch.force_software
        || (!launch.force_gpu
            && !env_backend_set
            && cfg!(any(target_os = "windows", target_os = "linux")));

    #[cfg(target_os = "linux")]
    let use_custom_titlebar = launch.force_custom_titlebar
        || (!launch.force_native_titlebar && linux_desktop::is_domestic_desktop());
    #[cfg(not(target_os = "linux"))]
    let use_custom_titlebar = {
        let _ = launch.force_native_titlebar;
        launch.force_custom_titlebar
    };

    #[cfg(target_os = "linux")]
    let linux_assets = Arc::new(linux_desktop::ensure_desktop_assets());

    let using_wayland = select_backend(
        use_software,
        launch.force_gpu,
        launch.force_wayland,
        use_custom_titlebar,
    )?;

    let ui = AppWindow::new()?;
    #[cfg(target_os = "macos")]
    macos_open_file::install();
    ui.set_ui_font_family(platform_ui_font().into());
    ui.set_window_icon(icon::generate_slint_app_icon());
    ui.set_use_custom_titlebar(use_custom_titlebar);

    let effective_log_level = logger::current_level().to_index();
    let cpu_count = thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4);
    let max_threads = cpu_count.max(2);
    let initial_threads = cfg
        .worker_threads
        .unwrap_or_else(|| cpu_count.clamp(2, 6))
        .clamp(1, max_threads);

    ui.set_max_threads(max_threads);
    ui.set_worker_threads(initial_threads);
    ui.set_theme_mode(cfg.theme_mode.clamp(0, 2));
    ui.set_output_format_index(cfg.output_format_index.clamp(0, 3));
    ui.set_opt_embed_stamps(cfg.embed_stamps);
    ui.set_opt_embed_toc(cfg.embed_toc);
    ui.set_opt_normalize_fonts(cfg.normalize_fonts);
    ui.set_opt_verify_streams(cfg.verify_streams);
    ui.set_opt_docx_page_breaks(cfg.docx_page_breaks);
    ui.set_opt_single_instance(cfg.single_instance);
    ui.set_log_level(effective_log_level);

    let reader = reader::ReaderManager::new(&ui, cfg.reader_sidebar_open);
    if let Some(ref dir) = cfg.custom_output_dir {
        ui.set_output_dir_display(dir.display().to_string().into());
        ui.set_has_custom_output_dir(true);
    }
    ui.set_config_path_info(
        cfg_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "当前目录不可写（未启用持久化）".to_string())
            .into(),
    );
    ui.set_log_path_info(
        log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    log_startup_env(
        launch.force_software,
        launch.force_gpu,
        launch.force_wayland,
        use_custom_titlebar,
        launch.initial_files.len(),
        log_path.as_deref(),
        cfg_path.as_deref(),
    );
    ui.set_app_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    ui.set_platform_info(
        format!(
            "{} / {} · ceb2pdf v{}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            env!("CARGO_PKG_VERSION")
        )
        .into(),
    );
    ui.set_renderer_info(
        if use_software
            || std::env::var("SLINT_BACKEND")
                .map(|v| v.contains("software"))
                .unwrap_or(false)
        {
            "Winit + Software (高清抗锯齿 CPU 渲染 · 零 GPU 依赖)".into()
        } else {
            "Winit + FemtoVG GPU（异常自动降级 Software CPU）".into()
        },
    );

    let mut initial_state = AppState::new();
    initial_state.theme_mode = cfg.theme_mode.clamp(0, 2);
    initial_state.custom_output_dir = cfg.custom_output_dir.clone();
    initial_state.log_level = cfg.log_level.clamp(0, 3);
    initial_state.window_geometry = cfg.window_geometry;
    initial_state.window_maximized = cfg.window_maximized;
    let state = Arc::new(Mutex::new(initial_state));
    let x11_win_id = Arc::new(AtomicU32::new(0));
    let dialog_busy = Arc::new(AtomicBool::new(false));
    let win_deps = WindowEventDeps {
        state: Arc::clone(&state),
        #[cfg(target_os = "linux")]
        x11_win_id: Arc::clone(&x11_win_id),
        #[cfg(target_os = "linux")]
        theme_probe_busy: Arc::new(AtomicBool::new(false)),
        #[cfg(target_os = "linux")]
        icon_reapply_redraw: Arc::new(AtomicU8::new(0)),
        #[cfg(target_os = "linux")]
        icon_reapply_focus: Arc::new(AtomicU8::new(0)),
        use_custom_titlebar,
        #[cfg(target_os = "linux")]
        linux_assets: Arc::clone(&linux_assets),
        #[cfg(target_os = "linux")]
        x11_input_state: Arc::new(linux_watchers::X11UnfocusedInputState::new()),
        #[cfg(target_os = "linux")]
        theme_watcher_slot: Rc::new(std::cell::RefCell::new(None)),
        #[cfg(target_os = "linux")]
        last_corner_key: Arc::new(Mutex::new((0, 0, 0, false))),
    };

    let enqueue_paths = {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |raw_paths: Vec<PathBuf>| {
            spawn_enqueue_and_inspect(raw_paths, Arc::clone(&state), ui_weak.clone());
        }
    };

    wire_winit_window_events(&ui, &win_deps, enqueue_paths.clone());
    wire_window_controls(&ui, &state, use_custom_titlebar);
    wire_file_browser_callbacks(&ui, &state, enqueue_paths.clone());
    wire_converter_callbacks(
        &ui,
        &state,
        &dialog_busy,
        &x11_win_id,
        enqueue_paths.clone(),
    );
    wire_settings_callbacks(
        &ui,
        &state,
        #[cfg(target_os = "linux")]
        &x11_win_id,
        #[cfg(target_os = "linux")]
        &linux_assets,
    );
    wire_reader_callbacks(&ui, &state, &reader, &dialog_busy, &x11_win_id);
    wire_file_assoc_callbacks(&ui);
    spawn_initial_window_setup(&ui, &win_deps);
    wire_ipc_and_macos(&ui, ipc_handler, enqueue_paths.clone());

    if !launch.initial_files.is_empty() {
        if should_open_in_reader(&launch.initial_files, launch.force_convert) {
            reader.open_paths(launch.initial_files, None);
        } else {
            enqueue_paths(launch.initial_files);
        }
    }

    // Apply only saved position pre-map to avoid `ukui-kwin` Smart Placement flash.
    // Sizing runs after `winit_window().await` once the true monitor DPI scale factor is known,
    // except on Wayland where Slint's `physical_size_before_scale_factor` guard handles older
    // compositors that defer `wl_surface.enter` until after the first buffer commit.
    if let Some(geom) = cfg.window_geometry {
        if using_wayland {
            let w = geom
                .width
                .clamp(config::MIN_WINDOW_DIM, config::MAX_WINDOW_DIM);
            let h = geom
                .height
                .clamp(config::MIN_WINDOW_DIM, config::MAX_WINDOW_DIM);
            ui.window().set_size(slint::PhysicalSize::new(w, h));
        }
        if let Some((x, y)) = geom.pos {
            ui.window().set_position(slint::PhysicalPosition::new(x, y));
        }
    }

    ui.run()?;
    Ok(())
}

fn wire_settings_callbacks(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    #[cfg(target_os = "linux")] x11_win_id: &Arc<AtomicU32>,
    #[cfg(target_os = "linux")] linux_assets: &Arc<linux_desktop::DesktopAssets>,
) {
    let ui_weak = ui.as_weak();
    {
        let state_fmt = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_cycle_format(move || {
            if let Some(ui) = weak.upgrade() {
                let next = (ui.get_output_format_index() + 1) % 4;
                ui.set_output_format_index(next);
                persist_config(&ui, &state_fmt.lock().unwrap());
            }
        });
    }
    {
        let state_fmt = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_set_format(move |idx| {
            if let Some(ui) = weak.upgrade() {
                ui.set_output_format_index(idx.clamp(0, 3));
                persist_config(&ui, &state_fmt.lock().unwrap());
            }
        });
    }
    {
        let state_theme = Arc::clone(state);
        let weak = ui_weak.clone();
        #[cfg(target_os = "linux")]
        let (x11_theme, assets_theme) = (Arc::clone(x11_win_id), Arc::clone(linux_assets));
        ui.on_set_theme_mode(move |mode| {
            let system_dark = {
                let mut st = state_theme.lock().unwrap();
                st.theme_mode = mode.clamp(0, 2);
                st.system_dark
            };
            if let Some(ui) = weak.upgrade() {
                #[cfg(target_os = "linux")]
                apply_theme(
                    &ui,
                    mode,
                    system_dark,
                    x11_theme.load(Ordering::Relaxed),
                    &assets_theme,
                );
                #[cfg(not(target_os = "linux"))]
                apply_theme(&ui, mode, system_dark);
                persist_config(&ui, &state_theme.lock().unwrap());
            }
        });
    }
    {
        let state_thr = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_set_worker_threads(move |n| {
            if let Some(ui) = weak.upgrade() {
                let max = ui.get_max_threads().max(1);
                ui.set_worker_threads(n.clamp(1, max));
                persist_config(&ui, &state_thr.lock().unwrap());
            }
        });
    }
    {
        let state_cfg = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_settings_changed(move || {
            if let Some(ui) = weak.upgrade() {
                persist_config(&ui, &state_cfg.lock().unwrap());
            }
        });
    }
    ui.on_open_log_file(|| {
        if let Some(path) = logger::log_file_path() {
            log_info!("ui", "opening log file: {}", path.display());
            dialog::open_file(&path);
        }
    });
    ui.on_reveal_log_file(|| {
        if let Some(path) = logger::log_file_path() {
            log_info!("ui", "revealing log file: {}", path.display());
            dialog::reveal_in_file_manager(&path);
        }
    });
    {
        let state_lvl = Arc::clone(state);
        let weak = ui_weak;
        ui.on_set_log_level(move |lvl| {
            let clamped = lvl.clamp(0, 3);
            let parsed = logger::Level::from_index(clamped);
            logger::set_level(parsed);
            let mut st = state_lvl.lock().unwrap();
            st.log_level = clamped;
            if let Some(ui) = weak.upgrade() {
                ui.set_log_level(clamped);
                persist_config(&ui, &st);
            }
            log_info!(
                "settings",
                "log level changed to {}",
                parsed.as_config_str()
            );
        });
    }
}

fn wire_reader_callbacks(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    reader: &Rc<reader::ReaderManager>,
    dialog_busy: &Arc<AtomicBool>,
    x11_win_id: &Arc<AtomicU32>,
) {
    let ui_weak = ui.as_weak();
    {
        let state_pv = Arc::clone(state);
        let reader_pv = Rc::clone(reader);
        let weak = ui_weak.clone();
        ui.on_preview_task(move |id| {
            let task_info = {
                let st = state_pv.lock().unwrap();
                st.tasks.iter().find(|t| t.id == id).map(|t| {
                    let is_pwd = t
                        .info
                        .as_ref()
                        .is_some_and(|info| info.is_password_protected());
                    (t.path.clone(), is_pwd)
                })
            };
            if let Some((p, is_pwd)) = task_info {
                let pw = if is_pwd {
                    weak.upgrade()
                        .map(|u| u.get_opt_password().to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };
                reader_pv.open_paths(vec![p], pw);
            }
        });
    }
    {
        let state_fb = Arc::clone(state);
        let busy = Arc::clone(dialog_busy);
        let x11_id = Arc::clone(x11_win_id);
        let weak = ui_weak.clone();
        ui.on_reader_open_file(move || {
            let st_done = Arc::clone(&state_fb);
            spawn_picker(
                &busy,
                &x11_id,
                &weak,
                dialog::pick_ceb_files,
                move |ui, outcome| match outcome {
                    PickOutcome::Selected(files) if !files.is_empty() => {
                        enqueue_reader_open(files);
                        ui.invoke_reader_drain_pending_opens();
                    }
                    PickOutcome::Unavailable => {
                        open_builtin_file_browser(
                            &ui,
                            &st_done,
                            BrowserMode::ReaderOpenFiles,
                            "选择 CEB / CEBX 文件（阅读器）",
                        );
                    }
                    _ => {}
                },
            );
        });
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_drain_pending_opens(move || {
            for paths in drain_reader_opens() {
                if !paths.is_empty() {
                    r.open_paths(paths, None);
                }
            }
        });
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_switch_tab(move |id| r.switch_tab(id));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_close_tab(move |id| r.close_tab(id));
    }
    {
        let r = Rc::clone(reader);
        let state_sb = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_reader_toggle_sidebar(move || {
            let next = !r.state.lock().unwrap().sidebar_open;
            r.set_sidebar_open(next);
            if let Some(ui) = weak.upgrade() {
                persist_config(&ui, &state_sb.lock().unwrap());
            }
        });
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_set_sidebar_tab(move |idx| r.set_sidebar_tab(idx));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_goto_page(move |p| r.goto_page(p));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_zoom_in(move || r.zoom_step(true));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_zoom_out(move || r.zoom_step(false));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_set_zoom_percent(move |pct| r.set_zoom((pct as f32) / 100.0, 2));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_set_fit_mode(move |m| r.set_zoom(1.0, m));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_rotate_cw(move || r.rotate_cw());
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_set_eye_care_mode(move |m| r.set_eye_care_mode(m));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_viewport_changed(move |sy, vh, vw| r.viewport_changed(sy, vh, vw));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_unlock_document(move |pw| r.unlock_active_tab(pw.to_string()));
    }
    {
        let r = Rc::clone(reader);
        ui.on_reader_copy_current_page(move || r.copy_current_page_text());
    }
    {
        let r = Rc::clone(reader);
        let state_ex = Arc::clone(state);
        let weak = ui_weak.clone();
        ui.on_reader_export_pdf(move || {
            export_from_reader(&r, &state_ex, &weak, OutputFormat::Pdf);
        });
    }
    {
        let r = Rc::clone(reader);
        let state_ex = Arc::clone(state);
        let weak = ui_weak;
        ui.on_reader_export_docx(move || {
            export_from_reader(&r, &state_ex, &weak, OutputFormat::Docx);
        });
    }
}

fn export_from_reader(
    reader: &Rc<reader::ReaderManager>,
    state: &Arc<Mutex<AppState>>,
    ui_weak: &slint::Weak<AppWindow>,
    format: OutputFormat,
) {
    let Some(ui) = ui_weak.upgrade() else {
        return;
    };
    let out_dir = state.lock().unwrap().custom_output_dir.clone();
    let pdf_opts = PdfOptions {
        normalize_fonts: ui.get_opt_normalize_fonts(),
        verify_streams: ui.get_opt_verify_streams(),
        embed_stamps: ui.get_opt_embed_stamps(),
        embed_toc: ui.get_opt_embed_toc(),
        password: None,
    };
    let docx_opts = DocxOptions {
        preserve_page_breaks: ui.get_opt_docx_page_breaks(),
    };
    reader.export_active_tab(format, out_dir, pdf_opts, docx_opts);
}

fn wire_file_assoc_callbacks(ui: &AppWindow) {
    {
        let weak = ui.as_weak();
        ui.on_register_file_assoc(move || {
            let weak_bg = weak.clone();
            thread::spawn(move || {
                let res = file_assoc::register_open_with();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_bg.upgrade() else {
                        return;
                    };
                    match res {
                        Ok(status) => sync_assoc_status(&ui, &status),
                        Err(e) => {
                            log_error!("file_assoc", "register failed: {:#}", e);
                            ui.set_assoc_detail(format!("注册失败：{}", e).into());
                        }
                    }
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_unregister_file_assoc(move || {
            let weak_bg = weak.clone();
            thread::spawn(move || {
                let res = file_assoc::unregister_open_with();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_bg.upgrade() else {
                        return;
                    };
                    match res {
                        Ok(status) => sync_assoc_status(&ui, &status),
                        Err(e) => {
                            log_error!("file_assoc", "unregister failed: {:#}", e);
                            ui.set_assoc_detail(format!("取消注册失败：{}", e).into());
                        }
                    }
                });
            });
        });
    }
}

fn wire_ipc_and_macos<F>(ui: &AppWindow, ipc_handler: Arc<Mutex<IpcDispatch>>, enqueue_paths: F)
where
    F: Fn(Vec<PathBuf>) + Clone + Send + Sync + 'static,
{
    {
        let weak_ipc = ui.as_weak();
        let enqueue_ipc = enqueue_paths.clone();
        let dispatch_fn: Box<dyn Fn(single_instance::IpcCommand) + Send + Sync> =
            Box::new(move |cmd| {
                let weak_u = weak_ipc.clone();
                let enq = enqueue_ipc.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_u.upgrade() else {
                        return;
                    };
                    let _ = ui.window().with_winit_window(|win| {
                        win.set_minimized(false);
                        win.focus_window();
                    });
                    if should_open_in_reader(&cmd.paths, cmd.mode_convert) {
                        enqueue_reader_open(cmd.paths);
                        ui.invoke_reader_drain_pending_opens();
                    } else if !cmd.paths.is_empty() {
                        ui.set_app_mode(0);
                        ui.set_active_tab(0);
                        enq(cmd.paths);
                    }
                });
            });
        let pending = {
            let mut slot = ipc_handler.lock().unwrap();
            let old = std::mem::replace(&mut *slot, IpcDispatch::Ready(dispatch_fn));
            match old {
                IpcDispatch::Pending(q) => q,
                IpcDispatch::Ready(_) => Vec::new(),
            }
        };
        if !pending.is_empty() {
            let slot = ipc_handler.lock().unwrap();
            if let IpcDispatch::Ready(ref cb) = *slot {
                for cmd in pending {
                    cb(cmd);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let weak_mac = ui.as_weak();
        let enqueue_mac = enqueue_paths;
        macos_open_file::set_handler(move |paths| {
            let weak_u = weak_mac.clone();
            let enq = enqueue_mac.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak_u.upgrade() else {
                    return;
                };
                let _ = ui.window().with_winit_window(|win| {
                    win.set_minimized(false);
                    win.focus_window();
                });
                if should_open_in_reader(&paths, false) {
                    enqueue_reader_open(paths);
                    ui.invoke_reader_drain_pending_opens();
                } else if !paths.is_empty() {
                    ui.set_app_mode(0);
                    ui.set_active_tab(0);
                    enq(paths);
                }
            });
        });
    }
}
