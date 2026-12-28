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
            ui.get_reader_pages()
                .row_data(p)
                .is_some_and(|row| row.has_image)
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
            reader.goto_page(idx as i32 + 1);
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
            for (page, row) in ui.get_reader_pages().iter().enumerate() {
                if !(first..=last).contains(&page) {
                    assert!(!row.has_image, "offscreen page {page} kept its pixels");
                }
            }
        }

        reader.rotate_cw();
        until(&|| ready(9));
        assert_eq!(ui.get_reader_current_page(), 10);
        let first = ui.get_reader_pages().row_data(0).unwrap();
        assert!(first.display_width > first.display_height);
        reader.set_eye_care_mode(2);
        until(&|| ready(9));
        reader.set_zoom(0.75, 2);
        until(&|| ready(9));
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
        // An existing file cannot be the export directory.
        export(sample_path());
        assert!(ui.get_reader_toast_visible());
        assert!(ui.get_reader_toast_text().starts_with("导出失败"));
        advance(clock, 3200);
        assert!(!ui.get_reader_toast_visible());

        let dir = std::env::temp_dir().join(format!("ceb2pdf_toast_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        ui.invoke_show_reader_toast("已复制".into(), ReaderToastKind::Message);
        advance(clock, 3000);
        export(dir.clone());
        assert!(ui.get_reader_toast_text().starts_with("正在导出"));
        // Hold back the worker's completion event to simulate a long export.
        advance(clock, 10_000);
        assert!(ui.get_reader_toast_visible());
        until(&|| ui.get_reader_toast_has_output());
        assert_eq!(ui.get_reader_toast_text(), "已导出：03_edu_canteen.pdf");
        std::fs::remove_file(dir.join("03_edu_canteen.pdf")).unwrap();
        std::fs::remove_dir(dir).unwrap();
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
            ui.get_reader_pages()
                .row_data(p)
                .is_some_and(|row| row.has_image)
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

        // Return to the current document before the next open completion reaches Slint.
        let active = ui.get_reader_active_tab_id();
        reader.open_paths(vec![sample_path()], None);
        let background = ui.get_reader_active_tab_id();
        assert_ne!(active, background);
        assert_eq!(ui.get_reader_thumbs().row_count(), 0);
        reader.switch_tab(active);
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
