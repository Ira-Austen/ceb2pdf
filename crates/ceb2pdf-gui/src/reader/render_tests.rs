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

// Drive the real reader callbacks without creating a native window or stealing focus.
mod offscreen {
    use super::*;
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
        for idx in 0..10 {
            reader.goto_page(idx as i32 + 1);
            until(&|| ready(idx) && ready((idx + 1).min(9)));
            let frame = ui.window().take_snapshot().unwrap();
            assert_eq!((frame.width(), frame.height()), (2560, 1760));
            assert!(ready(idx));
            let st = reader.state.lock().unwrap();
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
        ui.hide().unwrap();
    }
}
