//! Publish cached page and thumbnail images to Slint on the UI thread.
use super::render_plan::{PageWindow, hydrate_and_plan_renders};
use super::render_worker::{PageRenderKey, RenderWorkerPool};
use super::{AppWindow, ReaderPageSlot, ReaderState, ReaderTab, ReaderThumbItem, ReaderUiModels};
use slint::{Image, Model};

pub(super) fn make_page_slot(
    st: &ReaderState,
    tab: &ReaderTab,
    idx: usize,
    in_retain: bool,
) -> ReaderPageSlot {
    let (dw, dh) = tab.page_display_size(idx);
    let scale = tab.base_scale() * st.dpi_scale;
    let key = PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
    let failed = st.failed_pages.contains(&key);
    let img_opt = if in_retain && !failed {
        st.active_displayed_images
            .get(idx)
            .and_then(|o| o.as_ref())
            .cloned()
            .map(Image::from_rgba8_premultiplied)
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

pub(super) fn rebuild_active_pages_model(
    ui: &AppWindow,
    st: &mut ReaderState,
    models: &ReaderUiModels,
) {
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
    let window = PageWindow::new(&tab, doc, st.viewport_h, st.dpi_scale);
    st.last_retain_window = Some((tab.id, window.start, window.end));
    st.active_displayed_images[..window.start].fill(None);
    st.active_displayed_images[window.end + 1..].fill(None);

    let mut max_w = 0.0f32;
    let slots: Vec<ReaderPageSlot> = (0..count)
        .map(|idx| {
            let in_retain = (window.start..=window.end).contains(&idx);
            let slot = make_page_slot(st, &tab, idx, in_retain);
            max_w = max_w.max(slot.display_width);
            slot
        })
        .collect();
    ui.set_reader_max_page_width(max_w);
    // Resetting the whole model temporarily collapses the Flickable to zero height,
    // clamping the requested scroll position back to page one on zoom/rotation.
    if models.pages.row_count() == count {
        for (idx, slot) in slots.into_iter().enumerate() {
            models.pages.set_row_data(idx, slot);
        }
    } else {
        models.pages.set_vec(slots);
    }
}

pub(super) fn rebuild_active_thumbs_model(st: &ReaderState, models: &ReaderUiModels) {
    let Some(tab) = st.active_tab() else {
        return;
    };
    let Some(ref doc) = tab.doc else {
        return;
    };
    let items: Vec<_> = (0..doc.page_count())
        .map(|idx| make_thumb_item(st, idx))
        .collect();
    models.thumbs.set_vec(items);
}

fn make_thumb_item(st: &ReaderState, idx: usize) -> ReaderThumbItem {
    let image = st.active_thumb_images[idx]
        .clone()
        .map(Image::from_rgba8_premultiplied);
    ReaderThumbItem {
        page_number: (idx + 1) as i32,
        has_image: image.is_some(),
        thumb_image: image.unwrap_or_default(),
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
        st.active_thumb_images.fill(None);
        st.last_retain_window = None;
    }
    let include_thumbs = update != RenderUpdate::Pages;
    let Some(plan) = hydrate_and_plan_renders(st, include_thumbs) else {
        return;
    };

    pool.submit_high_batch(plan.high_jobs);
    if include_thumbs {
        pool.submit_thumbs_for_doc(plan.doc_id, plan.thumb_jobs);
    }

    if update == RenderUpdate::Rebuild {
        // Rotation changes the geometry of every page, including offscreen rows.
        // A partial cache hit must also clear rows from the previous colour mode.
        rebuild_active_pages_model(ui, st, models);
        rebuild_active_thumbs_model(st, models);
        return;
    }
    if let Some(tab) = st.active_tab() {
        let (rs, re) = plan.retain_window;
        for idx in plan.dirty_page_rows {
            let in_retain = (rs..=re).contains(&idx);
            models.update_page_row(idx, make_page_slot(st, tab, idx, in_retain));
        }
    }

    for idx in plan.dirty_thumb_rows {
        models.update_thumb_row(idx, make_thumb_item(st, idx));
    }
}
