//! Publish cached page and thumbnail images to Slint on the UI thread.
//!
//! `models.pages` is virtualized to hold only the active retain window (`window.start..=window.end`),
//! positioned explicitly via `y_offset` inside the `Flickable` content area.

use super::render_plan::{PageWindow, hydrate_and_plan_renders};
use super::render_worker::{PageRenderKey, RenderWorkerPool};
use super::thumbnails::publish_thumbnails;
use super::{AppWindow, ReaderPageSlot, ReaderState, ReaderTab, ReaderUiModels};
use slint::{Image, Model};

pub(super) fn make_page_slot(
    st: &ReaderState,
    tab: &ReaderTab,
    idx: usize,
    in_retain: bool,
) -> ReaderPageSlot {
    let (dw, dh) = tab.page_display_size(idx);
    let y_offset = tab.page_y_offset(idx);
    let scale = tab.base_scale() * st.dpi_scale;
    let key = PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
    let failed = st.failed_pages.contains(&key);
    let img_opt = if in_retain && !failed {
        st.active_displayed_images
            .get(idx)
            .and_then(|o| o.as_ref())
            .map(|(_, pm)| Image::from_rgba8_premultiplied(pm.clone()))
    } else {
        None
    };
    let has_img = img_opt.is_some();
    ReaderPageSlot {
        page_number: (idx + 1) as i32,
        display_width: dw,
        display_height: dh,
        y_offset,
        has_image: has_img,
        page_image: img_opt.unwrap_or_default(),
        is_rendering: in_retain && !has_img && !failed,
        render_failed: failed,
    }
}

pub(super) fn rebuild_active_pages_model(
    ui: &AppWindow,
    st: &mut ReaderState,
    models: &ReaderUiModels,
    preserve_prev_scale: bool,
) {
    let Some(tab) = st.active_tab().cloned() else {
        return;
    };
    let Some(ref doc) = tab.doc else {
        return;
    };
    let count = doc.page_count();
    if count == 0 {
        models.pages.set_vec(Vec::new());
        ui.set_reader_max_page_width(0.0);
        ui.set_reader_canvas_height(0.0);
        return;
    }
    if st.active_displayed_images.len() != count {
        st.active_displayed_images = vec![None; count];
    }

    let scale = tab.base_scale() * st.dpi_scale;
    let cur_scale_q = PageRenderKey::quantize_scale(scale);
    let scale_changed = st.active_displayed_scale_q != cur_scale_q;
    if scale_changed {
        st.active_displayed_scale_q = cur_scale_q;
        if !preserve_prev_scale {
            st.active_displayed_images.fill(None);
        }
    }

    let window = PageWindow::new(&tab, doc, st.viewport_h, st.dpi_scale);
    st.last_retain_window = Some((tab.id, window.start, window.end));
    let len = st.active_displayed_images.len();
    let start = window.start.min(len);
    let end_excl = (window.end + 1).min(len);
    st.active_displayed_images[..start].fill(None);
    st.active_displayed_images[end_excl..].fill(None);

    // Immediately hydrate any cache hits at the target scale so cached zoom levels never flash.
    if scale_changed {
        for idx in start..end_excl {
            let key =
                PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
            if let Some(hit) = st.page_cache.get(&key) {
                st.active_displayed_images[idx] = Some((key, hit));
            }
        }
    }

    let slots: Vec<ReaderPageSlot> = (start..end_excl)
        .map(|idx| make_page_slot(st, &tab, idx, true))
        .collect();
    ui.set_reader_max_page_width(tab.max_page_width());
    ui.set_reader_canvas_height(tab.total_content_height());
    if models.pages.row_count() == slots.len() {
        for (row, slot) in slots.into_iter().enumerate() {
            models.pages.set_row_data(row, slot);
        }
    } else {
        models.pages.set_vec(slots);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderUpdate {
    Pages,
    WithThumbnails,
    Rebuild,
}

pub(super) fn schedule_renders_locked(
    ui: &AppWindow,
    st: &mut ReaderState,
    models: &ReaderUiModels,
    pool: &RenderWorkerPool,
    update: RenderUpdate,
) {
    if update == RenderUpdate::Rebuild {
        st.active_displayed_images.fill(None);
        st.thumb_window.images.fill(None);
        st.last_retain_window = None;
    }
    let include_thumbs = update != RenderUpdate::Pages;
    let Some(plan) = hydrate_and_plan_renders(st, include_thumbs) else {
        // A loading or locked tab has no drawable pages. Drop the old tab's queued work.
        pool.submit_high_batch(Vec::new());
        pool.submit_thumbs(Vec::new());
        return;
    };

    pool.submit_high_batch(plan.high_jobs);
    if include_thumbs {
        publish_thumbnails(st, models, pool, plan.thumb_jobs, plan.dirty_thumb_rows);
    }

    let (rs, re) = plan.retain_window;
    let expected_rows = re.saturating_sub(rs) + 1;
    if update == RenderUpdate::Rebuild
        || plan.window_changed
        || models.pages.row_count() != expected_rows
    {
        rebuild_active_pages_model(ui, st, models, false);
        return;
    }
    if let Some(tab) = st.active_tab() {
        for idx in plan.dirty_page_rows {
            if idx >= rs && idx <= re {
                models.update_page_row(idx - rs, make_page_slot(st, tab, idx, true));
            }
        }
    }
}
