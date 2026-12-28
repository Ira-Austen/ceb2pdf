#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod logger;
mod config;
mod dialog;
mod file_assoc;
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
mod worker;
mod xdg_assoc;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::Result;
use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::stamp::SealStamp;
use ceb2pdf_core::toc::TocNode;
use ceb2pdf_core::{
    CebInfo, ConvertOptions, DocumentFormat, OutputFormat, inspect_bytes,
};
use slint::winit_030::{
    EventResult, WinitWindowAccessor, winit::event::WindowEvent,
    winit::window::ResizeDirection, winit::window::Theme as WinitTheme,
};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::dialog::PickOutcome;
use crate::worker::{BatchController, BatchJob, WorkerEvent};

slint::include_modules!();

#[derive(Debug, Clone)]
struct TaskRecord {
    id: i32,
    path: PathBuf,
    file_name: String,
    file_size: u64,
    status: i32, // 0=pending, 1=running, 2=done, 3=failed
    progress: f32,
    status_detail: String,
    warning_text: String,
    elapsed_text: String,
    output_badge: String,
    written_files: Vec<PathBuf>,
    info: Option<CebInfo>,
}

struct RawBrowserEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size_text: String,
}

struct FileBrowserState {
    mode: i32, // 0=add files, 1=add folder, 2=output dir
    current_dir: PathBuf,
    entries: Vec<RawBrowserEntry>,
    selected: HashSet<PathBuf>,
}

impl FileBrowserState {
    fn new() -> Self {
        Self {
            mode: 0,
            current_dir: default_browse_dir(),
            entries: Vec::new(),
            selected: HashSet::new(),
        }
    }
}

struct AppState {
    next_id: i32,
    tasks: Vec<TaskRecord>,
    active_filter: i32,
    selected_id: i32,
    custom_output_dir: Option<PathBuf>,
    theme_mode: i32,   // 0=跟随系统, 1=亮色, 2=暗色
    system_dark: bool,
    log_level: i32,    // 0=错误, 1=警告, 2=信息, 3=调试
    controller: BatchController,
    browser: FileBrowserState,
}

impl AppState {
    fn new() -> Self {
        Self {
            next_id: 1,
            tasks: Vec::new(),
            active_filter: 0,
            selected_id: -1,
            custom_output_dir: None,
            theme_mode: 0,
            system_dark: false,
            log_level: 2,
            controller: BatchController::new(),
            browser: FileBrowserState::new(),
        }
    }
}

fn apply_theme(
    ui: &AppWindow,
    mode: i32,
    system_dark: bool,
    #[cfg(target_os = "linux")] x11_win_id: u32,
    #[cfg(target_os = "linux")] linux_assets: &linux_desktop::DesktopAssets,
) {
    let mode = mode.clamp(0, 2);
    let is_dark = match mode {
        1 => false,
        2 => true,
        _ => system_dark,
    };
    #[cfg(not(target_os = "linux"))]
    let native_theme = match mode {
        1 => Some(WinitTheme::Light),
        2 => Some(WinitTheme::Dark),
        _ => None,
    };
    // On Linux/X11, winit maps `None` to `"dark"` in `_GTK_THEME_VARIANT`, so always pass explicit theme.
    #[cfg(target_os = "linux")]
    let native_theme = Some(if is_dark {
        WinitTheme::Dark
    } else {
        WinitTheme::Light
    });

    ui.set_theme_mode(mode);
    ui.global::<Theme>().set_dark_mode(is_dark);
    let _ = ui.window().with_winit_window(|win| {
        win.set_theme(native_theme);
        win.request_redraw();
    });
    #[cfg(target_os = "linux")]
    if x11_win_id != 0 {
        linux_desktop::apply_x11_titlebar_theme(x11_win_id, mode, is_dark, linux_assets);
    }
    #[cfg(target_os = "linux")]
    log_debug!(
        "theme",
        "apply_theme mode={} system_dark={} is_dark={} x11_win_id=0x{:x}",
        mode,
        system_dark,
        is_dark,
        x11_win_id
    );
    #[cfg(not(target_os = "linux"))]
    log_debug!("theme", "apply_theme mode={} system_dark={} is_dark={}", mode, system_dark, is_dark);
}

fn platform_ui_font() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Microsoft YaHei UI"
    }
    #[cfg(target_os = "macos")]
    {
        "PingFang SC"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "Noto Sans CJK SC"
    }
}

enum IpcDispatch {
    Pending(Vec<single_instance::IpcCommand>),
    Ready(Box<dyn Fn(single_instance::IpcCommand) + Send + Sync>),
}

fn resolve_cli_path(arg: &str) -> Option<PathBuf> {
    let p = if arg.len() >= 7 && arg[..7].eq_ignore_ascii_case("file://") {
        xdg_assoc::decode_file_uri(arg)?
    } else {
        PathBuf::from(arg)
    };
    if !p.exists() {
        return None;
    }
    if p.is_absolute() {
        Some(p)
    } else {
        std::fs::canonicalize(&p).ok().or_else(|| {
            std::env::current_dir().ok().map(|cwd| cwd.join(&p))
        })
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    #[cfg(target_os = "linux")]
    if args.first().map(String::as_str) == Some("--internal-gtk-dialog") {
        std::process::exit(linux_gtk_dialog::run_helper_from_args(&args[1..]));
    }

    let mut initial_files: Vec<PathBuf> = Vec::new();
    let mut unresolved_args: Vec<String> = Vec::new();
    let mut force_software = false;
    let mut force_gpu = false;
    let mut force_wayland = false;
    let mut force_native_titlebar = false;
    let mut force_custom_titlebar = false;
    let mut force_convert = false;
    let mut force_new_window = false;
    let mut cli_verbose = false;

    for arg in &args {
        if arg == "--software-render" {
            force_software = true;
        } else if arg == "--gpu-render" {
            force_gpu = true;
        } else if arg == "--wayland" {
            force_wayland = true;
        } else if arg == "--native-titlebar" {
            force_native_titlebar = true;
        } else if arg == "--custom-titlebar" {
            force_custom_titlebar = true;
        } else if arg == "--convert" {
            force_convert = true;
        } else if arg == "--new-window" {
            force_new_window = true;
        } else if arg == "--debug" || arg == "--verbose" || arg == "-v" {
            cli_verbose = true;
        } else if let Some(p) = resolve_cli_path(arg) {
            initial_files.push(p);
        } else if !arg.starts_with('-') {
            unresolved_args.push(arg.clone());
        }
    }

    let (cfg, cfg_path) = config::AppConfig::load();
    let log_path = logger::init(
        cli_verbose,
        Some(logger::Level::from_index(cfg.log_level)),
    );
    logger::install_panic_hook();
    for bad in &unresolved_args {
        log_info!("startup", "unresolved CLI path argument: {:?}", bad);
    }

    let ipc_cmd = single_instance::IpcCommand {
        mode_convert: force_convert,
        paths: initial_files.clone(),
    };
    let ipc_handler: Arc<Mutex<IpcDispatch>> = Arc::new(Mutex::new(IpcDispatch::Pending(Vec::new())));
    let _instance_guard = if cfg.single_instance && !force_new_window {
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
                    initial_files.len(),
                    force_convert
                );
                return Ok(());
            }
            single_instance::InstanceRole::Primary(g) => Some(g),
        }
    } else {
        None
    };

    if let Err(err) = run_app(
        cfg,
        cfg_path,
        initial_files,
        force_software,
        force_gpu,
        force_wayland,
        force_native_titlebar,
        force_custom_titlebar,
        force_convert,
        ipc_handler,
        log_path,
    ) {
        logger::record_fatal_error("main", &err);
        return Err(err);
    }
    Ok(())
}

fn log_startup_env(
    force_software: bool,
    force_gpu: bool,
    force_wayland: bool,
    use_custom_titlebar: bool,
    initial_file_count: usize,
    log_path: Option<&Path>,
    cfg_path: Option<&Path>,
) {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    log_info!(
        "startup",
        "ceb2pdf v{} ({}/{}) exe={} cwd={} flags=[software={}, gpu={}, wayland={}, custom_titlebar={}, log_level={}, verbose={}] initial_files={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        exe,
        cwd,
        force_software,
        force_gpu,
        force_wayland,
        use_custom_titlebar,
        logger::current_level().as_config_str(),
        logger::is_verbose(),
        initial_file_count
    );
    log_info!(
        "startup",
        "paths: log={} config={}",
        log_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unavailable>".to_string()),
        cfg_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unavailable>".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let vars = [
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "DESKTOP_SESSION",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "SLINT_BACKEND",
            "WINIT_UNIX_BACKEND",
            "LANG",
        ];
        let summary: Vec<String> = vars
            .iter()
            .map(|k| format!("{}={}", k, std::env::var(k).unwrap_or_default()))
            .collect();
        log_info!("startup", "linux env: {}", summary.join(" "));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_app(
    cfg: config::AppConfig,
    cfg_path: Option<PathBuf>,
    initial_files: Vec<PathBuf>,
    force_software: bool,
    force_gpu: bool,
    force_wayland: bool,
    force_native_titlebar: bool,
    force_custom_titlebar: bool,
    force_convert: bool,
    ipc_handler: Arc<Mutex<IpcDispatch>>,
    log_path: Option<PathBuf>,
) -> Result<()> {

    // On Windows and Linux (especially domestic UOS 20 / Kylin V10 SP1 GPUs), Slint's
    // Software renderer yields crisper CJK text and eliminates OpenGL driver quirks.
    // Users can still override via SLINT_BACKEND or --gpu-render.
    let env_backend_set = std::env::var("SLINT_BACKEND").is_ok();
    let use_software = force_software
        || (!force_gpu
            && !env_backend_set
            && cfg!(any(target_os = "windows", target_os = "linux")));

    #[cfg(target_os = "linux")]
    let use_custom_titlebar =
        force_custom_titlebar || (!force_native_titlebar && linux_desktop::is_domestic_desktop());
    #[cfg(not(target_os = "linux"))]
    let use_custom_titlebar = {
        let _ = force_native_titlebar;
        force_custom_titlebar
    };

    #[cfg(target_os = "linux")]
    let linux_assets = Arc::new(linux_desktop::ensure_desktop_assets());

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
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = force_wayland;
        if use_software {
            // SAFETY: called single-threaded before Slint initializes any threads/backends.
            unsafe {
                std::env::set_var("SLINT_BACKEND", "winit-software");
            }
        }
    }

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
    sync_assoc_status(&ui, &file_assoc::probe_status());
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
        force_software,
        force_gpu,
        force_wayland,
        use_custom_titlebar,
        initial_files.len(),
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
    let state = Arc::new(Mutex::new(initial_state));
    let x11_win_id = Arc::new(AtomicU32::new(0));
    let dialog_busy = Arc::new(AtomicBool::new(false));
    let theme_probe_busy = Arc::new(AtomicBool::new(false));
    let icon_reapply_redraw = Arc::new(AtomicU8::new(0));
    let icon_reapply_focus = Arc::new(AtomicU8::new(0));
    #[cfg(target_os = "linux")]
    let x11_input_state = Arc::new(linux_watchers::X11UnfocusedInputState::new());
    #[cfg(target_os = "linux")]
    let theme_watcher_slot: Rc<std::cell::RefCell<Option<linux_watchers::ThemeWatcherGuard>>> =
        Rc::new(std::cell::RefCell::new(None));
    #[cfg(target_os = "linux")]
    let last_corner_key: Arc<Mutex<(u32, u32, u16, bool)>> =
        Arc::new(Mutex::new((0, 0, 0, false)));
    let _ = (&x11_win_id, &theme_probe_busy, &icon_reapply_redraw, &icon_reapply_focus);

    // Helper: add files/folders and trigger async inspection
    let enqueue_paths = {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |raw_paths: Vec<PathBuf>| {
            let mut expanded = Vec::new();
            for p in raw_paths {
                if p.is_dir() {
                    collect_ceb_dir(&p, &mut expanded);
                } else {
                    expanded.push(p);
                }
            }

            let mut added: Vec<(i32, PathBuf)> = Vec::new();
            let mut skipped = 0usize;
            {
                let mut st = state.lock().unwrap();
                for path in expanded {
                    if !path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| {
                            e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx")
                        })
                    {
                        skipped += 1;
                        continue;
                    }
                    if st.tasks.iter().any(|t| t.path == path) {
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
                    });
                    if st.selected_id < 0 {
                        st.selected_id = id;
                    }
                    added.push((id, path));
                }
            }
            log_info!(
                "queue",
                "enqueue_paths: added={} skipped={}",
                added.len(),
                skipped
            );

            if let Some(ui) = ui_weak.upgrade() {
                sync_ui(&ui, &state.lock().unwrap());
            }

            // Inspect added CEB files on a background thread so UI stays responsive.
            for (id, path) in added {
                let st_bg = Arc::clone(&state);
                let weak_bg = ui_weak.clone();
                thread::spawn(move || {
                    let inspected = match fs::read(&path) {
                        Ok(b) => match inspect_bytes(&b) {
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
                        },
                        Err(e) => {
                            log_warn!(
                                "inspect",
                                "id={} file={} read failed: {}",
                                id,
                                path.display(),
                                e
                            );
                            None
                        }
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        let mut st = st_bg.lock().unwrap();
                        if let Some(task) = st.tasks.iter_mut().find(|t| t.id == id) {
                            task.info = inspected;
                        }
                        if let Some(ui) = weak_bg.upgrade() {
                            sync_ui(&ui, &st);
                        }
                    });
                });
            }
        }
    };

    // Native OS Drag-and-Drop + Live System Theme Sync + X11 Icon Re-apply
    {
        let enqueue = enqueue_paths.clone();
        let state_ev = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        #[cfg(target_os = "linux")]
        let (x11_ev, redraw_cnt, focus_cnt, assets_ev, probe_busy_ev, input_state_ev, corner_key_ev) = (
            Arc::clone(&x11_win_id),
            Arc::clone(&icon_reapply_redraw),
            Arc::clone(&icon_reapply_focus),
            Arc::clone(&linux_assets),
            Arc::clone(&theme_probe_busy),
            Arc::clone(&x11_input_state),
            Arc::clone(&last_corner_key),
        );
        ui.window().on_winit_window_event(move |win, event| {
            match event {
                WindowEvent::Resized(new_size) => {
                    let maximized = win.is_maximized();
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_maximized(maximized);
                    }
                    #[cfg(target_os = "linux")]
                    if use_custom_titlebar {
                        let id = x11_ev.load(Ordering::Relaxed);
                        if id != 0 {
                            let sf = f64::from(win.scale_factor());
                            let key = (
                                new_size.width,
                                new_size.height,
                                (sf * 100.0).round() as u16,
                                maximized,
                            );
                            let changed = corner_key_ev
                                .lock()
                                .map(|mut k| {
                                    if *k != key {
                                        *k = key;
                                        true
                                    } else {
                                        false
                                    }
                                })
                                .unwrap_or(false);
                            if changed {
                                linux_desktop::apply_x11_window_corners(
                                    id,
                                    new_size.width,
                                    new_size.height,
                                    sf,
                                    maximized,
                                );
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = new_size;
                }
                WindowEvent::HoveredFile(path) => {
                    log_debug!("dnd", "HoveredFile: {}", path.display());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging_file(true);
                    }
                }
                WindowEvent::HoveredFileCancelled => {
                    log_debug!("dnd", "HoveredFileCancelled");
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging_file(false);
                    }
                }
                WindowEvent::DroppedFile(path) => {
                    log_info!("dnd", "DroppedFile: {}", path.display());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging_file(false);
                        if ui.get_app_mode() == 1
                            && path.is_file()
                            && reader::is_supported_reader_ext(path)
                        {
                            let p = path.clone();
                            let weak_r = ui_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = weak_r.upgrade() {
                                    enqueue_reader_open(vec![p]);
                                    u.invoke_reader_drain_pending_opens();
                                }
                            });
                        } else {
                            ui.set_app_mode(0);
                            ui.set_active_tab(0);
                            enqueue(vec![path.clone()]);
                        }
                    }
                }
                WindowEvent::ThemeChanged(winit_theme) => {
                    let is_dark = matches!(winit_theme, WinitTheme::Dark);
                    log_info!("theme", "OS ThemeChanged: {:?}", winit_theme);
                    let mode = {
                        let mut st = state_ev.lock().unwrap();
                        st.system_dark = is_dark;
                        st.theme_mode
                    };
                    if mode == 0 {
                        if let Some(ui) = ui_weak.upgrade() {
                            #[cfg(target_os = "linux")]
                            apply_theme(&ui, 0, is_dark, x11_ev.load(Ordering::Relaxed), &assets_ev);
                            #[cfg(not(target_os = "linux"))]
                            ui.global::<Theme>().set_dark_mode(is_dark);
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                WindowEvent::RedrawRequested => {
                    let id = x11_ev.load(Ordering::Relaxed);
                    if id != 0 && redraw_cnt.fetch_add(1, Ordering::Relaxed) < 2 {
                        linux_desktop::apply_x11_window_properties(id, &assets_ev, false);
                    }
                }
                #[cfg(target_os = "linux")]
                WindowEvent::CursorMoved { .. } => {
                    input_state_ev.mark_winit_move();
                }
                #[cfg(target_os = "linux")]
                WindowEvent::MouseWheel { delta, .. } => {
                    use slint::winit_030::winit::event::MouseScrollDelta;
                    let nonzero = match delta {
                        MouseScrollDelta::LineDelta(x, y) => *x != 0.0 || *y != 0.0,
                        MouseScrollDelta::PixelDelta(p) => p.x != 0.0 || p.y != 0.0,
                    };
                    if nonzero {
                        input_state_ev.mark_winit_wheel();
                    }
                }
                #[cfg(target_os = "linux")]
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    input_state_ev.set_scale_factor(*scale_factor as f32);
                    if use_custom_titlebar {
                        let id = x11_ev.load(Ordering::Relaxed);
                        if id != 0 {
                            let sz = win.size();
                            let maximized = win.is_maximized();
                            let key = (
                                sz.width,
                                sz.height,
                                (*scale_factor * 100.0).round() as u16,
                                maximized,
                            );
                            let changed = corner_key_ev
                                .lock()
                                .map(|mut k| {
                                    if *k != key {
                                        *k = key;
                                        true
                                    } else {
                                        false
                                    }
                                })
                                .unwrap_or(false);
                            if changed {
                                linux_desktop::apply_x11_window_corners(
                                    id,
                                    sz.width,
                                    sz.height,
                                    *scale_factor,
                                    maximized,
                                );
                            }
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                WindowEvent::Focused(false) => {
                    input_state_ev.set_focused(false);
                }
                #[cfg(target_os = "linux")]
                WindowEvent::Focused(true) => {
                    input_state_ev.set_focused(true);
                    let id = x11_ev.load(Ordering::Relaxed);
                    let (mode, sys_dark) = {
                        let st = state_ev.lock().unwrap();
                        (st.theme_mode, st.system_dark)
                    };
                    if id != 0 && focus_cnt.fetch_add(1, Ordering::Relaxed) < 2 {
                        linux_desktop::apply_x11_window_properties(id, &assets_ev, false);
                        let is_dark = match mode {
                            1 => false,
                            2 => true,
                            _ => sys_dark,
                        };
                        linux_desktop::apply_x11_titlebar_theme(id, mode, is_dark, &assets_ev);
                    }
                    // Hot-sync system dark/light mode when returning focus in "Follow System" mode.
                    if mode == 0
                        && probe_busy_ev
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                    {
                        let st_bg = Arc::clone(&state_ev);
                        let weak_bg = ui_weak.clone();
                        let x11_bg = Arc::clone(&x11_ev);
                        let assets_bg = Arc::clone(&assets_ev);
                        let busy_bg = Arc::clone(&probe_busy_ev);
                        thread::spawn(move || {
                            let detected_dark = linux_desktop::detect_system_dark();
                            busy_bg.store(false, Ordering::SeqCst);
                            let _ = slint::invoke_from_event_loop(move || {
                                let changed = {
                                    let mut st = st_bg.lock().unwrap();
                                    if st.theme_mode == 0 && st.system_dark != detected_dark {
                                        let prev = st.system_dark;
                                        st.system_dark = detected_dark;
                                        Some(prev)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(prev) = changed {
                                    log_info!(
                                        "theme",
                                        "focus hot-sync: system dark changed {} -> {}",
                                        prev,
                                        detected_dark
                                    );
                                    if let Some(ui) = weak_bg.upgrade() {
                                        apply_theme(
                                            &ui,
                                            0,
                                            detected_dark,
                                            x11_bg.load(Ordering::Relaxed),
                                            &assets_bg,
                                        );
                                    }
                                }
                            });
                        });
                    }
                }
                #[cfg(not(target_os = "linux"))]
                WindowEvent::Focused(true) => {
                    if let Some(winit_theme) = win.with_winit_window(|ww| ww.theme()).flatten() {
                        let detected_dark = matches!(winit_theme, WinitTheme::Dark);
                        let changed = {
                            let mut st = state_ev.lock().unwrap();
                            if st.theme_mode == 0 && st.system_dark != detected_dark {
                                let prev = st.system_dark;
                                st.system_dark = detected_dark;
                                Some(prev)
                            } else {
                                None
                            }
                        };
                        if let Some(prev) = changed {
                            log_info!(
                                "theme",
                                "focus hot-sync: system dark changed {} -> {}",
                                prev,
                                detected_dark
                            );
                            if let Some(ui) = ui_weak.upgrade() {
                                apply_theme(&ui, 0, detected_dark);
                            }
                        }
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // Add Files (non-blocking background thread so UI stays responsive on Linux)
    {
        let enqueue = enqueue_paths.clone();
        let state_fb = Arc::clone(&state);
        let busy = Arc::clone(&dialog_busy);
        let x11_id = Arc::clone(&x11_win_id);
        let ui_weak = ui.as_weak();
        ui.on_add_files(move || {
            if busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let parent_x11 = match x11_id.load(Ordering::Relaxed) {
                0 => None,
                v => Some(v),
            };
            let enqueue = enqueue.clone();
            let state_done = Arc::clone(&state_fb);
            let busy_done = Arc::clone(&busy);
            let weak_done = ui_weak.clone();
            thread::spawn(move || {
                let outcome = dialog::pick_ceb_files(parent_x11);
                busy_done.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || match outcome {
                    PickOutcome::Selected(files) if !files.is_empty() => enqueue(files),
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS file pickers unavailable; opening built-in Slint file browser"
                        );
                        if let Some(ui) = weak_done.upgrade() {
                            open_builtin_file_browser(
                                &ui,
                                &state_done,
                                0,
                                "选择 CEB / CEBX 文件",
                            );
                        }
                    }
                    _ => {}
                });
            });
        });
    }

    // Add Folder (non-blocking background thread)
    {
        let enqueue = enqueue_paths.clone();
        let state_fb = Arc::clone(&state);
        let busy = Arc::clone(&dialog_busy);
        let x11_id = Arc::clone(&x11_win_id);
        let ui_weak = ui.as_weak();
        ui.on_add_folder(move || {
            if busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let parent_x11 = match x11_id.load(Ordering::Relaxed) {
                0 => None,
                v => Some(v),
            };
            let enqueue = enqueue.clone();
            let state_done = Arc::clone(&state_fb);
            let busy_done = Arc::clone(&busy);
            let weak_done = ui_weak.clone();
            thread::spawn(move || {
                let outcome = dialog::pick_folder("选择包含 CEB / CEBX 文件的文件夹", parent_x11);
                busy_done.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || match outcome {
                    PickOutcome::Selected(dir) => enqueue(vec![dir]),
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS folder pickers unavailable; opening built-in Slint folder browser"
                        );
                        if let Some(ui) = weak_done.upgrade() {
                            open_builtin_file_browser(
                                &ui,
                                &state_done,
                                1,
                                "选择包含 CEB / CEBX 文件的文件夹",
                            );
                        }
                    }
                    PickOutcome::Cancelled => {}
                });
            });
        });
    }

    // Clear tasks
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_clear_tasks(move || {
            let mut st = state.lock().unwrap();
            st.tasks.clear();
            st.selected_id = -1;
            if st.active_filter == 4 {
                st.active_filter = 0;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_filter(st.active_filter);
                sync_ui(&ui, &st);
            }
        });
    }

    // Browse / Reset output dir (non-blocking background thread)
    {
        let state = Arc::clone(&state);
        let busy = Arc::clone(&dialog_busy);
        let x11_id = Arc::clone(&x11_win_id);
        let ui_weak = ui.as_weak();
        ui.on_browse_output_dir(move || {
            if busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let parent_x11 = match x11_id.load(Ordering::Relaxed) {
                0 => None,
                v => Some(v),
            };
            let st_done = Arc::clone(&state);
            let busy_done = Arc::clone(&busy);
            let weak_done = ui_weak.clone();
            thread::spawn(move || {
                let outcome = dialog::pick_folder("选择导出目录", parent_x11);
                busy_done.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || match outcome {
                    PickOutcome::Selected(dir) => {
                        let disp = dir.display().to_string();
                        let mut st = st_done.lock().unwrap();
                        st.custom_output_dir = Some(dir);
                        if let Some(ui) = weak_done.upgrade() {
                            ui.set_output_dir_display(disp.into());
                            ui.set_has_custom_output_dir(true);
                            persist_config(&ui, &st);
                        }
                    }
                    PickOutcome::Unavailable => {
                        log_warn!(
                            "dialog",
                            "all OS folder pickers unavailable; opening built-in Slint browser for output dir"
                        );
                        if let Some(ui) = weak_done.upgrade() {
                            open_builtin_file_browser(&ui, &st_done, 2, "选择导出目录");
                        }
                    }
                    PickOutcome::Cancelled => {}
                });
            });
        });
    }

    // Built-in file/folder browser callbacks
    {
        let state_fb = Arc::clone(&state);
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
        let state_fb = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_up(move || {
            let mut st = state_fb.lock().unwrap();
            if let Some(parent) = st.browser.current_dir.parent().map(Path::to_path_buf) {
                if parent.is_dir() {
                    st.browser.current_dir = parent;
                    if let Some(ui) = ui_weak.upgrade() {
                        reload_builtin_browser(&ui, &mut st);
                    }
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(&state);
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
            } else if st.browser.mode == 0 {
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
        let state_fb = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_file_browser_select_all(move || {
            let mut st = state_fb.lock().unwrap();
            if st.browser.mode != 0 {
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
        let state_fb = Arc::clone(&state);
        let enqueue = enqueue_paths.clone();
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
                    0 => {
                        if !selected_files.is_empty() {
                            log_info!(
                                "dialog",
                                "built-in browser selected {} file(s)",
                                selected_files.len()
                            );
                            enqueue(selected_files);
                        }
                    }
                    1 => {
                        log_info!("dialog", "built-in browser selected folder: {}", dir.display());
                        enqueue(vec![dir]);
                    }
                    2 => {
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
                    3 => {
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
                    _ => {}
                }
            }
        });
    }
    {
        let state_fb = Arc::clone(&state);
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
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_reset_output_dir(move || {
            let mut st = state.lock().unwrap();
            st.custom_output_dir = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_output_dir_display("与源文件同目录".into());
                ui.set_has_custom_output_dir(false);
                persist_config(&ui, &st);
            }
        });
    }

    // Filter changed
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_filter_changed(move |idx| {
            let mut st = state.lock().unwrap();
            st.active_filter = idx;
            if let Some(ui) = ui_weak.upgrade() {
                sync_ui(&ui, &st);
            }
        });
    }

    // Select task -> updates passport & opens detail if clicked again
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_select_task(move |id| {
            let mut st = state.lock().unwrap();
            let already = st.selected_id == id;
            st.selected_id = id;
            if let Some(ui) = ui_weak.upgrade() {
                sync_ui(&ui, &st);
                if already {
                    ui.set_active_tab(1);
                }
            }
        });
    }

    // Remove task
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_remove_task(move |id| {
            let mut st = state.lock().unwrap();
            st.tasks.retain(|t| t.id != id);
            if st.selected_id == id {
                st.selected_id = st.tasks.first().map(|t| t.id).unwrap_or(-1);
            }
            if st.active_filter == 4 && !st.tasks.iter().any(|t| t.status == 3) {
                st.active_filter = 0;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_filter(st.active_filter);
                sync_ui(&ui, &st);
            }
        });
    }

    // Cancel running task
    {
        let state = Arc::clone(&state);
        ui.on_cancel_task(move |id| {
            let st = state.lock().unwrap();
            st.controller.cancel_task(id);
        });
    }

    // Open / Reveal output
    {
        let state = Arc::clone(&state);
        ui.on_open_task_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(task) = st.tasks.iter().find(|t| t.id == id) {
                if let Some(first) = task.written_files.first() {
                    dialog::open_file(first);
                }
            }
        });
    }
    {
        let state = Arc::clone(&state);
        ui.on_open_task_second_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(task) = st.tasks.iter().find(|t| t.id == id) {
                if let Some(second) = task.written_files.get(1) {
                    dialog::open_file(second);
                }
            }
        });
    }
    {
        let state = Arc::clone(&state);
        ui.on_reveal_task_output(move |id| {
            let st = state.lock().unwrap();
            if let Some(task) = st.tasks.iter().find(|t| t.id == id) {
                if let Some(first) = task.written_files.first() {
                    dialog::reveal_in_file_manager(first);
                }
            }
        });
    }

    // Format selector
    {
        let state_fmt = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_cycle_format(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let next = (ui.get_output_format_index() + 1) % 4;
                ui.set_output_format_index(next);
                persist_config(&ui, &state_fmt.lock().unwrap());
            }
        });
    }
    {
        let state_fmt = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_set_format(move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_output_format_index(idx.clamp(0, 3));
                persist_config(&ui, &state_fmt.lock().unwrap());
            }
        });
    }

    // Theme mode (0=跟随系统, 1=亮色, 2=暗色) & worker threads
    {
        let state_theme = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        #[cfg(target_os = "linux")]
        let (x11_theme, assets_theme) = (Arc::clone(&x11_win_id), Arc::clone(&linux_assets));
        ui.on_set_theme_mode(move |mode| {
            let system_dark = {
                let mut st = state_theme.lock().unwrap();
                st.theme_mode = mode.clamp(0, 2);
                st.system_dark
            };
            if let Some(ui) = ui_weak.upgrade() {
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
        let state_thr = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_set_worker_threads(move |n| {
            if let Some(ui) = ui_weak.upgrade() {
                let max = ui.get_max_threads().max(1);
                ui.set_worker_threads(n.clamp(1, max));
                persist_config(&ui, &state_thr.lock().unwrap());
            }
        });
    }
    {
        let state_cfg = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_settings_changed(move || {
            if let Some(ui) = ui_weak.upgrade() {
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
        let state_lvl = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_set_log_level(move |lvl| {
            let clamped = lvl.clamp(0, 3);
            let parsed = logger::Level::from_index(clamped);
            logger::set_level(parsed);
            let mut st = state_lvl.lock().unwrap();
            st.log_level = clamped;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_log_level(clamped);
                persist_config(&ui, &st);
            }
            log_info!("settings", "log level changed to {}", parsed.as_config_str());
        });
    }

    // Integrated custom titlebar window controls (move, 8-way resize, min/max/close)
    {
        let ui_weak = ui.as_weak();
        ui.on_drag_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_resize_window(move |dir| {
            let rd = match dir {
                0 => ResizeDirection::North,
                1 => ResizeDirection::South,
                2 => ResizeDirection::West,
                3 => ResizeDirection::East,
                4 => ResizeDirection::NorthWest,
                5 => ResizeDirection::NorthEast,
                6 => ResizeDirection::SouthWest,
                7 => ResizeDirection::SouthEast,
                _ => return,
            };
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    let _ = win.drag_resize_window(rd);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|win| {
                    win.set_minimized(true);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_maximize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut next_state = false;
                let _ = ui.window().with_winit_window(|win| {
                    next_state = !win.is_maximized();
                    win.set_maximized(next_state);
                });
                ui.set_is_maximized(next_state);
            }
        });
    }
    ui.on_close_window(|| {
        let _ = slint::quit_event_loop();
    });

    // Pause / Resume batch
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_toggle_pause(move || {
            let st = state.lock().unwrap();
            let next = !st.controller.is_paused();
            st.controller.set_paused(next);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_paused(next);
            }
        });
    }

    // Start Batch Conversion & Single-task Retry (shared helper)
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_start_batch(move || {
            if let Some(ui) = ui_weak.upgrade() {
                launch_jobs(&ui, &state, &ui_weak, None);
            }
        });
    }
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        ui.on_retry_task(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                launch_jobs(&ui, &state, &ui_weak, Some(vec![id]));
            }
        });
    }

    // Detect initial OS theme once the underlying winit window is created and sync title bar + X11 icons.
    {
        let state_init = Arc::clone(&state);
        let ui_weak_init = ui.as_weak();
        #[cfg(target_os = "linux")]
        let (x11_init, assets_init, input_state_init, watcher_slot_init, corner_key_init) = (
            Arc::clone(&x11_win_id),
            Arc::clone(&linux_assets),
            Arc::clone(&x11_input_state),
            Rc::clone(&theme_watcher_slot),
            Arc::clone(&last_corner_key),
        );
        let _ = slint::spawn_local(async move {
            let Some(ui) = ui_weak_init.upgrade() else {
                return;
            };
            if let Ok(win) = ui.window().winit_window().await {
                ui.set_is_maximized(win.is_maximized());
                #[cfg(target_os = "linux")]
                input_state_init.set_scale_factor(win.scale_factor() as f32);
                #[cfg(target_os = "linux")]
                let is_dark = match win.theme() {
                    Some(WinitTheme::Dark) => {
                        log_info!("window", "initial winit theme: Dark");
                        true
                    }
                    Some(WinitTheme::Light) => {
                        log_info!("window", "initial winit theme: Light");
                        false
                    }
                    None => {
                        let d = linux_desktop::detect_system_dark();
                        log_info!("window", "initial winit theme: None -> fallback detect_system_dark={}", d);
                        d
                    }
                };
                #[cfg(not(target_os = "linux"))]
                let is_dark = matches!(win.theme(), Some(WinitTheme::Dark));

                #[cfg(target_os = "linux")]
                let xid = {
                    let id = linux_desktop::x11_window_id(&win).unwrap_or(0);
                    x11_init.store(id, Ordering::Relaxed);
                    log_info!("window", "underlying x11_window_id=0x{:x}", id);
                    if id != 0 {
                        linux_desktop::apply_x11_window_properties(id, &assets_init, true);
                        if use_custom_titlebar {
                            let sz = win.inner_size();
                            let sf = win.scale_factor();
                            let maximized = win.is_maximized();
                            if let Ok(mut k) = corner_key_init.lock() {
                                *k = (
                                    sz.width,
                                    sz.height,
                                    (sf * 100.0).round() as u16,
                                    maximized,
                                );
                            }
                            linux_desktop::apply_x11_window_corners(
                                id,
                                sz.width,
                                sz.height,
                                sf,
                                maximized,
                            );
                        }
                        linux_watchers::start_x11_unfocused_input_bridge(
                            id,
                            Arc::clone(&input_state_init),
                            ui_weak_init.clone(),
                        );
                    }
                    id
                };

                let mode = {
                    let mut st = state_init.lock().unwrap();
                    st.system_dark = is_dark;
                    st.theme_mode
                };
                #[cfg(target_os = "linux")]
                {
                    apply_theme(&ui, mode, is_dark, xid, &assets_init);
                    let st_watch = Arc::clone(&state_init);
                    let weak_watch = ui_weak_init.clone();
                    let x11_watch = Arc::clone(&x11_init);
                    let assets_watch = Arc::clone(&assets_init);
                    let guard = linux_watchers::start_theme_watcher(is_dark, move |detected_dark| {
                        let st_cb = Arc::clone(&st_watch);
                        let weak_cb = weak_watch.clone();
                        let x11_cb = Arc::clone(&x11_watch);
                        let assets_cb = Arc::clone(&assets_watch);
                        let _ = slint::invoke_from_event_loop(move || {
                            let mode_now = {
                                let mut st = st_cb.lock().unwrap();
                                st.system_dark = detected_dark;
                                st.theme_mode
                            };
                            if mode_now == 0
                                && let Some(u) = weak_cb.upgrade()
                            {
                                apply_theme(
                                    &u,
                                    0,
                                    detected_dark,
                                    x11_cb.load(Ordering::Relaxed),
                                    &assets_cb,
                                );
                            }
                        });
                    });
                    *watcher_slot_init.borrow_mut() = Some(guard);
                }
                #[cfg(not(target_os = "linux"))]
                apply_theme(&ui, mode, is_dark);
            }
        });
    }

    // Reader & Preview Callbacks
    {
        let state_pv = Arc::clone(&state);
        let reader_pv = Rc::clone(&reader);
        let ui_weak_pv = ui.as_weak();
        ui.on_preview_task(move |id| {
            let task_info = {
                let st = state_pv.lock().unwrap();
                st.tasks.iter().find(|t| t.id == id).map(|t| {
                    let is_pwd = t
                        .info
                        .as_ref()
                        .and_then(|info| info.pdf.as_ref())
                        .and_then(|p| p.encrypt_filter.as_deref())
                        .is_some_and(|f| {
                            matches!(f, "SECURITY_CEB" | "Standard" | "CEBX_LOCAL_SECURITY")
                        });
                    (t.path.clone(), is_pwd)
                })
            };
            if let Some((p, is_pwd)) = task_info {
                let pw = if is_pwd {
                    ui_weak_pv
                        .upgrade()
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
        let state_fb = Arc::clone(&state);
        let busy = Arc::clone(&dialog_busy);
        let x11_id = Arc::clone(&x11_win_id);
        let ui_weak_ro = ui.as_weak();
        ui.on_reader_open_file(move || {
            if busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            let parent_x11 = match x11_id.load(Ordering::Relaxed) {
                0 => None,
                v => Some(v),
            };
            let busy_done = Arc::clone(&busy);
            let st_done = Arc::clone(&state_fb);
            let weak_done = ui_weak_ro.clone();
            thread::spawn(move || {
                let outcome = dialog::pick_ceb_files(parent_x11);
                busy_done.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || match outcome {
                    PickOutcome::Selected(files) if !files.is_empty() => {
                        if let Some(ui) = weak_done.upgrade() {
                            enqueue_reader_open(files);
                            ui.invoke_reader_drain_pending_opens();
                        }
                    }
                    PickOutcome::Unavailable => {
                        if let Some(ui) = weak_done.upgrade() {
                            open_builtin_file_browser(
                                &ui,
                                &st_done,
                                3,
                                "选择 CEB / CEBX 文件（阅读器）",
                            );
                        }
                    }
                    _ => {}
                });
            });
        });
    }
    {
        let reader_int = Rc::clone(&reader);
        ui.on_reader_drain_pending_opens(move || {
            let batches = drain_reader_opens();
            for paths in batches {
                if !paths.is_empty() {
                    reader_int.open_paths(paths, None);
                }
            }
        });
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_switch_tab(move |id| r.switch_tab(id));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_close_tab(move |id| r.close_tab(id));
    }
    {
        let r = Rc::clone(&reader);
        let state_sb = Arc::clone(&state);
        let ui_weak_sb = ui.as_weak();
        ui.on_reader_toggle_sidebar(move || {
            let next = !r.state.lock().unwrap().sidebar_open;
            r.set_sidebar_open(next);
            if let Some(ui) = ui_weak_sb.upgrade() {
                persist_config(&ui, &state_sb.lock().unwrap());
            }
        });
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_set_sidebar_tab(move |idx| r.set_sidebar_tab(idx));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_goto_page(move |p| r.goto_page(p));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_zoom_in(move || r.zoom_step(true));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_zoom_out(move || r.zoom_step(false));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_set_zoom_percent(move |pct| r.set_zoom((pct as f32) / 100.0, 2));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_set_fit_mode(move |m| r.set_zoom(1.0, m));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_rotate_cw(move || r.rotate_cw());
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_set_eye_care_mode(move |m| r.set_eye_care_mode(m));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_viewport_changed(move |sy, vh, vw| r.viewport_changed(sy, vh, vw));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_unlock_document(move |pw| r.unlock_active_tab(pw.to_string()));
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_copy_current_page(move || r.copy_current_page_text());
    }
    {
        let r = Rc::clone(&reader);
        let state_ex = Arc::clone(&state);
        let ui_weak_ex = ui.as_weak();
        ui.on_reader_export_pdf(move || {
            let Some(ui) = ui_weak_ex.upgrade() else {
                return;
            };
            let out_dir = state_ex.lock().unwrap().custom_output_dir.clone();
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
            r.export_active_tab(OutputFormat::Pdf, out_dir, pdf_opts, docx_opts);
        });
    }
    {
        let r = Rc::clone(&reader);
        let state_ex = Arc::clone(&state);
        let ui_weak_ex = ui.as_weak();
        ui.on_reader_export_docx(move || {
            let Some(ui) = ui_weak_ex.upgrade() else {
                return;
            };
            let out_dir = state_ex.lock().unwrap().custom_output_dir.clone();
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
            r.export_active_tab(OutputFormat::Docx, out_dir, pdf_opts, docx_opts);
        });
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_toast_open_output(move || r.open_last_toast_output());
    }
    {
        let r = Rc::clone(&reader);
        ui.on_reader_toast_reveal_output(move || r.reveal_last_toast_output());
    }

    // File Association Registration Callbacks (offloaded so OS tools never freeze the UI thread)
    {
        let ui_weak_fa = ui.as_weak();
        ui.on_register_file_assoc(move || {
            let weak_bg = ui_weak_fa.clone();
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
        let ui_weak_fa = ui.as_weak();
        ui.on_unregister_file_assoc(move || {
            let weak_bg = ui_weak_fa.clone();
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

    // Wire single-instance IPC handoff receiver onto the main event loop and drain any early arrivals.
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
        let enqueue_mac = enqueue_paths.clone();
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

    // Load any files passed via command line arguments (direct-to-reader for 1-5 CEB/CEBX files).
    if !initial_files.is_empty() {
        if should_open_in_reader(&initial_files, force_convert) {
            reader.open_paths(initial_files, None);
        } else {
            enqueue_paths(initial_files);
        }
    }

    ui.run()?;
    Ok(())
}

fn should_open_in_reader(paths: &[PathBuf], force_convert: bool) -> bool {
    !force_convert
        && !paths.is_empty()
        && paths.len() <= 5
        && paths
            .iter()
            .all(|p| p.is_file() && reader::is_supported_reader_ext(p))
}

fn pending_reader_opens() -> &'static Mutex<std::collections::VecDeque<Vec<PathBuf>>> {
    static Q: std::sync::OnceLock<Mutex<std::collections::VecDeque<Vec<PathBuf>>>> =
        std::sync::OnceLock::new();
    Q.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

fn enqueue_reader_open(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if let Ok(mut q) = pending_reader_opens().lock() {
        q.push_back(paths);
    }
}

fn drain_reader_opens() -> Vec<Vec<PathBuf>> {
    pending_reader_opens()
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}

fn sync_assoc_status(ui: &AppWindow, status: &file_assoc::AssocStatus) {
    ui.set_assoc_supported(status.supported);
    ui.set_assoc_registered(status.registered);
    ui.set_assoc_needs_update(status.needs_path_update);
    ui.set_assoc_detail(status.detail.clone().into());
}

fn persist_config(ui: &AppWindow, st: &AppState) {
    let cfg = config::AppConfig {
        theme_mode: st.theme_mode.clamp(0, 2),
        output_format_index: ui.get_output_format_index().clamp(0, 3),
        custom_output_dir: st.custom_output_dir.clone(),
        embed_stamps: ui.get_opt_embed_stamps(),
        embed_toc: ui.get_opt_embed_toc(),
        normalize_fonts: ui.get_opt_normalize_fonts(),
        verify_streams: ui.get_opt_verify_streams(),
        docx_page_breaks: ui.get_opt_docx_page_breaks(),
        worker_threads: Some(ui.get_worker_threads().max(1)),
        log_level: st.log_level.clamp(0, 3),
        single_instance: ui.get_opt_single_instance(),
        reader_sidebar_open: ui.get_reader_sidebar_open(),
    };
    let saved = cfg.save();
    ui.set_config_path_info(
        saved
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "当前目录不可写（未启用持久化）".to_string())
            .into(),
    );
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
        let st = state.lock().unwrap();
        ui.set_active_filter(st.active_filter);
        sync_ui(ui, &st);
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
                sync_ui(&ui, &st);
            }
        });
    });
}

fn sync_ui(ui: &AppWindow, st: &AppState) {
    let total = st.tasks.len() as i32;
    let running = st.tasks.iter().filter(|t| t.status == 1).count() as i32;
    let done = st.tasks.iter().filter(|t| t.status == 2).count() as i32;
    let pending = st.tasks.iter().filter(|t| t.status == 0).count() as i32;
    let failed = st.tasks.iter().filter(|t| t.status == 3).count() as i32;

    let has_password_tasks = st.tasks.iter().any(|t| {
        (t.status == 0 || t.status == 3)
            && t.info
                .as_ref()
                .and_then(|i| i.pdf.as_ref())
                .and_then(|p| p.encrypt_filter.as_deref())
                .is_some_and(|f| {
                    f == "SECURITY_CEB" || f == "Standard" || f == "CEBX_LOCAL_SECURITY"
                })
    });

    ui.set_count_all(total);
    ui.set_count_running(running);
    ui.set_count_done(done);
    ui.set_count_pending(pending);
    ui.set_count_failed(failed);
    ui.set_selected_task_id(st.selected_id);
    ui.set_has_password_tasks(has_password_tasks);

    let total_bytes: u64 = st.tasks.iter().map(|t| t.file_size).sum();
    let summary = if total == 0 {
        "请拖放或添加 .ceb / .cebx 文件开始转换".to_string()
    } else if running > 0 {
        format!(
            "正在转换 {}/{} 个文件 · 总大小 {}",
            done + running,
            total,
            format_size(total_bytes)
        )
    } else if done > 0 && done == total {
        let warn_count = st
            .tasks
            .iter()
            .filter(|t| t.status == 2 && !t.warning_text.is_empty())
            .count();
        if warn_count > 0 {
            format!(
                "全部 {} 个文件转换完成（{} 个无文本层，建议优先转 PDF） · 总大小 {}",
                done,
                warn_count,
                format_size(total_bytes)
            )
        } else {
            format!(
                "全部 {} 个文件转换完成 · 总大小 {}",
                done,
                format_size(total_bytes)
            )
        }
    } else if failed > 0 && done + failed == total {
        if done > 0 {
            format!(
                "转换结束：成功 {} 个，失败 {} 个 · 总大小 {}",
                done,
                failed,
                format_size(total_bytes)
            )
        } else {
            format!(
                "转换失败：{} 个文件均未成功 · 总大小 {}",
                failed,
                format_size(total_bytes)
            )
        }
    } else if failed > 0 && pending > 0 {
        format!(
            "已选 {} 个文件（成功 {}，失败 {}，待转换 {}） · 总大小 {}",
            total,
            done,
            failed,
            pending,
            format_size(total_bytes)
        )
    } else {
        format!(
            "已选 {} 个文件 · 总大小 {}",
            total,
            format_size(total_bytes)
        )
    };
    ui.set_bottom_summary(summary.into());

    let visible: Vec<TaskItem> = st
        .tasks
        .iter()
        .filter(|t| match st.active_filter {
            1 => t.status == 1,
            2 => t.status == 2,
            3 => t.status == 0,
            4 => t.status == 3,
            _ => true,
        })
        .map(record_to_ui_item)
        .collect();
    ui.set_visible_tasks(ModelRc::from(Rc::new(VecModel::from(visible))));

    // Update Document Passport & Seal Preview (Tab 1)
    if let Some(sel) = st.tasks.iter().find(|t| t.id == st.selected_id) {
        ui.set_detail_has_selection(true);
        ui.set_detail_file_name(sel.file_name.clone().into());
        ui.set_detail_file_path(sel.path.display().to_string().into());
        if let Some(ref info) = sel.info {
            let ver_text = match info.format {
                DocumentFormat::Ceb => {
                    format!("CEB {}.{:02}", info.version_major, info.version_minor)
                }
                DocumentFormat::Cebx => match info.cebx_subset.as_deref() {
                    Some(s) => format!("CEBX {}.{} ({})", info.version_major, info.version_minor, s),
                    None => format!("CEBX {}.{}", info.version_major, info.version_minor),
                },
            };
            ui.set_detail_ceb_version(ver_text.into());
            let cipher_label = match info.format {
                DocumentFormat::Cebx => "XDA / XML 原生版式".to_string(),
                DocumentFormat::Ceb => info
                    .stream_algorithm
                    .map(|a| a.name().to_string())
                    .unwrap_or_else(|| "无流加密".to_string()),
            };
            ui.set_detail_cipher(cipher_label.into());
            let protection_label = match info.format {
                DocumentFormat::Cebx => {
                    if info.is_drm {
                        "DRM 加密（不支持）"
                    } else if info
                        .pdf
                        .as_ref()
                        .and_then(|p| p.encrypt_filter.as_deref())
                        == Some("CEBX_LOCAL_SECURITY")
                    {
                        "口令保护 (CEBX LocalSecurity)"
                    } else {
                        "非 DRM 公开 CEBX"
                    }
                }
                DocumentFormat::Ceb => {
                    if info.is_drm {
                        "DRM 加密（不支持）"
                    } else {
                        match info.pdf.as_ref().and_then(|p| p.encrypt_filter.as_deref()) {
                            Some("SECURITY_CEB") => "口令保护 (SECURITY_CEB)",
                            Some("Standard") => "口令保护 (Standard)",
                            _ => "非 DRM 公开文档",
                        }
                    }
                }
            };
            ui.set_detail_protection(protection_label.into());
            if let Some(ref pdf) = info.pdf {
                ui.set_detail_pages(pdf.page_count as i32);
                ui.set_detail_streams(pdf.stream_count as i32);
                ui.set_detail_fonts(pdf.fonts.join(" · ").into());
            } else {
                ui.set_detail_pages(0);
                ui.set_detail_streams(0);
                ui.set_detail_fonts(SharedString::default());
            }

            if let Some(stamp) = info.stamps.first() {
                ui.set_detail_has_stamp(true);
                ui.set_detail_stamp_image(stamp_to_slint_image(stamp));
                let count_suffix = if info.stamps.len() > 1 {
                    format!("（共 {} 枚）", info.stamps.len())
                } else {
                    String::new()
                };
                let w_pt = (stamp.rect.right - stamp.rect.left).max(0.0);
                let h_pt = (stamp.rect.bottom - stamp.rect.top).max(0.0);
                ui.set_detail_stamp_meta(
                    format!(
                        "签章人：{}{} · 第 {} 页 · 位图 {}×{} · 物理尺寸 {:.0}×{:.0} pt · 坐标 ({:.0}, {:.0})–({:.0}, {:.0})",
                        stamp.signer.as_deref().unwrap_or("未标注"),
                        count_suffix,
                        stamp.page,
                        stamp.width,
                        stamp.height,
                        w_pt,
                        h_pt,
                        stamp.rect.left,
                        stamp.rect.top,
                        stamp.rect.right,
                        stamp.rect.bottom
                    )
                    .into(),
                );
            } else {
                ui.set_detail_has_stamp(false);
                ui.set_detail_stamp_meta(SharedString::default());
            }

            let mut toc_flat = Vec::new();
            flatten_toc_preview(&info.toc_tree, 0, &mut toc_flat);
            ui.set_detail_toc_items(ModelRc::from(Rc::new(VecModel::from(toc_flat))));
        } else {
            ui.set_detail_ceb_version("解析中...".into());
            ui.set_detail_cipher("-".into());
            ui.set_detail_protection("-".into());
            ui.set_detail_pages(0);
            ui.set_detail_fonts(SharedString::default());
            ui.set_detail_has_stamp(false);
            ui.set_detail_toc_items(ModelRc::default());
        }

        let outs: Vec<String> = sel
            .written_files
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        ui.set_detail_error_text(
            if sel.status == 3 {
                sel.status_detail.clone().into()
            } else {
                SharedString::default()
            },
        );
        ui.set_detail_warning_text(sel.warning_text.clone().into());
        ui.set_detail_outputs_text(outs.join("\n").into());
    } else {
        ui.set_detail_has_selection(false);
        ui.set_detail_has_stamp(false);
        ui.set_detail_error_text(SharedString::default());
        ui.set_detail_warning_text(SharedString::default());
        ui.set_detail_outputs_text(SharedString::default());
        ui.set_detail_toc_items(ModelRc::default());
    }
}

fn record_to_ui_item(t: &TaskRecord) -> TaskItem {
    let (pages, ver, cipher, is_drm, is_password_protected, stamp_cnt, signer, toc_cnt) = match &t.info {
        Some(info) => (
            info.pdf.as_ref().map(|p| p.page_count as i32).unwrap_or(0),
            match info.format {
                DocumentFormat::Ceb => {
                    format!("CEB {}.{:02}", info.version_major, info.version_minor)
                }
                DocumentFormat::Cebx => {
                    format!("CEBX {}.{}", info.version_major, info.version_minor)
                }
            },
            match info.format {
                DocumentFormat::Cebx => "XML/XDA".to_string(),
                DocumentFormat::Ceb => info
                    .stream_algorithm
                    .map(|a| a.name().to_string())
                    .unwrap_or_default(),
            },
            info.is_drm,
            info.pdf
                .as_ref()
                .and_then(|p| p.encrypt_filter.as_deref())
                .is_some_and(|f| {
                    f == "SECURITY_CEB" || f == "Standard" || f == "CEBX_LOCAL_SECURITY"
                }),
            info.stamps.len() as i32,
            info.stamps
                .first()
                .and_then(|s| s.signer.clone())
                .unwrap_or_default(),
            info.toc_entries.len() as i32,
        ),
        None => (0, String::new(), String::new(), false, false, 0, String::new(), 0),
    };

    let primary_out = t
        .written_files
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let short_label = |p: &Path| match p.extension().and_then(|e| e.to_str()) {
        Some("docx") => "Word",
        Some("pdf") => "PDF",
        Some("md") => "MD",
        _ => "打开",
    };
    let has_second_output = t.written_files.len() >= 2;
    let (open_label, second_open_label) = if has_second_output {
        (
            short_label(&t.written_files[0]),
            short_label(&t.written_files[1]),
        )
    } else {
        let lbl = match t
            .written_files
            .first()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
        {
            Some("docx") => "打开 Word",
            Some("pdf") => "打开 PDF",
            Some("md") => "打开 MD",
            _ => "打开文件",
        };
        (lbl, "")
    };

    let input_badge = match &t.info {
        Some(info) if info.format == DocumentFormat::Cebx => "CEBX",
        _ if t
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cebx")) =>
        {
            "CEBX"
        }
        _ => "CEB",
    };

    TaskItem {
        id: t.id,
        file_name: t.file_name.clone().into(),
        file_path: t.path.display().to_string().into(),
        size_text: format_size(t.file_size).into(),
        page_count: pages,
        ceb_version: ver.into(),
        cipher_name: cipher.into(),
        is_drm,
        is_password_protected,
        stamp_count: stamp_cnt,
        stamp_signer: signer.into(),
        toc_count: toc_cnt,
        status: t.status,
        progress: t.progress,
        status_detail: t.status_detail.clone().into(),
        has_warning: !t.warning_text.is_empty(),
        warning_text: t.warning_text.clone().into(),
        elapsed_text: t.elapsed_text.clone().into(),
        input_badge: input_badge.into(),
        output_badge: t.output_badge.clone().into(),
        primary_output_path: primary_out.into(),
        open_button_label: open_label.into(),
        has_second_output,
        second_open_button_label: second_open_label.into(),
    }
}

fn stamp_to_slint_image(stamp: &SealStamp) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(stamp.width, stamp.height);
    let dst = buf.make_mut_bytes();
    let n = dst.len().min(stamp.rgba.len());
    dst[..n].copy_from_slice(&stamp.rgba[..n]);
    Image::from_rgba8(buf)
}

fn flatten_toc_preview(nodes: &[TocNode], depth: i32, out: &mut Vec<TocPreviewItem>) {
    for node in nodes {
        out.push(TocPreviewItem {
            indent: depth.min(4),
            title: node.entry.title.clone().into(),
            page: node.entry.page as i32,
        });
        flatten_toc_preview(&node.children, depth + 1, out);
    }
}

fn collect_ceb_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_ceb_dir(&p, out);
            } else if p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx"))
            {
                out.push(p);
            }
        }
    }
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

fn default_browse_dir() -> PathBuf {
    for var in ["HOME", "USERPROFILE"] {
        if let Some(h) = std::env::var_os(var).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(h);
            if p.is_dir() {
                return p;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn resolve_shortcut_dir(key: &str) -> PathBuf {
    let home = default_browse_dir();
    match key {
        "~home" => home,
        "~desktop" => {
            for name in ["Desktop", "桌面"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        "~downloads" => {
            for name in ["Downloads", "下载"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        "~documents" => {
            for name in ["Documents", "文档"] {
                let p = home.join(name);
                if p.is_dir() {
                    return p;
                }
            }
            home
        }
        other => PathBuf::from(other),
    }
}

fn open_builtin_file_browser(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    mode: i32,
    title: &str,
) {
    let mut st = state.lock().unwrap();
    st.browser.mode = mode;
    st.browser.selected.clear();
    if !st.browser.current_dir.is_dir() {
        st.browser.current_dir = default_browse_dir();
    }
    ui.set_file_browser_mode(mode);
    ui.set_file_browser_title(title.into());
    reload_builtin_browser(ui, &mut st);
    ui.set_file_browser_open(true);
}

fn reload_builtin_browser(ui: &AppWindow, st: &mut AppState) {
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
            } else if p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx"))
            {
                files.push(RawBrowserEntry {
                    name,
                    path: p,
                    is_dir: false,
                    size_text: format_size(meta.len()),
                });
            }
        }
    }

    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    let ceb_count = files.len();
    let mut entries = dirs;
    if mode == 0 {
        entries.append(&mut files);
    }
    st.browser.entries = entries;

    ui.set_file_browser_dir_ceb_count(
        if mode != 0 && ceb_count > 0 {
            format!("含 {ceb_count} 个 CEB/CEBX 文件").into()
        } else {
            SharedString::default()
        },
    );
    sync_builtin_browser_ui(ui, &st.browser);
}

fn sync_builtin_browser_ui(ui: &AppWindow, browser: &FileBrowserState) {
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

fn format_elapsed(ms: u128) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{}ms", ms)
    }
}
