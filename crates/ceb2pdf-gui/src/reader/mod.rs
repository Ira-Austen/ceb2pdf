//! Multi-tab CEB / CEBX reader state manager, viewport virtualization, incremental model sync,
//! LRU image caching, clipboard plain-text copy, and background export delegation.

pub mod document;
pub mod export;
pub mod font_resolver;
pub mod render_worker;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ceb2pdf_core::docx::DocxOptions;
use ceb2pdf_core::pdf::PdfOptions;
use ceb2pdf_core::stamp::SealStamp;
use ceb2pdf_core::toc::TocNode;
use ceb2pdf_core::{DocumentFormat, OutputFormat};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};

use crate::{AppWindow, ReaderPageSlot, ReaderSealItem, ReaderTabItem, ReaderThumbItem, TocPreviewItem};

use self::document::{LoadedDocument, OpenOutcome, RenderedPixmap, open_document};
use self::render_worker::{
    HIGH_RES_BUDGET_BYTES, LruPixmapCache, PageRenderKey, RenderEvent, RenderJob,
    RenderWorkerPool, THUMB_BUDGET_BYTES, ThumbRenderKey,
};

pub const MAX_READER_TABS: usize = 16;
pub const PAGE_GAP_PX: f32 = 16.0;
pub const CANVAS_PAD_Y_PX: f32 = 20.0;
pub const CANVAS_PAD_X_PX: f32 = 24.0;
const PREFETCH_RADIUS: usize = 2;
const RETAIN_SLOT_RADIUS: usize = 4;
const THUMB_MAX_WIDTH_PX: f32 = 148.0;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 3.0;

#[derive(Clone)]
pub struct ReaderTab {
    pub id: i32,
    pub path: PathBuf,
    pub file_name: String,
    pub format_badge: String,
    pub doc: Option<Arc<LoadedDocument>>,
    /// `0=loading, 1=ready, 2=password_required, 3=drm, 4=error`
    pub status: i32,
    pub error_text: String,
    pub version_text: String,
    pub cipher_text: String,
    pub fonts_text: String,
    pub current_page: usize, // 1-based
    pub zoom: f32,           // 0.5..=3.0 (1.0 == 96 DPI approx 1.333 px/pt)
    /// `0=FitWidth, 1=FitPage, 2=Custom`
    pub fit_mode: i32,
    pub rotation_deg: u16,
    /// `0=PaperWhite, 1=WarmSepia, 2=DarkInvert`
    pub eye_care_mode: u8,
    pub scroll_y: f32,
    pub sidebar_tab: i32, // 0=Thumbs, 1=Toc, 2=Seals
    /// Unlocked password held strictly in memory (redacted in `Debug`, never logged or persisted).
    pub unlocked_password: Option<String>,
    pub gen_token: Arc<AtomicU64>,
    pub open_seq: u64,
}

impl std::fmt::Debug for ReaderTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderTab")
            .field("id", &self.id)
            .field("path", &self.path)
            .field("status", &self.status)
            .field("current_page", &self.current_page)
            .field("zoom", &self.zoom)
            .field("fit_mode", &self.fit_mode)
            .field("rotation_deg", &self.rotation_deg)
            .field("eye_care_mode", &self.eye_care_mode)
            .field("open_seq", &self.open_seq)
            .field(
                "unlocked_password",
                &self.unlocked_password.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl ReaderTab {
    fn new(id: i32, path: PathBuf) -> Self {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let format_badge = if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cebx"))
        {
            "CEBX".to_string()
        } else {
            "CEB".to_string()
        };
        Self {
            id,
            path,
            file_name,
            format_badge,
            doc: None,
            status: 0,
            error_text: String::new(),
            version_text: String::new(),
            cipher_text: String::new(),
            fonts_text: String::new(),
            current_page: 1,
            zoom: 1.0,
            fit_mode: 0,
            rotation_deg: 0,
            eye_care_mode: 0,
            scroll_y: 0.0,
            sidebar_tab: 0,
            unlocked_password: None,
            gen_token: Arc::new(AtomicU64::new(1)),
            open_seq: 0,
        }
    }

    fn base_scale(&self) -> f32 {
        (96.0 / 72.0) * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }

    fn page_display_size(&self, page_idx: usize) -> (f32, f32) {
        let Some(ref doc) = self.doc else {
            return (794.0, 1123.0);
        };
        let (pw, ph) = doc.page_size_rotated(page_idx, self.rotation_deg);
        let s = self.base_scale();
        ((pw * s).max(120.0), (ph * s).max(120.0))
    }

    fn page_y_offset(&self, target_idx: usize) -> f32 {
        let mut y = CANVAS_PAD_Y_PX;
        for i in 0..target_idx {
            let (_w, h) = self.page_display_size(i);
            y += h + PAGE_GAP_PX;
        }
        y
    }

    fn total_content_height(&self) -> f32 {
        let Some(ref doc) = self.doc else {
            return 0.0;
        };
        let count = doc.page_count();
        if count == 0 {
            return 0.0;
        }
        let mut h = CANVAS_PAD_Y_PX * 2.0;
        for i in 0..count {
            h += self.page_display_size(i).1;
            if i + 1 < count {
                h += PAGE_GAP_PX;
            }
        }
        h
    }

    fn visible_page_range(&self, viewport_y: f32, viewport_h: f32) -> (usize, usize, usize) {
        let Some(ref doc) = self.doc else {
            return (0, 0, 0);
        };
        let total = doc.page_count();
        if total == 0 {
            return (0, 0, 0);
        }
        let view_top = viewport_y.max(0.0);
        let vh = viewport_h.max(200.0);
        let view_bot = view_top + vh;
        let view_mid = view_top + vh * 0.45;
        let max_scroll = (self.total_content_height() - vh).max(0.0);

        let mut first_vis = total.saturating_sub(1);
        let mut last_vis = 0usize;
        let mut center_page = 0usize;
        let mut found_first = false;
        let mut best_dist = f32::MAX;

        let mut y = CANVAS_PAD_Y_PX;
        for i in 0..total {
            let (_w, h) = self.page_display_size(i);
            let p_top = y;
            let p_bot = y + h;
            if p_bot >= view_top && p_top <= view_bot {
                if !found_first {
                    first_vis = i;
                    found_first = true;
                }
                last_vis = i;
            }
            let dist = ((p_top + p_bot) * 0.5 - view_mid).abs();
            if dist < best_dist {
                best_dist = dist;
                center_page = i;
            }
            y = p_bot + PAGE_GAP_PX;
        }

        if !found_first {
            first_vis = center_page;
            last_vis = center_page;
        }
        // When clamped at the very bottom of the document, prefer the last page if visible.
        if max_scroll > 0.0 && view_top >= max_scroll - 2.0 {
            center_page = total.saturating_sub(1);
        }
        (first_vis, last_vis, center_page)
    }
}

pub struct ReaderState {
    pub next_tab_id: i32,
    pub tabs: Vec<ReaderTab>,
    pub active_tab_id: i32,
    pub sidebar_open: bool,
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub dpi_scale: f32,
    pub scroll_request_seq: i32,
    pub toast_seq: u64,
    pub last_toast_path: Option<PathBuf>,
    pub page_cache: LruPixmapCache<PageRenderKey>,
    pub thumb_cache: LruPixmapCache<ThumbRenderKey>,
    /// Active page pixmaps strictly bounded to `[retain_start, retain_end]`.
    active_displayed_images: Vec<Option<Arc<RenderedPixmap>>>,
    /// Active thumbnail pixmaps (cleared on tab switch/mode change).
    active_thumb_images: Vec<Option<Arc<RenderedPixmap>>>,
    active_displayed_doc_id: i32,
    active_displayed_scale_q: u32,
    /// Last retain window pushed to Slint: `(doc_id, retain_start, retain_end)`.
    last_retain_window: Option<(i32, usize, usize)>,
    /// Failed high-res page keys so UI displays an error state instead of re-queueing forever.
    failed_pages: HashSet<PageRenderKey>,
}

impl ReaderState {
    pub fn new(sidebar_open: bool) -> Self {
        Self {
            next_tab_id: 1,
            tabs: Vec::new(),
            active_tab_id: -1,
            sidebar_open,
            viewport_w: if sidebar_open { 796.0 } else { 1040.0 },
            viewport_h: 620.0,
            dpi_scale: 1.0,
            scroll_request_seq: 0,
            toast_seq: 0,
            last_toast_path: None,
            page_cache: LruPixmapCache::new(HIGH_RES_BUDGET_BYTES),
            thumb_cache: LruPixmapCache::new(THUMB_BUDGET_BYTES),
            active_displayed_images: Vec::new(),
            active_thumb_images: Vec::new(),
            active_displayed_doc_id: -1,
            active_displayed_scale_q: 0,
            last_retain_window: None,
            failed_pages: HashSet::new(),
        }
    }

    pub fn active_tab(&self) -> Option<&ReaderTab> {
        self.tabs.iter().find(|t| t.id == self.active_tab_id)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut ReaderTab> {
        let id = self.active_tab_id;
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn open_count(&self) -> i32 {
        self.tabs.len() as i32
    }

    fn clear_active_display(&mut self) {
        self.active_displayed_images.clear();
        self.active_thumb_images.clear();
        self.active_displayed_doc_id = -1;
        self.active_displayed_scale_q = 0;
        self.last_retain_window = None;
    }

    fn current_retain_window(&self) -> Option<(i32, usize, usize)> {
        let tab = self.active_tab()?;
        let doc = tab.doc.as_ref()?;
        let count = doc.page_count();
        if count == 0 {
            return None;
        }
        let (first_vis, last_vis, _) = tab.visible_page_range(tab.scroll_y, self.viewport_h);
        let rs = first_vis.saturating_sub(RETAIN_SLOT_RADIUS);
        let re = (last_vis + RETAIN_SLOT_RADIUS).min(count.saturating_sub(1));
        Some((tab.id, rs, re))
    }
}

/// Persistent UI-thread Slint models allowing O(1) per-page row updates with zero full-list pixel copies.
struct ReaderUiModels {
    pages: Rc<VecModel<ReaderPageSlot>>,
    thumbs: Rc<VecModel<ReaderThumbItem>>,
}

impl ReaderUiModels {
    fn new(ui: &AppWindow) -> Self {
        let pages = Rc::new(VecModel::default());
        let thumbs = Rc::new(VecModel::default());
        ui.set_reader_pages(ModelRc::from(Rc::clone(&pages)));
        ui.set_reader_thumbs(ModelRc::from(Rc::clone(&thumbs)));
        Self { pages, thumbs }
    }

    fn clear(&self) {
        self.pages.set_vec(Vec::new());
        self.thumbs.set_vec(Vec::new());
    }

    fn update_page_row(&self, idx: usize, slot: ReaderPageSlot) {
        if idx < self.pages.row_count() {
            self.pages.set_row_data(idx, slot);
        }
    }

    fn update_thumb_row(&self, idx: usize, item: ReaderThumbItem) {
        if idx < self.thumbs.row_count() {
            self.thumbs.set_row_data(idx, item);
        }
    }
}

pub struct ReaderManager {
    pub state: Arc<Mutex<ReaderState>>,
    pool: Arc<RenderWorkerPool>,
    ui_weak: slint::Weak<AppWindow>,
    models: ReaderUiModels,
    in_flight_exports: Arc<Mutex<HashSet<(PathBuf, u8)>>>,
    zoom_timer: Rc<Timer>,
    toast_timer: Rc<Timer>,
}

// `ReaderUiModels` is strictly accessed on the Slint UI thread inside `invoke_from_event_loop`.
thread_local! {
    static UI_MODELS: std::cell::RefCell<Option<(Rc<VecModel<ReaderPageSlot>>, Rc<VecModel<ReaderThumbItem>>)>> =
        const { std::cell::RefCell::new(None) };
}

fn with_ui_models(f: impl FnOnce(&Rc<VecModel<ReaderPageSlot>>, &Rc<VecModel<ReaderThumbItem>>)) {
    UI_MODELS.with(|cell| {
        if let Some((ref pages, ref thumbs)) = *cell.borrow() {
            f(pages, thumbs);
        }
    });
}

impl ReaderManager {
    pub fn new(ui: &AppWindow, initial_sidebar_open: bool) -> Rc<Self> {
        let mut initial_state = ReaderState::new(initial_sidebar_open);
        initial_state.dpi_scale = ui.window().scale_factor().clamp(1.0, 2.0);
        let state = Arc::new(Mutex::new(initial_state));
        let ui_weak = ui.as_weak();
        let models = ReaderUiModels::new(ui);
        UI_MODELS.with(|cell| {
            *cell.borrow_mut() = Some((Rc::clone(&models.pages), Rc::clone(&models.thumbs)));
        });

        let state_ev = Arc::clone(&state);
        let weak_ev = ui_weak.clone();
        let pool = Arc::new(RenderWorkerPool::spawn(2, move |event| {
            let st_cb = Arc::clone(&state_ev);
            let weak_cb = weak_ev.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(_ui) = weak_cb.upgrade() else {
                    return;
                };
                let mut st = st_cb.lock().unwrap();
                match event {
                    RenderEvent::PageReady { key, pixmap } => {
                        // Never re-insert closed tabs into the LRU cache.
                        if !st.tabs.iter().any(|t| t.id == key.doc_id) {
                            return;
                        }
                        st.failed_pages.remove(&key);
                        st.page_cache.insert(key, Arc::clone(&pixmap));

                        let matches_active = st.active_displayed_doc_id == key.doc_id
                            && st.active_tab().is_some_and(|t| {
                                let cur_scale_q =
                                    PageRenderKey::quantize_scale(t.base_scale() * st.dpi_scale);
                                t.id == key.doc_id
                                    && t.rotation_deg % 360 == key.rotation_deg
                                    && t.eye_care_mode == key.eye_care_mode
                                    && cur_scale_q == key.scale_q
                            });
                        let in_retain = st
                            .current_retain_window()
                            .is_some_and(|(d, rs, re)| {
                                d == key.doc_id && key.page_idx >= rs && key.page_idx <= re
                            });
                        if matches_active
                            && in_retain
                            && key.page_idx < st.active_displayed_images.len()
                        {
                            st.active_displayed_images[key.page_idx] = Some(Arc::clone(&pixmap));
                            if let Some(tab) = st.active_tab() {
                                let (dw, dh) = tab.page_display_size(key.page_idx);
                                let img = pixmap_to_slint_image(&pixmap);
                                with_ui_models(|pages, _| {
                                    if key.page_idx < pages.row_count() {
                                        pages.set_row_data(
                                            key.page_idx,
                                            ReaderPageSlot {
                                                page_number: (key.page_idx + 1) as i32,
                                                display_width: dw,
                                                display_height: dh,
                                                has_image: true,
                                                page_image: img,
                                                is_rendering: false,
                                                render_failed: false,
                                            },
                                        );
                                    }
                                });
                            }
                        }
                    }
                    RenderEvent::ThumbReady { key, pixmap } => {
                        if !st.tabs.iter().any(|t| t.id == key.doc_id) {
                            return;
                        }
                        st.thumb_cache.insert(key, Arc::clone(&pixmap));
                        let is_active = st.active_displayed_doc_id == key.doc_id
                            && st.active_tab().is_some_and(|t| {
                                t.id == key.doc_id
                                    && t.rotation_deg % 360 == key.rotation_deg
                                    && t.eye_care_mode == key.eye_care_mode
                            });
                        if is_active && key.page_idx < st.active_thumb_images.len() {
                            st.active_thumb_images[key.page_idx] = Some(Arc::clone(&pixmap));
                            let img = pixmap_to_slint_image(&pixmap);
                            with_ui_models(|_, thumbs| {
                                if key.page_idx < thumbs.row_count() {
                                    thumbs.set_row_data(
                                        key.page_idx,
                                        ReaderThumbItem {
                                            page_number: (key.page_idx + 1) as i32,
                                            has_image: true,
                                            thumb_image: img,
                                        },
                                    );
                                }
                            });
                        }
                    }
                    RenderEvent::Failed { key, error } => {
                        log_warn!(
                            "reader",
                            "render failed doc_id={} page={} err={}",
                            key.doc_id,
                            key.page_idx + 1,
                            error
                        );
                        if !st.tabs.iter().any(|t| t.id == key.doc_id) {
                            return;
                        }
                        st.failed_pages.insert(key);
                        let is_active = st.active_displayed_doc_id == key.doc_id
                            && st.active_tab().is_some_and(|t| {
                                let cur_scale_q =
                                    PageRenderKey::quantize_scale(t.base_scale() * st.dpi_scale);
                                t.id == key.doc_id
                                    && t.rotation_deg % 360 == key.rotation_deg
                                    && t.eye_care_mode == key.eye_care_mode
                                    && cur_scale_q == key.scale_q
                            });
                        if is_active {
                            if let Some(tab) = st.active_tab() {
                                let (dw, dh) = tab.page_display_size(key.page_idx);
                                with_ui_models(|pages, _| {
                                    if key.page_idx < pages.row_count() {
                                        pages.set_row_data(
                                            key.page_idx,
                                            ReaderPageSlot {
                                                page_number: (key.page_idx + 1) as i32,
                                                display_width: dw,
                                                display_height: dh,
                                                has_image: false,
                                                page_image: Image::default(),
                                                is_rendering: false,
                                                render_failed: true,
                                            },
                                        );
                                    }
                                });
                            }
                        }
                    }
                }
            });
        }));

        ui.set_reader_sidebar_open(initial_sidebar_open);

        Rc::new(Self {
            state,
            pool,
            ui_weak,
            models,
            in_flight_exports: Arc::new(Mutex::new(HashSet::new())),
            zoom_timer: Rc::new(Timer::default()),
            toast_timer: Rc::new(Timer::default()),
        })
    }

    pub fn open_paths(self: &Rc<Self>, paths: Vec<PathBuf>, initial_password: Option<String>) {
        let mut to_load: Vec<(i32, PathBuf, Option<String>, u64)> = Vec::new();
        let mut activated_existing_scroll: Option<f32> = None;
        let mut opened_any = false;
        let mut limit_hit = false;

        {
            let mut st = self.state.lock().unwrap();
            for path in paths {
                if !is_supported_reader_ext(&path) {
                    continue;
                }
                if let Some(existing) = st.tabs.iter().find(|t| t.path == path) {
                    let id = existing.id;
                    let scroll = existing.scroll_y;
                    st.active_tab_id = id;
                    st.last_retain_window = None;
                    activated_existing_scroll = Some(scroll);
                    opened_any = true;
                    continue;
                }
                if st.tabs.len() >= MAX_READER_TABS {
                    limit_hit = true;
                    break;
                }
                let id = st.next_tab_id;
                st.next_tab_id += 1;
                let mut tab = ReaderTab::new(id, path.clone());
                let pwd = initial_password.clone().filter(|s| !s.is_empty());
                tab.open_seq = 1;
                tab.unlocked_password = pwd.clone();
                let open_seq = tab.open_seq;
                st.tabs.push(tab);
                st.active_tab_id = id;
                activated_existing_scroll = None;
                opened_any = true;
                to_load.push((id, path, pwd, open_seq));
            }

            if opened_any {
                if let Some(ui) = self.ui_weak.upgrade() {
                    ui.set_app_mode(1);
                    sync_all_reader_ui(&ui, &mut st, &self.models, activated_existing_scroll);
                    if activated_existing_scroll.is_some() {
                        schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
                    }
                }
            }
        }

        for (tab_id, path, pwd, open_seq) in to_load {
            self.spawn_open_tab(tab_id, path, pwd, open_seq);
        }

        if limit_hit {
            self.show_toast(
                &format!("最多同时打开 {} 个阅读标签，请先关闭部分标签", MAX_READER_TABS),
                None,
            );
        }
    }

    fn spawn_open_tab(
        self: &Rc<Self>,
        tab_id: i32,
        path: PathBuf,
        password: Option<String>,
        open_seq: u64,
    ) {
        let state_bg = Arc::clone(&self.state);
        let weak_ui = self.ui_weak.clone();
        let pool_bg = Arc::clone(&self.pool);
        let has_pw = password.as_deref().is_some_and(|s| !s.is_empty());

        log_info!(
            "reader",
            "opening tab_id={} seq={} path={} has_password={}",
            tab_id,
            open_seq,
            path.display(),
            has_pw
        );

        thread::spawn(move || {
            let opts = PdfOptions {
                normalize_fonts: true,
                verify_streams: false,
                embed_stamps: true,
                embed_toc: true,
                password: password.clone(),
            };
            let result = open_document(&path, &opts);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak_ui.upgrade() else {
                    return;
                };
                let mut st = state_bg.lock().unwrap();
                let (vw, vh) = (st.viewport_w, st.viewport_h);
                let Some(tab) = st.tabs.iter_mut().find(|t| t.id == tab_id) else {
                    return;
                };
                // Ignore completions from superseded open/unlock attempts.
                if tab.open_seq != open_seq {
                    return;
                }

                match result {
                    Ok(OpenOutcome::Loaded(doc)) => {
                        let ver = match doc.info.format {
                            DocumentFormat::Ceb => {
                                format!("CEB {}.{:02}", doc.info.version_major, doc.info.version_minor)
                            }
                            DocumentFormat::Cebx => match doc.info.cebx_subset.as_deref() {
                                Some(s) => format!(
                                    "CEBX {}.{} ({})",
                                    doc.info.version_major, doc.info.version_minor, s
                                ),
                                None => format!(
                                    "CEBX {}.{}",
                                    doc.info.version_major, doc.info.version_minor
                                ),
                            },
                        };
                        let cipher = match doc.info.format {
                            DocumentFormat::Cebx => "XDA/XML".to_string(),
                            DocumentFormat::Ceb => doc
                                .info
                                .stream_algorithm
                                .map(|a| a.name().to_string())
                                .unwrap_or_else(|| "无流加密".to_string()),
                        };
                        let fonts = doc
                            .info
                            .pdf
                            .as_ref()
                            .map(|p| p.fonts.join(" · "))
                            .unwrap_or_default();

                        tab.format_badge = match doc.info.format {
                            DocumentFormat::Ceb => "CEB".to_string(),
                            DocumentFormat::Cebx => "CEBX".to_string(),
                        };
                        tab.version_text = ver;
                        tab.cipher_text = cipher;
                        tab.fonts_text = fonts;
                        tab.status = 1;
                        tab.error_text.clear();
                        // Only retain password if the document actually used password encryption.
                        tab.unlocked_password = if doc.was_password_protected {
                            password
                        } else {
                            None
                        };
                        tab.current_page = 1;
                        tab.scroll_y = 0.0;
                        tab.doc = Some(doc);
                        tab.zoom = compute_fit_zoom(tab, vw, vh, 0);
                        tab.fit_mode = 0;
                        log_info!(
                            "reader",
                            "tab_id={} loaded pages={} stamps={} toc={}",
                            tab_id,
                            tab.doc.as_ref().map(|d| d.page_count()).unwrap_or(0),
                            tab.doc.as_ref().map(|d| d.stamps.len()).unwrap_or(0),
                            tab.doc.as_ref().map(|d| d.info.toc_entries.len()).unwrap_or(0)
                        );
                    }
                    Ok(OpenOutcome::PasswordRequired { error_hint }) => {
                        tab.status = 2;
                        tab.error_text = error_hint.unwrap_or_default();
                        tab.unlocked_password = None;
                        log_info!("reader", "tab_id={} requires password", tab_id);
                    }
                    Ok(OpenOutcome::UnsupportedDrm) => {
                        tab.status = 3;
                        tab.unlocked_password = None;
                        tab.error_text = "该文档受 DRM 权限保护（Section 10 / Apabi Rights），不支持预览与转换。".to_string();
                        log_warn!("reader", "tab_id={} unsupported DRM document", tab_id);
                    }
                    Err(e) => {
                        tab.status = 4;
                        tab.unlocked_password = None;
                        tab.error_text = format!("{:#}", e);
                        log_error!("reader", "tab_id={} open failed: {}", tab_id, tab.error_text);
                    }
                }

                let scroll_to = if st.active_tab_id == tab_id {
                    Some(0.0)
                } else {
                    None
                };
                with_ui_models(|pages, thumbs| {
                    let models = ReaderUiModels {
                        pages: Rc::clone(pages),
                        thumbs: Rc::clone(thumbs),
                    };
                    sync_all_reader_ui(&ui, &mut st, &models, scroll_to);
                    if st.active_tab_id == tab_id {
                        schedule_renders_locked(&ui, &mut st, &models, &pool_bg, true);
                    }
                });
            });
        });
    }

    pub fn switch_tab(self: &Rc<Self>, tab_id: i32) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        if !st.tabs.iter().any(|t| t.id == tab_id) {
            return;
        }
        st.active_tab_id = tab_id;
        st.last_retain_window = None;
        let scroll_y = st.active_tab().map(|t| t.scroll_y).unwrap_or(0.0);
        sync_all_reader_ui(&ui, &mut st, &self.models, Some(scroll_y));
        schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
    }

    pub fn close_tab(self: &Rc<Self>, tab_id: i32) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        self.pool.clear_for_doc(tab_id);
        let mut st = self.state.lock().unwrap();
        if let Some(pos) = st.tabs.iter().position(|t| t.id == tab_id) {
            let tab = st.tabs.remove(pos);
            tab.gen_token.fetch_add(1, Ordering::Relaxed);
            st.page_cache.remove_matching(|k| k.doc_id == tab_id);
            st.thumb_cache.remove_matching(|k| k.doc_id == tab_id);
            st.failed_pages.retain(|k| k.doc_id != tab_id);
            if st.active_tab_id == tab_id {
                st.active_tab_id = st
                    .tabs
                    .get(pos)
                    .or_else(|| pos.checked_sub(1).and_then(|i| st.tabs.get(i)))
                    .map(|t| t.id)
                    .unwrap_or(-1);
                st.clear_active_display();
            }
        }
        let scroll_y = st.active_tab().map(|t| t.scroll_y);
        sync_all_reader_ui(&ui, &mut st, &self.models, scroll_y);
        if st.tabs.is_empty() {
            ui.set_app_mode(0);
        } else {
            schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
        }
    }

    pub fn unlock_active_tab(self: &Rc<Self>, password: String) {
        let (tab_id, path, open_seq) = {
            let mut st = self.state.lock().unwrap();
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            if tab.status != 2 {
                return;
            }
            if password.trim().is_empty() {
                tab.error_text = "请输入打开口令".to_string();
                if let Some(ui) = self.ui_weak.upgrade() {
                    ui.set_reader_doc_error(tab.error_text.clone().into());
                }
                return;
            }
            tab.open_seq = tab.open_seq.wrapping_add(1);
            tab.status = 0;
            tab.error_text.clear();
            let res = (tab.id, tab.path.clone(), tab.open_seq);
            if let Some(ui) = self.ui_weak.upgrade() {
                sync_all_reader_ui(&ui, &mut st, &self.models, None);
            }
            res
        };
        self.spawn_open_tab(tab_id, path, Some(password), open_seq);
    }

    pub fn viewport_changed(self: &Rc<Self>, scroll_y: f32, viewport_h: f32, viewport_w: f32) {
        // Ignore zero / non-finite geometry reported while the window is minimized or hidden.
        if !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || !scroll_y.is_finite()
            || viewport_w < 1.0
            || viewport_h < 1.0
        {
            return;
        }
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let next_dpi = ui.window().scale_factor().clamp(1.0, 2.0);
        let dpi_changed = (st.dpi_scale - next_dpi).abs() > 0.05;
        st.dpi_scale = next_dpi;
        let size_changed = (st.viewport_w - viewport_w).abs() > 2.0
            || (st.viewport_h - viewport_h).abs() > 2.0;
        st.viewport_w = viewport_w.max(200.0);
        st.viewport_h = viewport_h.max(200.0);

        let (vw, vh) = (st.viewport_w, st.viewport_h);
        let mut zoom_changed = dpi_changed;
        let (is_ready, new_page_opt, zoom_pct_opt) = {
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            tab.scroll_y = scroll_y.max(0.0);

            if size_changed && tab.status == 1 && (tab.fit_mode == 0 || tab.fit_mode == 1) {
                let new_zoom = compute_fit_zoom(tab, vw, vh, tab.fit_mode);
                if (new_zoom - tab.zoom).abs() > 0.015 {
                    tab.zoom = new_zoom;
                    tab.gen_token.fetch_add(1, Ordering::Relaxed);
                    zoom_changed = true;
                }
            }

            if tab.status == 1 {
                let (_first, _last, center) = tab.visible_page_range(tab.scroll_y, vh);
                let new_page = center + 1;
                let page_changed = if new_page != tab.current_page {
                    tab.current_page = new_page;
                    Some(new_page)
                } else {
                    None
                };
                let z_pct = if zoom_changed {
                    Some((tab.zoom * 100.0).round() as i32)
                } else {
                    None
                };
                (true, page_changed, z_pct)
            } else {
                (false, None, None)
            }
        };

        if is_ready {
            if let Some(new_page) = new_page_opt {
                ui.set_reader_current_page(new_page as i32);
            }
            if let Some(pct) = zoom_pct_opt {
                ui.set_reader_zoom_percent(pct);
                st.last_retain_window = None;
                rebuild_active_pages_model(&ui, &mut st, &self.models);
                self.schedule_zoom_debounce();
            } else {
                schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, false);
            }
        }
    }

    pub fn goto_page(self: &Rc<Self>, page_1based: i32) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let (vw, vh) = (st.viewport_w, st.viewport_h);
        let (target, target_y, target_x) = {
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            let Some(ref doc) = tab.doc else {
                return;
            };
            let max_page = doc.page_count().max(1);
            let target = page_1based.clamp(1, max_page as i32) as usize;
            let max_scroll = (tab.total_content_height() - vh).max(0.0);
            let target_y = (tab.page_y_offset(target - 1) - 12.0).clamp(0.0, max_scroll);
            tab.current_page = target;
            tab.scroll_y = target_y;
            let tx = tab_centered_scroll_x(tab, vw);
            (target, target_y, tx)
        };
        ui.set_reader_current_page(target as i32);
        st.scroll_request_seq = st.scroll_request_seq.wrapping_add(1);
        let seq = st.scroll_request_seq;
        ui.set_reader_scroll_target_x(target_x);
        ui.set_reader_scroll_target_y(target_y);
        ui.set_reader_scroll_request_seq(seq);
        schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, false);
    }

    pub fn set_zoom(self: &Rc<Self>, zoom: f32, fit_mode: i32) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let (vw, vh) = (st.viewport_w, st.viewport_h);
        let (target_y, target_x) = {
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            let old_page = tab.current_page.saturating_sub(1);
            let new_zoom = if fit_mode == 0 || fit_mode == 1 {
                compute_fit_zoom(tab, vw, vh, fit_mode)
            } else {
                zoom.clamp(MIN_ZOOM, MAX_ZOOM)
            };
            tab.zoom = new_zoom;
            tab.fit_mode = fit_mode;
            tab.gen_token.fetch_add(1, Ordering::Relaxed);
            let max_scroll = (tab.total_content_height() - vh).max(0.0);
            let ny = (tab.page_y_offset(old_page) - 12.0).clamp(0.0, max_scroll);
            tab.scroll_y = ny;
            ui.set_reader_zoom_percent((tab.zoom * 100.0).round() as i32);
            ui.set_reader_fit_mode(fit_mode);
            let nx = tab_centered_scroll_x(tab, vw);
            (ny, nx)
        };
        // Rebuild page sizes BEFORE bumping scroll_request_seq so Flickable clamps against new dims.
        st.last_retain_window = None;
        rebuild_active_pages_model(&ui, &mut st, &self.models);
        st.scroll_request_seq = st.scroll_request_seq.wrapping_add(1);
        let seq = st.scroll_request_seq;
        ui.set_reader_scroll_target_x(target_x);
        ui.set_reader_scroll_target_y(target_y);
        ui.set_reader_scroll_request_seq(seq);
        self.schedule_zoom_debounce();
    }

    pub fn zoom_step(self: &Rc<Self>, delta_in: bool) {
        let cur = {
            let st = self.state.lock().unwrap();
            st.active_tab().map(|t| t.zoom).unwrap_or(1.0)
        };
        let steps = [0.5f32, 0.75, 0.9, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
        let next = if delta_in {
            steps.iter().copied().find(|&s| s > cur + 0.02).unwrap_or(MAX_ZOOM)
        } else {
            steps.iter().rev().copied().find(|&s| s < cur - 0.02).unwrap_or(MIN_ZOOM)
        };
        self.set_zoom(next, 2);
    }

    pub fn rotate_cw(self: &Rc<Self>) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let (vw, vh) = (st.viewport_w, st.viewport_h);
        let (target_y, target_x) = {
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            let old_page = tab.current_page.saturating_sub(1);
            tab.rotation_deg = (tab.rotation_deg + 90) % 360;
            if tab.fit_mode == 0 || tab.fit_mode == 1 {
                tab.zoom = compute_fit_zoom(tab, vw, vh, tab.fit_mode);
            }
            tab.gen_token.fetch_add(1, Ordering::Relaxed);
            let max_scroll = (tab.total_content_height() - vh).max(0.0);
            let ny = (tab.page_y_offset(old_page) - 12.0).clamp(0.0, max_scroll);
            tab.scroll_y = ny;
            let nx = tab_centered_scroll_x(tab, vw);
            ui.set_reader_zoom_percent((tab.zoom * 100.0).round() as i32);
            (ny, nx)
        };
        st.active_displayed_images.fill(None);
        st.active_thumb_images.fill(None);
        st.last_retain_window = None;
        let (pages_synced, thumbs_synced) =
            schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
        if !pages_synced {
            rebuild_active_pages_model(&ui, &mut st, &self.models);
        }
        if !thumbs_synced {
            rebuild_active_thumbs_model(&st, &self.models);
        }
        st.scroll_request_seq = st.scroll_request_seq.wrapping_add(1);
        ui.set_reader_scroll_target_x(target_x);
        ui.set_reader_scroll_target_y(target_y);
        ui.set_reader_scroll_request_seq(st.scroll_request_seq);
    }

    pub fn set_eye_care_mode(self: &Rc<Self>, mode: i32) {
        let Some(ui) = self.ui_weak.upgrade() else {
            return;
        };
        let m = mode.clamp(0, 2) as u8;
        let mut st = self.state.lock().unwrap();
        {
            let Some(tab) = st.active_tab_mut() else {
                return;
            };
            if tab.eye_care_mode == m {
                return;
            }
            tab.eye_care_mode = m;
            tab.gen_token.fetch_add(1, Ordering::Relaxed);
            ui.set_reader_eye_care_mode(m as i32);
        }
        st.active_displayed_images.fill(None);
        st.active_thumb_images.fill(None);
        st.last_retain_window = None;
        let (pages_synced, thumbs_synced) =
            schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
        if !pages_synced {
            rebuild_active_pages_model(&ui, &mut st, &self.models);
        }
        if !thumbs_synced {
            rebuild_active_thumbs_model(&st, &self.models);
        }
    }

    pub fn set_sidebar_open(self: &Rc<Self>, open: bool) {
        let mut st = self.state.lock().unwrap();
        st.sidebar_open = open;
        if let Some(ui) = self.ui_weak.upgrade() {
            ui.set_reader_sidebar_open(open);
            if open {
                schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
            }
        }
    }

    pub fn set_sidebar_tab(self: &Rc<Self>, tab_idx: i32) {
        let mut st = self.state.lock().unwrap();
        let clamped = tab_idx.clamp(0, 2);
        if let Some(tab) = st.active_tab_mut() {
            tab.sidebar_tab = clamped;
        }
        if let Some(ui) = self.ui_weak.upgrade() {
            ui.set_reader_sidebar_tab(clamped);
            if clamped == 0 {
                schedule_renders_locked(&ui, &mut st, &self.models, &self.pool, true);
            }
        }
    }

    pub fn copy_current_page_text(self: &Rc<Self>) {
        let (doc, page_idx) = {
            let st = self.state.lock().unwrap();
            let Some(tab) = st.active_tab() else {
                return;
            };
            let Some(ref doc) = tab.doc else {
                return;
            };
            (Arc::clone(doc), tab.current_page.saturating_sub(1))
        };

        self.show_toast(&format!("正在提取第 {} 页文本...", page_idx + 1), None);
        let weak_ui = self.ui_weak.clone();
        let state = Arc::clone(&self.state);
        let toast_seq = {
            let mut st = state.lock().unwrap();
            st.toast_seq = st.toast_seq.wrapping_add(1);
            st.toast_seq
        };

        thread::spawn(move || {
            let text = doc.page_plain_text(page_idx);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak_ui.upgrade() else {
                    return;
                };
                if let Ok(mut st) = state.lock() {
                    st.last_toast_path = None;
                    st.toast_seq = st.toast_seq.max(toast_seq).wrapping_add(1);
                }
                if text.trim().is_empty() {
                    ui.set_reader_toast_text("当前页未检测到可复制的文本层（可能是扫描件或矢量轮廓）".into());
                } else {
                    let char_count = text.chars().count();
                    match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                        Ok(()) => {
                            ui.set_reader_toast_text(
                                format!("已复制第 {} 页文本（{} 字）", page_idx + 1, char_count)
                                    .into(),
                            );
                        }
                        Err(e) => {
                            log_warn!("reader", "clipboard write failed: {}", e);
                            ui.set_reader_toast_text("写入系统剪贴板失败".into());
                        }
                    }
                }
                ui.set_reader_toast_has_output(false);
                ui.set_reader_toast_visible(true);
            });
        });
    }

    pub fn export_active_tab(
        self: &Rc<Self>,
        format: OutputFormat,
        custom_output_dir: Option<PathBuf>,
        pdf_opts_template: PdfOptions,
        docx_opts: DocxOptions,
    ) {
        let (input_path, password) = {
            let st = self.state.lock().unwrap();
            let Some(tab) = st.active_tab() else {
                return;
            };
            if tab.status != 1 {
                return;
            }
            (tab.path.clone(), tab.unlocked_password.clone())
        };

        export::start_export(
            Arc::clone(&self.state),
            Arc::clone(&self.in_flight_exports),
            self.ui_weak.clone(),
            Rc::clone(&self.toast_timer),
            input_path,
            password,
            format,
            custom_output_dir,
            pdf_opts_template,
            docx_opts,
        );
    }

    pub fn open_last_toast_output(&self) {
        if let Some(p) = self.state.lock().unwrap().last_toast_path.clone() {
            crate::dialog::open_file(&p);
        }
    }

    pub fn reveal_last_toast_output(&self) {
        if let Some(p) = self.state.lock().unwrap().last_toast_path.clone() {
            crate::dialog::reveal_in_file_manager(&p);
        }
    }

    pub fn show_toast(self: &Rc<Self>, text: &str, output_path: Option<PathBuf>) {
        let seq = {
            let mut st = self.state.lock().unwrap();
            st.last_toast_path = output_path.clone();
            st.toast_seq = st.toast_seq.wrapping_add(1);
            st.toast_seq
        };
        if let Some(ui) = self.ui_weak.upgrade() {
            ui.set_reader_toast_text(text.into());
            ui.set_reader_toast_has_output(output_path.is_some());
            ui.set_reader_toast_visible(true);
        }
        self.toast_timer.stop();
        if output_path.is_none() {
            let weak = self.ui_weak.clone();
            let state = Arc::clone(&self.state);
            self.toast_timer.start(TimerMode::SingleShot, Duration::from_millis(3200), move || {
                let still_current = state.lock().map(|st| st.toast_seq == seq).unwrap_or(false);
                if still_current {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_reader_toast_visible(false);
                    }
                }
            });
        }
    }

    fn schedule_zoom_debounce(self: &Rc<Self>) {
        let state = Arc::clone(&self.state);
        let pool = Arc::clone(&self.pool);
        let weak_ui = self.ui_weak.clone();
        self.zoom_timer.start(TimerMode::SingleShot, Duration::from_millis(100), move || {
            if let Some(ui) = weak_ui.upgrade() {
                let mut st = state.lock().unwrap();
                with_ui_models(|pages, thumbs| {
                    let models = ReaderUiModels {
                        pages: Rc::clone(pages),
                        thumbs: Rc::clone(thumbs),
                    };
                    schedule_renders_locked(&ui, &mut st, &models, &pool, false);
                });
            }
        });
    }
}

fn tab_centered_scroll_x(tab: &ReaderTab, viewport_w: f32) -> f32 {
    let Some(ref doc) = tab.doc else {
        return 0.0;
    };
    let max_page_w = (0..doc.page_count())
        .map(|i| tab.page_display_size(i).0)
        .fold(0.0f32, f32::max);
    let content_w = (max_page_w + CANVAS_PAD_X_PX * 2.0).max(viewport_w);
    ((content_w - viewport_w) * 0.5).max(0.0)
}

fn compute_centered_scroll_x(st: &ReaderState) -> f32 {
    st.active_tab()
        .map(|t| tab_centered_scroll_x(t, st.viewport_w))
        .unwrap_or(0.0)
}

fn compute_fit_zoom(tab: &ReaderTab, viewport_w: f32, viewport_h: f32, fit_mode: i32) -> f32 {
    let Some(ref doc) = tab.doc else {
        return 1.0;
    };
    let page_idx = tab.current_page.saturating_sub(1).min(doc.page_count().saturating_sub(1));
    let (pw, ph) = doc.page_size_rotated(page_idx, tab.rotation_deg);
    let base_px_w = pw * (96.0 / 72.0);
    let base_px_h = ph * (96.0 / 72.0);
    let avail_w = (viewport_w - CANVAS_PAD_X_PX * 2.0 - 16.0).max(200.0);
    let avail_h = (viewport_h - CANVAS_PAD_Y_PX * 2.0).max(200.0);
    let z = if fit_mode == 1 {
        (avail_w / base_px_w.max(1.0)).min(avail_h / base_px_h.max(1.0))
    } else {
        avail_w / base_px_w.max(1.0)
    };
    z.clamp(MIN_ZOOM, MAX_ZOOM)
}

fn pixmap_to_slint_image(pm: &RenderedPixmap) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &pm.premul_rgba8,
        pm.width,
        pm.height,
    );
    Image::from_rgba8_premultiplied(buf)
}

fn stamp_to_image(stamp: &SealStamp) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(stamp.width, stamp.height);
    let dst = buf.make_mut_bytes();
    let n = dst.len().min(stamp.rgba.len());
    dst[..n].copy_from_slice(&stamp.rgba[..n]);
    Image::from_rgba8(buf)
}

fn flatten_toc(nodes: &[TocNode], depth: i32, out: &mut Vec<TocPreviewItem>) {
    for node in nodes {
        out.push(TocPreviewItem {
            indent: depth.min(4),
            title: node.entry.title.clone().into(),
            page: node.entry.page as i32,
        });
        flatten_toc(&node.children, depth + 1, out);
    }
}

fn sync_tabs_model(ui: &AppWindow, st: &ReaderState) {
    let items: Vec<ReaderTabItem> = st
        .tabs
        .iter()
        .map(|t| ReaderTabItem {
            id: t.id,
            title: t.file_name.clone().into(),
            format_badge: t.format_badge.clone().into(),
        })
        .collect();
    ui.set_reader_tabs(ModelRc::from(Rc::new(VecModel::from(items))));
    ui.set_reader_active_tab_id(st.active_tab_id);
    ui.set_reader_tab_count(st.open_count());
}

fn sync_all_reader_ui(
    ui: &AppWindow,
    st: &mut ReaderState,
    models: &ReaderUiModels,
    scroll_to: Option<f32>,
) {
    sync_tabs_model(ui, st);
    let Some(tab) = st.active_tab().cloned() else {
        ui.set_reader_has_doc(false);
        models.clear();
        ui.set_reader_toc_items(ModelRc::default());
        ui.set_reader_seals(ModelRc::default());
        st.clear_active_display();
        return;
    };

    ui.set_reader_has_doc(true);
    ui.set_reader_doc_status(tab.status);
    ui.set_reader_doc_title(tab.file_name.clone().into());
    ui.set_reader_doc_error(tab.error_text.clone().into());
    ui.set_reader_doc_version(tab.version_text.clone().into());
    ui.set_reader_doc_cipher(tab.cipher_text.clone().into());
    ui.set_reader_doc_fonts(tab.fonts_text.clone().into());
    ui.set_reader_current_page(tab.current_page as i32);
    ui.set_reader_zoom_percent((tab.zoom * 100.0).round() as i32);
    ui.set_reader_fit_mode(tab.fit_mode);
    ui.set_reader_eye_care_mode(tab.eye_care_mode as i32);
    ui.set_reader_sidebar_tab(tab.sidebar_tab);

    if let Some(ref doc) = tab.doc {
        let count = doc.page_count();
        ui.set_reader_page_count(count as i32);

        let scale = tab.base_scale() * st.dpi_scale;
        let cur_scale_q = PageRenderKey::quantize_scale(scale);
        if st.active_displayed_doc_id != tab.id
            || st.active_displayed_images.len() != count
            || st.active_displayed_scale_q != cur_scale_q
        {
            st.active_displayed_doc_id = tab.id;
            st.active_displayed_scale_q = cur_scale_q;
            st.active_displayed_images = vec![None; count];
            st.active_thumb_images = vec![None; count];
            st.last_retain_window = None;
            let retain = st.current_retain_window();
            for i in 0..count {
                if retain.is_some_and(|(_, rs, re)| i >= rs && i <= re) {
                    let pkey = PageRenderKey::from_params(tab.id, i, scale, tab.rotation_deg, tab.eye_care_mode);
                    if let Some(pm) = st.page_cache.get(&pkey) {
                        st.active_displayed_images[i] = Some(pm);
                    }
                }
                let tkey = ThumbRenderKey {
                    doc_id: tab.id,
                    page_idx: i,
                    rotation_deg: tab.rotation_deg % 360,
                    eye_care_mode: tab.eye_care_mode,
                };
                if let Some(pm) = st.thumb_cache.get(&tkey) {
                    st.active_thumb_images[i] = Some(pm);
                }
            }
        }

        let mut toc = Vec::new();
        flatten_toc(&doc.info.toc_tree, 0, &mut toc);
        ui.set_reader_toc_items(ModelRc::from(Rc::new(VecModel::from(toc))));

        let seals: Vec<ReaderSealItem> = doc
            .stamps
            .iter()
            .map(|s| {
                let w_pt = (s.rect.right - s.rect.left).max(0.0);
                let h_pt = (s.rect.bottom - s.rect.top).max(0.0);
                ReaderSealItem {
                    page: s.page as i32,
                    signer: s.signer.clone().unwrap_or_else(|| "未标注签署人".to_string()).into(),
                    meta_text: format!(
                        "第 {} 页 · {}×{} px · {:.0}×{:.0} pt",
                        s.page, s.width, s.height, w_pt, h_pt
                    )
                    .into(),
                    seal_image: stamp_to_image(s),
                }
            })
            .collect();
        ui.set_reader_seals(ModelRc::from(Rc::new(VecModel::from(seals))));

        rebuild_active_pages_model(ui, st, models);
        rebuild_active_thumbs_model(st, models);
    } else {
        ui.set_reader_page_count(0);
        models.clear();
        ui.set_reader_toc_items(ModelRc::default());
        ui.set_reader_seals(ModelRc::default());
        st.clear_active_display();
    }

    if let Some(y) = scroll_to {
        st.scroll_request_seq = st.scroll_request_seq.wrapping_add(1);
        let target_x = compute_centered_scroll_x(st);
        ui.set_reader_scroll_target_x(target_x);
        ui.set_reader_scroll_target_y(y);
        ui.set_reader_scroll_request_seq(st.scroll_request_seq);
    }
}

fn make_page_slot(st: &ReaderState, tab: &ReaderTab, idx: usize, in_retain: bool) -> ReaderPageSlot {
    let (dw, dh) = tab.page_display_size(idx);
    let scale = tab.base_scale() * st.dpi_scale;
    let key = PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
    let failed = st.failed_pages.contains(&key);
    let img_opt = if in_retain && !failed {
        st.active_displayed_images
            .get(idx)
            .and_then(|o| o.as_ref())
            .map(|pm| pixmap_to_slint_image(pm))
    } else {
        None
    };
    let has_img = img_opt.is_some();
    ReaderPageSlot {
        page_number: (idx + 1) as i32,
        display_width: dw,
        display_height: dh,
        has_image: has_img,
        page_image: img_opt.unwrap_or_default(),
        is_rendering: in_retain && !has_img && !failed,
        render_failed: failed,
    }
}

fn rebuild_active_pages_model(ui: &AppWindow, st: &mut ReaderState, models: &ReaderUiModels) {
    let Some(tab) = st.active_tab().cloned() else {
        return;
    };
    let Some(ref doc) = tab.doc else {
        return;
    };
    let count = doc.page_count();
    let cur_scale_q = PageRenderKey::quantize_scale(tab.base_scale() * st.dpi_scale);
    if st.active_displayed_scale_q != cur_scale_q {
        st.active_displayed_scale_q = cur_scale_q;
        st.active_displayed_images.fill(None);
    }
    let (first_vis, last_vis, _) = tab.visible_page_range(tab.scroll_y, st.viewport_h);
    let retain_start = first_vis.saturating_sub(RETAIN_SLOT_RADIUS);
    let retain_end = (last_vis + RETAIN_SLOT_RADIUS).min(count.saturating_sub(1));

    // Drop strong Arc refs outside the retain window so the 128 MiB LRU budget holds.
    for idx in 0..st.active_displayed_images.len() {
        if idx < retain_start || idx > retain_end {
            st.active_displayed_images[idx] = None;
        }
    }

    let mut max_w = 0.0f32;
    let slots: Vec<ReaderPageSlot> = (0..count)
        .map(|idx| {
            let in_retain = idx >= retain_start && idx <= retain_end;
            let slot = make_page_slot(st, &tab, idx, in_retain);
            max_w = max_w.max(slot.display_width);
            slot
        })
        .collect();
    ui.set_reader_max_page_width(max_w);
    models.pages.set_vec(slots);
}

fn rebuild_active_thumbs_model(st: &ReaderState, models: &ReaderUiModels) {
    let Some(tab) = st.active_tab() else {
        return;
    };
    let Some(ref doc) = tab.doc else {
        return;
    };
    let items: Vec<ReaderThumbItem> = (0..doc.page_count())
        .map(|idx| {
            let img_opt = st
                .active_thumb_images
                .get(idx)
                .and_then(|o| o.as_ref())
                .map(|pm| pixmap_to_slint_image(pm));
            ReaderThumbItem {
                page_number: (idx + 1) as i32,
                has_image: img_opt.is_some(),
                thumb_image: img_opt.unwrap_or_default(),
            }
        })
        .collect();
    models.thumbs.set_vec(items);
}

struct RenderPlan {
    doc_id: i32,
    high_jobs: Vec<RenderJob>,
    thumb_jobs: Vec<RenderJob>,
    dirty_page_rows: Vec<usize>,
    dirty_thumb_rows: Vec<usize>,
    retain_window: (usize, usize),
}

fn hydrate_and_plan_renders(st: &mut ReaderState, include_thumbs: bool) -> Option<RenderPlan> {
    let vh = st.viewport_h;
    let dpi_scale = st.dpi_scale;
    let sidebar_open = st.sidebar_open;
    let tab = st.active_tab()?.clone();
    let doc = tab.doc.as_ref()?.clone();
    let count = doc.page_count();
    if count == 0 {
        return None;
    }

    let scale = tab.base_scale() * dpi_scale;
    let cur_scale_q = PageRenderKey::quantize_scale(scale);
    if st.active_displayed_doc_id != tab.id
        || st.active_displayed_images.len() != count
        || st.active_displayed_scale_q != cur_scale_q
    {
        st.active_displayed_doc_id = tab.id;
        st.active_displayed_scale_q = cur_scale_q;
        st.active_displayed_images = vec![None; count];
        st.active_thumb_images = vec![None; count];
        st.last_retain_window = None;
    }

    let (first_vis, last_vis, _center) = tab.visible_page_range(tab.scroll_y, vh);
    let retain_start = first_vis.saturating_sub(RETAIN_SLOT_RADIUS);
    let retain_end = (last_vis + RETAIN_SLOT_RADIUS).min(count.saturating_sub(1));
    let new_retain = (tab.id, retain_start, retain_end);
    let mut dirty_page_rows = Vec::new();

    // Evict strong Arc refs outside the retain window so the LRU budget is respected.
    for idx in 0..count {
        if idx < retain_start || idx > retain_end {
            if st.active_displayed_images[idx].take().is_some() {
                dirty_page_rows.push(idx);
            }
        }
    }

    if st.last_retain_window != Some(new_retain) {
        st.last_retain_window = Some(new_retain);
        for idx in retain_start..=retain_end {
            if !dirty_page_rows.contains(&idx) {
                dirty_page_rows.push(idx);
            }
        }
    }

    let start = first_vis.saturating_sub(PREFETCH_RADIUS);
    let end = (last_vis + PREFETCH_RADIUS).min(count.saturating_sub(1));
    let generation = tab.gen_token.load(Ordering::Relaxed);

    let mut order: Vec<usize> = (first_vis..=last_vis).collect();
    for i in start..=end {
        if !order.contains(&i) {
            order.push(i);
        }
    }

    let mut high_jobs = Vec::new();
    let mut queued = HashSet::new();
    for idx in order {
        let key = PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
        if st.failed_pages.contains(&key) {
            continue;
        }
        if let Some(pm) = st.page_cache.get(&key) {
            let needs_swap = match st.active_displayed_images[idx].as_ref() {
                Some(cur) => !Arc::ptr_eq(cur, &pm),
                None => true,
            };
            if needs_swap {
                st.active_displayed_images[idx] = Some(pm);
                if !dirty_page_rows.contains(&idx) {
                    dirty_page_rows.push(idx);
                }
            }
            continue;
        }
        if queued.insert(key) {
            high_jobs.push(RenderJob::Page {
                key,
                doc: Arc::clone(&doc),
                scale,
                generation,
                gen_token: Arc::clone(&tab.gen_token),
            });
        }
    }

    let mut thumb_jobs = Vec::new();
    let mut dirty_thumb_rows = Vec::new();
    if include_thumbs && sidebar_open && tab.sidebar_tab == 0 {
        for idx in 0..count {
            let key = ThumbRenderKey {
                doc_id: tab.id,
                page_idx: idx,
                rotation_deg: tab.rotation_deg % 360,
                eye_care_mode: tab.eye_care_mode,
            };
            if let Some(pm) = st.thumb_cache.get(&key) {
                let needs_swap = match st.active_thumb_images[idx].as_ref() {
                    Some(cur) => !Arc::ptr_eq(cur, &pm),
                    None => true,
                };
                if needs_swap {
                    st.active_thumb_images[idx] = Some(pm);
                    dirty_thumb_rows.push(idx);
                }
                continue;
            }
            thumb_jobs.push(RenderJob::Thumb {
                key,
                doc: Arc::clone(&doc),
                max_width_px: THUMB_MAX_WIDTH_PX,
                generation,
                gen_token: Arc::clone(&tab.gen_token),
            });
        }
    }

    Some(RenderPlan {
        doc_id: tab.id,
        high_jobs,
        thumb_jobs,
        dirty_page_rows,
        dirty_thumb_rows,
        retain_window: (retain_start, retain_end),
    })
}

fn schedule_renders_locked(
    _ui: &AppWindow,
    st: &mut ReaderState,
    models: &ReaderUiModels,
    pool: &RenderWorkerPool,
    include_thumbs: bool,
) -> (bool, bool) {
    let Some(plan) = hydrate_and_plan_renders(st, include_thumbs) else {
        return (false, false);
    };

    pool.submit_high_batch(plan.high_jobs);
    if include_thumbs {
        pool.submit_thumbs_for_doc(plan.doc_id, plan.thumb_jobs);
    }

    let pages_updated = !plan.dirty_page_rows.is_empty();
    let thumbs_updated = !plan.dirty_thumb_rows.is_empty();

    if pages_updated {
        if let Some(tab) = st.active_tab() {
            let (rs, re) = plan.retain_window;
            for idx in plan.dirty_page_rows {
                let in_retain = idx >= rs && idx <= re;
                models.update_page_row(idx, make_page_slot(st, tab, idx, in_retain));
            }
        }
    }

    if thumbs_updated {
        for idx in plan.dirty_thumb_rows {
            let img_opt = st
                .active_thumb_images
                .get(idx)
                .and_then(|o| o.as_ref())
                .map(|pm| pixmap_to_slint_image(pm));
            models.update_thumb_row(
                idx,
                ReaderThumbItem {
                    page_number: (idx + 1) as i32,
                    has_image: img_opt.is_some(),
                    thumb_image: img_opt.unwrap_or_default(),
                },
            );
        }
    }

    (pages_updated, thumbs_updated)
}

/// Return true if `path` has a `.ceb` or `.cebx` extension (ASCII case-insensitive).
pub fn is_supported_reader_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ceb") || e.eq_ignore_ascii_case("cebx"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn build_multipage_synthetic_cebx(page_count: usize) -> Vec<u8> {
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        let main_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<__main Version="1.1" PhysicalModel="XDA" SubsetType="CEBX_Full">
  <DocBody><DocInfo><Title>测试多页 CEBX</Title></DocInfo><DocRoot>Doc_1/Document.xml</DocRoot></DocBody>
</__main>"#;
        let mut page_tags = String::new();
        for i in 1..=page_count {
            page_tags.push_str(&format!(
                r#"<Page ID="{i}" BaseLoc="Page_{i}/Content.xml"/>"#
            ));
        }
        let doc_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Document>
  <CommonData><PageArea><PhysicalBox>0 0 2100 2970</PhysicalBox></PageArea><PublicRes>PublicRes.xml</PublicRes></CommonData>
  <Pages><PageSet Count="{page_count}">{page_tags}</PageSet></Pages>
</Document>"#
        );
        let pub_res = r#"<?xml version="1.0" encoding="UTF-8"?><Res BaseLoc="Res"><Fonts><Font ID="1" FontName="SimSun"/></Fonts></Res>"#;
        entries.push(("/__main.xml".into(), main_xml.as_bytes().to_vec()));
        entries.push(("/Doc_1/Document.xml".into(), doc_xml.into_bytes()));
        entries.push(("/Doc_1/PublicRes.xml".into(), pub_res.as_bytes().to_vec()));
        for i in 1..=page_count {
            let pxml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><Page><PageRes>PageRes_{i}.xml</PageRes><Content><Layer><PageBlock ID="10"><PageObject ID="11" BaseRef="20" DrawParam="30"/></PageBlock></Layer></Content></Page>"#
            );
            let rxml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><Res BaseLoc="Res"><DrawParams><DrawParam ID="30"><FillColor Value="[R #0 #0 #0]"/></DrawParam></DrawParams><Texts><Text ID="20" Font="1" Size="24"><TextCode x="300" y="500">Page {i}</TextCode></Text></Texts></Res>"#
            );
            entries.push((format!("/Doc_1/Page_{i}/Content.xml"), pxml.into_bytes()));
            entries.push((format!("/Doc_1/Page_{i}/PageRes_{i}.xml"), rxml.into_bytes()));
        }

        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in &entries {
            let name_b = name.trim_start_matches('/').as_bytes();
            let crc = crc32(data);
            let len = data.len() as u32;
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_b);
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn load_synthetic_doc(page_count: usize) -> Arc<LoadedDocument> {
        let dir = std::env::temp_dir().join(format!(
            "ceb2pdf_reader_test_{}_{}",
            std::process::id(),
            page_count
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("synthetic.cebx");
        fs::write(&path, build_multipage_synthetic_cebx(page_count)).unwrap();
        let outcome = open_document(&path, &PdfOptions::default()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        match outcome {
            OpenOutcome::Loaded(d) => d,
            _ => panic!("expected synthetic CEBX to load"),
        }
    }

    fn dummy_pm() -> Arc<RenderedPixmap> {
        Arc::new(RenderedPixmap {
            width: 2,
            height: 2,
            premul_rgba8: vec![255u8; 16],
        })
    }

    #[test]
    fn eye_care_roundtrip_hydrates_from_cache_without_stalling() {
        let doc = load_synthetic_doc(4);
        let count = doc.page_count();
        let mut st = ReaderState::new(true);
        let mut tab = ReaderTab::new(1, doc.source_path.clone());
        tab.status = 1;
        tab.doc = Some(doc);
        tab.zoom = 0.94;
        st.tabs.push(tab);
        st.active_tab_id = 1;

        let scale = st.tabs[0].base_scale() * st.dpi_scale;
        for i in 0..count {
            let pkey = PageRenderKey::from_params(1, i, scale, 0, 0);
            st.page_cache.insert(pkey, dummy_pm());
            let tkey = ThumbRenderKey {
                doc_id: 1,
                page_idx: i,
                rotation_deg: 0,
                eye_care_mode: 0,
            };
            st.thumb_cache.insert(tkey, dummy_pm());
        }

        let plan = hydrate_and_plan_renders(&mut st, true).expect("plan should exist");
        assert!(plan.high_jobs.is_empty(), "cached pages must not be re-queued");
        assert!(plan.thumb_jobs.is_empty(), "cached thumbs must not be re-queued");
        assert!(!plan.dirty_page_rows.is_empty());
        assert!(!plan.dirty_thumb_rows.is_empty());
        assert!(st.active_displayed_images[0].is_some());
        assert!(st.active_thumb_images[0].is_some());
        assert!(st.active_thumb_images[count - 1].is_some());
    }

    #[test]
    fn scroll_down_evicts_outside_retain_window_and_rehydrates_on_return() {
        let doc = load_synthetic_doc(16);
        let count = doc.page_count();
        let mut st = ReaderState::new(true);
        let mut tab = ReaderTab::new(1, doc.source_path.clone());
        tab.status = 1;
        tab.zoom = 0.94;
        tab.doc = Some(doc);
        st.tabs.push(tab);
        st.active_tab_id = 1;
        let scale = st.tabs[0].base_scale() * st.dpi_scale;
        for i in 0..count {
            st.page_cache
                .insert(PageRenderKey::from_params(1, i, scale, 0, 0), dummy_pm());
        }

        let plan_top = hydrate_and_plan_renders(&mut st, false).unwrap();
        assert!(!plan_top.dirty_page_rows.is_empty());
        assert!(st.active_displayed_images[0].is_some());
        let win_top = st.last_retain_window.unwrap();

        // Jump far down the 16-page doc (page 13).
        let y_p13 = st.tabs[0].page_y_offset(12);
        st.tabs[0].scroll_y = y_p13;
        let plan_mid = hydrate_and_plan_renders(&mut st, false).unwrap();
        assert!(!plan_mid.dirty_page_rows.is_empty());
        assert!(plan_mid.high_jobs.is_empty());
        assert_ne!(st.last_retain_window.unwrap(), win_top);
        assert!(st.active_displayed_images[12].is_some());
        // Page 0 must be evicted from strong active refs so LRU budget is honored.
        assert!(st.active_displayed_images[0].is_none());

        // Scroll back to top: page 0 re-hydrates from LRU cache.
        st.tabs[0].scroll_y = 0.0;
        let plan_back = hydrate_and_plan_renders(&mut st, false).unwrap();
        assert!(plan_back.dirty_page_rows.contains(&0));
        assert!(plan_back.high_jobs.is_empty());
        assert!(st.active_displayed_images[0].is_some());
        assert!(st.active_displayed_images[12].is_none());
    }

    #[test]
    fn reader_tab_debug_redacts_password() {
        let mut tab = ReaderTab::new(1, PathBuf::from("secret.ceb"));
        tab.unlocked_password = Some("super-secret-pw".to_string());
        let dbg = format!("{tab:?}");
        assert!(!dbg.contains("super-secret-pw"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
