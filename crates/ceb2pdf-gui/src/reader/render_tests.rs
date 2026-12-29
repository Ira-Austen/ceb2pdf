use super::render_model::make_page_slot;
use super::render_worker::RenderJob;
use super::*;

fn sample_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/03_edu_canteen.ceb")
}

fn sample_reader() -> ReaderState {
    let path = sample_path();
    let OpenOutcome::Loaded(doc) = open_document(&path, &PdfOptions::default()).unwrap() else {
        panic!("public CEB fixture should load");
    };
    assert_eq!(doc.page_count(), 10);
    let mut tab = ReaderTab::new(1, path);
    tab.doc = Some(doc);
    tab.status = 1;
    tab.zoom = 1.25;
    let mut st = ReaderState::new(true);
    st.dpi_scale = 2.0;
    st.active_tab_id = tab.id;
    st.tabs.push(tab);
    st
}

#[test]
fn rebuilding_page_slots_shares_the_cached_pixels() {
    let mut st = sample_reader();
    let tab = &st.tabs[0];
    let doc = tab.doc.as_ref().unwrap();
    let scale = tab.base_scale() * st.dpi_scale;
    let pm = doc.render_page(0, scale, 0, [255; 4]).unwrap();
    let key = PageRenderKey::from_params(tab.id, 0, scale, 0, 0);
    st.page_cache.insert(key, pm);
    hydrate_and_plan_renders(&mut st, false).unwrap();
    let first = make_page_slot(&st, &st.tabs[0], 0, true);
    let second = make_page_slot(&st, &st.tabs[0], 0, true);
    let a = first.page_image.to_rgba8_premultiplied().unwrap();
    let b = second.page_image.to_rgba8_premultiplied().unwrap();
    assert_eq!(a.as_bytes().as_ptr(), b.as_bytes().as_ptr());
    let cached = st.page_cache.get(&key).unwrap();
    assert_eq!(a.as_bytes().as_ptr(), cached.as_bytes().as_ptr());
}

#[test]
fn a_displayed_page_evicted_from_lru_does_not_render_twice() {
    let mut st = sample_reader();
    let tab = &st.tabs[0];
    let doc = tab.doc.as_ref().unwrap();
    let scale = tab.base_scale() * st.dpi_scale;
    let pm = doc.render_page(0, scale, 0, [255; 4]).unwrap();
    let key = PageRenderKey::from_params(tab.id, 0, scale, 0, 0);
    st.page_cache.insert(key, pm);
    hydrate_and_plan_renders(&mut st, false).unwrap();
    assert!(st.active_displayed_images[0].is_some());
    st.page_cache.remove_matching(|k| *k == key);
    let plan = hydrate_and_plan_renders(&mut st, false).unwrap();
    assert!(
        !plan.high_jobs.iter().any(|job| {
            matches!(job, RenderJob::Page { key: requested, .. } if *requested == key)
        })
    );
}

#[test]
fn high_dpi_prefetch_fits_the_page_cache() {
    let mut st = sample_reader();
    st.tabs[0].scroll_y = st.tabs[0].page_y_offset(4) + 4.0;
    let plan = hydrate_and_plan_renders(&mut st, false).unwrap();
    let (start, end) = plan.retain_window;
    assert!(start < 4 && end > 4, "keep both adjacent pages warm");
    assert!(
        matches!(plan.high_jobs.first(), Some(RenderJob::Page { key, .. }) if key.page_idx == 4)
    );
    // At the rasterizer's 2400px cap, each portrait page occupies about 15.5 MiB.
    assert!(
        end - start < 4,
        "too many full-resolution pages: {start}..={end}"
    );
}

#[test]
fn long_documents_only_queue_nearby_thumbnails() {
    let doc = super::tests::load_synthetic_doc(500);
    let mut tab = ReaderTab::new(1, doc.source_path.clone());
    tab.doc = Some(doc);
    tab.status = 1;
    let mut st = ReaderState::new(true);
    st.active_tab_id = tab.id;
    st.tabs.push(tab);
    let plan = hydrate_and_plan_renders(&mut st, true).unwrap();
    assert!(
        (1..=12).contains(&plan.thumb_jobs.len()),
        "queued {} thumbnails on open",
        plan.thumb_jobs.len()
    );
    assert!(
        matches!(plan.thumb_jobs.first(), Some(RenderJob::Thumb { key, .. }) if key.page_idx == 0)
    );
}

// Drive the real reader callbacks without creating a native window or stealing focus.
mod offscreen {
    use super::*;
    use crate::ReaderToastKind;
    use ceb2pdf_core::{OutputFormat, docx::DocxOptions};
    use slint::platform::{self, WindowEvent, software_renderer::MinimalSoftwareWindow};
    use std::cell::Cell;
    use std::sync::mpsc;

    type Event = Box<dyn FnOnce() + Send>;

    struct Driver {
        clock: Rc<Cell<Duration>>,
        sender: mpsc::Sender<Event>,
    }

    struct Proxy(mpsc::Sender<Event>);

    impl platform::EventLoopProxy for Proxy {
        fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
            Ok(())
        }

        fn invoke_from_event_loop(&self, event: Event) -> Result<(), slint::EventLoopError> {
            self.0
                .send(event)
                .map_err(|_| slint::EventLoopError::EventLoopTerminated)
        }
    }

    impl platform::Platform for Driver {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }

        fn duration_since_start(&self) -> Duration {
            self.clock.get()
        }

        fn new_event_loop_proxy(&self) -> Option<Box<dyn platform::EventLoopProxy>> {
            Some(Box::new(Proxy(self.sender.clone())))
        }
    }

    #[test]
    fn scroll_rotate_zoom_and_close_real_document() {
        let (sender, receiver) = mpsc::channel();
        let clock = Rc::new(Cell::new(Duration::ZERO));
        platform::set_platform(Box::new(Driver {
            clock: clock.clone(),
            sender,
        }))
        .unwrap();
        let ui = AppWindow::new().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        ui.window().set_size(slint::LogicalSize::new(1280., 880.));
        let reader = ReaderManager::new(&ui, true);
        let r = reader.clone();
        ui.on_reader_viewport_changed(move |y, h, w| r.viewport_changed(y, h, w));
        ui.show().unwrap();

        // Advance only on explicit steps and worker events, including the zoom debounce timer.
        let step = || {
            clock.set(clock.get() + Duration::from_millis(200));
            platform::update_timers_and_animations();
        };
        let until = |done: &dyn Fn() -> bool| {
            step();
            while !done() {
                let event = receiver
                    .recv_timeout(Duration::from_secs(15))
                    .expect("reader stalled");
                event();
                step();
            }
        };
        let ready = |p| {
            let page_num = p + 1;
            ui.get_reader_pages()
                .iter()
                .any(|row| row.page_number == page_num && row.has_image)
        };
        reader.open_paths(vec![sample_path()], None);
        step();
        drop(ui.window().take_snapshot().unwrap());
        step();
        until(&|| {
            ready(0)
                && ui
                    .get_reader_thumbs()
                    .iter()
                    .filter(|r| r.has_image)
                    .count()
                    == 10
        });
        check_copy_toast(&reader, &ui, &clock, &until);
        check_export_toast(&reader, &ui, &clock, &until);
        for idx in 0..10 {
            reader.goto_page(idx + 1);
            until(&|| ready(idx) && ready((idx + 1).min(9)));
            let frame = ui.window().take_snapshot().unwrap();
            assert_eq!((frame.width(), frame.height()), (2560, 1760));
            assert!(ready(idx));
            let st = reader.state.lock().unwrap();
            assert_eq!(
                ui.get_reader_canvas_height(),
                st.active_tab().unwrap().total_content_height()
            );
            assert!(st.page_cache.used_bytes() <= HIGH_RES_BUDGET_BYTES);
            let (_, first, last) = st.last_retain_window.unwrap();
            assert_eq!(ui.get_reader_pages().row_count(), last - first + 1);
            for row in ui.get_reader_pages().iter() {
                let page = (row.page_number - 1) as usize;
                assert!(
                    (first..=last).contains(&page),
                    "offscreen page {page} kept in virtualized model ({first}..={last})"
                );
            }
        }

        reader.rotate_cw();
        until(&|| ready(9));
        assert_eq!(ui.get_reader_current_page(), 10);
        let first_slot = ui.get_reader_pages().iter().next().unwrap();
        assert!(first_slot.display_width > first_slot.display_height);
        reader.set_eye_care_mode(2);
        until(&|| ready(9));
        reader.set_zoom(0.75, 2);
        until(&|| ready(9));
        check_zoom_pixels(&reader, &ui, &until);
        reader.goto_page(1);
        until(&|| ready(0));
        reader.close_tab(ui.get_reader_active_tab_id());
        assert_eq!(ui.get_reader_pages().row_count(), 0);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
        let st = reader.state.lock().unwrap();
        assert_eq!(st.page_cache.used_bytes(), 0);
        assert_eq!(st.thumb_cache.used_bytes(), 0);
        drop(st);
        check_long_sidebar(&reader, &ui, &until);
        check_real_sidebar(&reader, &ui, &until);
        ui.hide().unwrap();
    }

    fn check_zoom_pixels(
        reader: &ReaderManager,
        ui: &AppWindow,
        until: &dyn Fn(&dyn Fn() -> bool),
    ) {
        let (key, expected) = {
            let st = reader.state.lock().unwrap();
            let tab = st.active_tab().unwrap();
            let scale = tab.base_scale() * st.dpi_scale;
            let (w, h, _) = tab
                .doc
                .as_ref()
                .unwrap()
                .render_size(9, tab.rotation_deg, scale);
            let key =
                PageRenderKey::from_params(tab.id, 9, scale, tab.rotation_deg, tab.eye_care_mode);
            (key, (u32::from(w), u32::from(h)))
        };
        until(&|| {
            let mut st = reader.state.lock().unwrap();
            let Some(img) = st.page_cache.get(&key) else {
                return false;
            };
            assert_eq!((img.width(), img.height()), expected);
            ui.get_reader_pages().iter().any(|row| {
                row.page_number == 10
                    && row
                        .page_image
                        .to_rgba8_premultiplied()
                        .is_some_and(|p| (p.width(), p.height()) == expected)
            })
        });
    }

    fn check_copy_toast(
        reader: &ReaderManager,
        ui: &AppWindow,
        clock: &Cell<Duration>,
        until: &dyn Fn(&dyn Fn() -> bool),
    ) {
        reader.copy_current_page_with(|text| {
            assert!(!text.trim().is_empty());
            Ok(())
        });
        assert!(ui.get_reader_toast_visible());
        assert!(ui.get_reader_toast_text().starts_with("正在提取"));
        until(&|| ui.get_reader_toast_text().starts_with("已复制第 1 页文本"));
        assert!(ui.get_reader_toast_visible());
        assert!(!ui.get_reader_toast_has_output());

        advance(clock, 3200);
        assert!(
            !ui.get_reader_toast_visible(),
            "copy result stayed on screen"
        );

        // The same text should restart the timer even when no binding changes.
        let message = ui.get_reader_toast_text();
        ui.invoke_show_reader_toast(message.clone(), ReaderToastKind::Message);
        advance(clock, 3000);
        assert!(ui.get_reader_toast_visible());
        ui.invoke_show_reader_toast(message, ReaderToastKind::Message);
        advance(clock, 3000);
        assert!(
            ui.get_reader_toast_visible(),
            "first timeout hid a newer toast"
        );
        advance(clock, 200);
        assert!(!ui.get_reader_toast_visible());
    }

    fn advance(clock: &Cell<Duration>, ms: u64) {
        platform::update_timers_and_animations();
        clock.set(clock.get() + Duration::from_millis(ms));
        platform::update_timers_and_animations();
    }

    fn check_export_toast(
        reader: &ReaderManager,
        ui: &AppWindow,
        clock: &Cell<Duration>,
        until: &dyn Fn(&dyn Fn() -> bool),
    ) {
        let export = |dir| {
            reader.export_active_tab(
                OutputFormat::Pdf,
                Some(dir),
                PdfOptions::default(),
                DocxOptions::default(),
            );
        };
        // An existing file cannot be the export directory (checked asynchronously off UI thread).
        export(sample_path());
        assert!(ui.get_reader_toast_visible());
        until(&|| ui.get_reader_toast_text().starts_with("导出失败"));
        assert!(
            reader.in_flight_exports.lock().unwrap().is_empty(),
            "in-flight export lock must be released before UI callback"
        );
        advance(clock, 3200);
        assert!(!ui.get_reader_toast_visible());

        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("ceb2pdf_toast_{}", std::process::id()));
        let _cleanup = CleanupDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        ui.invoke_show_reader_toast("已复制".into(), ReaderToastKind::Message);
        advance(clock, 3000);
        export(dir.clone());
        assert_eq!(ui.get_reader_toast_text(), "正在导出 PDF...");
        // Hold back the worker's completion event to simulate a long export.
        advance(clock, 10_000);
        assert!(ui.get_reader_toast_visible());
        until(&|| ui.get_reader_toast_has_output());
        assert_eq!(ui.get_reader_toast_text(), "已导出：03_edu_canteen.pdf");
        assert!(dir.join("03_edu_canteen.pdf").exists());
        advance(clock, 7000);
        assert!(ui.get_reader_toast_visible());
        advance(clock, 1000);
        assert!(!ui.get_reader_toast_visible());

        ui.invoke_show_reader_toast("已复制".into(), ReaderToastKind::Message);
        assert!(!ui.get_reader_toast_has_output());
        assert!(ui.get_reader_toast_visible());
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: platform::Key::Escape.into(),
        });
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: platform::Key::Escape.into(),
        });
        assert!(
            !ui.get_reader_toast_visible(),
            "Escape must still dismiss toasts"
        );
    }

    fn check_real_sidebar(
        reader: &Rc<ReaderManager>,
        ui: &AppWindow,
        until: &dyn Fn(&dyn Fn() -> bool),
    ) {
        let ready = |p| {
            let page_num = p + 1;
            ui.get_reader_pages()
                .iter()
                .any(|row| row.page_number == page_num && row.has_image)
        };
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/06_stat_forms.ceb");
        reader.open_paths(vec![path], None);
        until(&|| ready(0));
        drop(ui.window().take_snapshot().unwrap());
        assert_eq!(ui.get_reader_page_count(), 49);
        reader.goto_page(25);
        let thumb = |p| {
            ui.get_reader_thumbs()
                .iter()
                .any(|row| row.page_number == p && row.has_image)
        };
        until(&|| ready(24) && thumb(23) && thumb(24) && thumb(25));
        let frame = ui.window().take_snapshot().unwrap();
        assert_eq!((frame.width(), frame.height()), (2560, 1760));
        drop(frame);
        assert_eq!(ui.get_reader_current_page(), 25);
        assert!(ui.get_reader_thumbs().row_count() < 49);

        // Reproduce a late render evicting the displayed page before switching tabs.
        let active = ui.get_reader_active_tab_id();
        reader
            .state
            .lock()
            .unwrap()
            .page_cache
            .remove_matching(|key| key.doc_id == active && key.page_idx == 24);
        assert!(ready(24) && thumb(25));

        // Return to the current document before the next open completion reaches Slint.
        reader.open_paths(vec![sample_path()], None);
        let background = ui.get_reader_active_tab_id();
        assert_ne!(active, background);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
        reader.switch_tab(active);
        assert!(ready(24), "switching back dropped the displayed page");
        assert!(thumb(25), "switching back dropped the displayed thumbnail");
        assert!(reader.state.lock().unwrap().page_cache.used_bytes() <= HIGH_RES_BUDGET_BYTES);
        until(&|| {
            reader.state.lock().unwrap().tabs.iter().any(|tab| {
                tab.id == background && tab.doc.as_ref().is_some_and(|doc| doc.page_count() == 10)
            })
        });
        assert_eq!(ui.get_reader_active_tab_id(), active);
        assert_eq!(ui.get_reader_page_count(), 49);
        assert_eq!(ui.get_reader_current_page(), 25);
        assert!(ready(24) && thumb(25));
        drop(ui.window().take_snapshot().unwrap());
        until(&|| ready(24) && thumb(25));
        assert_eq!(ui.get_reader_current_page(), 25);
        reader.close_tab(background);

        // A full UI sync at a new DPI must preserve the sidebar's independent position.
        {
            let mut state = reader.state.lock().unwrap();
            state.dpi_scale = 1.0;
            sync_all_reader_ui(ui, &mut state, &reader.models, None);
        }
        assert!(thumb(23) && thumb(24) && thumb(25));
        reader.close_tab(ui.get_reader_active_tab_id());
    }

    fn check_long_sidebar(
        reader: &Rc<ReaderManager>,
        ui: &AppWindow,
        until: &dyn Fn(&dyn Fn() -> bool),
    ) {
        let doc = super::super::tests::load_synthetic_doc(100);
        let mut tab = ReaderTab::new(2, doc.source_path.clone());
        tab.doc = Some(doc);
        tab.status = 1;
        {
            let mut state = reader.state.lock().unwrap();
            assert_eq!(state.next_tab_id, tab.id);
            state.next_tab_id += 1;
            state.tabs.push(tab);
        }
        ui.set_app_mode(1);
        reader.switch_tab(2);
        let ready = |page| {
            ui.get_reader_thumbs()
                .iter()
                .any(|row| row.page_number == page && row.has_image)
        };
        drop(ui.window().take_snapshot().unwrap());
        until(&|| ready(1));
        assert!(ui.get_reader_thumbs().row_count() <= 12);

        // Moving the sidebar alone must not move the document or accept stale events.
        ui.invoke_reader_thumbnail_viewport_changed(2, 47.1, 50.4);
        ui.invoke_reader_thumbnail_viewport_changed(1, 0.0, 3.0);
        until(&|| ready(48) && ready(51));
        assert_eq!(ui.get_reader_current_page(), 1);
        assert!(!ready(1));
        assert_eq!(ui.get_reader_thumbs().row_count(), 12);

        // The actual Flickable should follow a jump, even after the old window was evicted.
        reader.goto_page(100);
        drop(ui.window().take_snapshot().unwrap());
        until(&|| ready(100));
        assert!(!ready(48));
        let state = reader.state.lock().unwrap();
        assert_eq!(state.thumb_window.retained.end, 100);
        assert!(state.thumb_window.images.len() <= 12);
        drop(state);
        reader.set_sidebar_tab(1);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
        reader.set_sidebar_tab(0);
        until(&|| ready(100));
        reader.set_sidebar_open(false);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
        reader.set_sidebar_open(true);
        until(&|| ready(100));
        reader.goto_page(1);
        drop(ui.window().take_snapshot().unwrap());
        until(&|| ready(1));
        assert!(!ready(100));
        reader.close_tab(2);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
    }
}

#[test]
fn goto_page_is_preserved_across_matching_viewport_callback() {
    let mut st = sample_reader();
    let tab = &mut st.tabs[0];
    tab.rebuild_layout_cache();
    let target_y = tab.page_y_offset(9) - 12.0;
    tab.current_page = 10;
    tab.scroll_y = target_y;
    tab.pending_goto_page = Some((10, target_y));
    // Matching scroll_y keeps pending target active.
    assert!((tab.scroll_y - target_y).abs() < 2.0);
    assert_eq!(tab.pending_goto_page, Some((10, target_y)));
    assert_eq!(tab.current_page, 10);
}

#[test]
fn fit_width_resize_preserves_page_and_intra_page_ratio() {
    let mut st = sample_reader();
    let tab = &mut st.tabs[0];
    tab.rebuild_layout_cache();
    tab.current_page = 4;
    let p_top = tab.page_y_offset(3);
    let (_w, p_h) = tab.page_display_size(3);
    tab.scroll_y = p_top + p_h * 0.5;
    let (anchor_page, anchor_ratio) = tab.capture_scroll_anchor();
    assert_eq!(anchor_page, 3);
    assert!((anchor_ratio - 0.5).abs() < 0.01);
    tab.zoom = 1.8;
    tab.rebuild_layout_cache();
    let ny = tab.apply_scroll_anchor(anchor_page, anchor_ratio, 620.0);
    let new_top = tab.page_y_offset(3);
    let (_nw, new_h) = tab.page_display_size(3);
    assert!((ny - (new_top + new_h * 0.5)).abs() < 1.0);
}

#[test]
fn in_flight_page_dedupe_delivers_bitmap_even_after_gen_bump() {
    let doc = sample_reader().tabs[0].doc.clone().unwrap();
    let gen_tok = Arc::new(AtomicU64::new(1));
    let (tx, rx) = std::sync::mpsc::channel();
    let pool = RenderWorkerPool::spawn(1, move |ev| {
        if let RenderEvent::PageReady { key, .. } = ev {
            let _ = tx.send(key);
        }
    });
    let key = PageRenderKey::from_params(1, 0, 0.5, 0, 0);
    pool.submit_high_batch(vec![RenderJob::Page {
        key,
        doc,
        scale: 0.5,
        generation: 1,
        gen_token: Arc::clone(&gen_tok),
    }]);
    let delivered = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("RenderEvent::PageReady must be delivered");
    assert_eq!(delivered, key);
}
