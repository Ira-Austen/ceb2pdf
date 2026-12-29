//! The sidebar scrolls independently of the document. Keep a small slice of its
//! rows in Slint, with page numbers and scrollbar geometry relative to the book.
use std::ops::Range;
use std::sync::Arc;

use slint::{Image, Model};

use super::render_worker::{RenderJob, RenderWorkerPool, ThumbRenderKey};
use super::{
    ReaderManager, ReaderState, ReaderThumbItem, ReaderUiModels, RenderedPixmap,
    THUMB_MAX_WIDTH_PX, with_ui_models,
};

const MIN_SCREEN_ROWS: usize = 4;

#[derive(Default)]
pub(super) struct ThumbnailWindow {
    visible: Range<usize>,
    pub retained: Range<usize>,
    /// Indexed relative to the first retained page.
    pub images: Vec<Option<RenderedPixmap>>,
}

fn retained_rows(visible: &Range<usize>, count: usize) -> Range<usize> {
    // One screen on either side. Shift unused space at the ends toward the book.
    let screen = visible.len().max(MIN_SCREEN_ROWS);
    let len = (3 * screen).min(count);
    let start = visible.start.saturating_sub(screen).min(count - len);
    start..start + len
}

pub(super) fn plan_thumbnails(st: &mut ReaderState) -> (Vec<RenderJob>, Range<usize>) {
    let active = st
        .tabs
        .iter()
        .find(|t| t.id == st.active_tab_id && st.sidebar_open && t.sidebar_tab == 0);
    let Some((tab, doc)) = active.and_then(|t| t.doc.as_ref().map(|d| (t, d))) else {
        st.thumb_window = ThumbnailWindow::default();
        return (Vec::new(), 0..0);
    };

    let count = doc.page_count();
    let visible = if st.thumb_window.visible.is_empty() {
        let current = tab
            .current_page
            .saturating_sub(1)
            .min(count.saturating_sub(1));
        current..(current + 1).min(count)
    } else {
        st.thumb_window.visible.clone()
    };
    let rows = retained_rows(&visible, count);
    let previous = &st.thumb_window.retained;
    let mut slots = vec![None; rows.len()];
    let mut jobs = Vec::new();
    for idx in visible
        .clone()
        .chain(visible.end..rows.end)
        .chain((rows.start..visible.start).rev())
    {
        let key = ThumbRenderKey {
            doc_id: tab.id,
            page_idx: idx,
            rotation_deg: tab.rotation_deg % 360,
            eye_care_mode: tab.eye_care_mode,
        };
        let cached = st.thumb_cache.get(&key).or_else(|| {
            let offset = idx.checked_sub(previous.start)?;
            st.thumb_window.images.get(offset)?.clone()
        });
        if cached.is_some() {
            slots[idx - rows.start] = cached;
        } else {
            jobs.push(RenderJob::Thumb {
                key,
                doc: Arc::clone(doc),
                max_width_px: THUMB_MAX_WIDTH_PX,
            });
        }
    }
    st.thumb_window.images = slots;
    st.thumb_window.retained = rows.clone();
    (jobs, rows)
}

pub(super) fn publish_thumbnails(
    st: &ReaderState,
    models: &ReaderUiModels,
    pool: &RenderWorkerPool,
    jobs: Vec<RenderJob>,
    rows: Range<usize>,
) {
    pool.submit_thumbs(jobs);
    let items: Vec<_> = rows
        .zip(&st.thumb_window.images)
        .map(|(idx, slot)| ReaderThumbItem {
            page_number: (idx + 1) as i32,
            has_image: slot.is_some(),
            thumb_image: slot
                .clone()
                .map(Image::from_rgba8_premultiplied)
                .unwrap_or_default(),
        })
        .collect();
    if models.thumbs.row_count() == items.len() {
        for (i, item) in items.into_iter().enumerate() {
            models.thumbs.set_row_data(i, item);
        }
    } else {
        models.thumbs.set_vec(items);
    }
}

impl ReaderState {
    pub(super) fn receive_thumbnail(&mut self, key: ThumbRenderKey, pixmap: RenderedPixmap) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == key.doc_id) else {
            return;
        };
        // Reject stale rotation / eye-care renders before inserting into the LRU cache.
        if tab.rotation_deg % 360 != key.rotation_deg || tab.eye_care_mode != key.eye_care_mode {
            return;
        }
        self.thumb_cache.insert(key, pixmap.clone());
        if self.active_tab_id != key.doc_id
            || self.active_displayed_doc_id != key.doc_id
            || !self.thumb_window.retained.contains(&key.page_idx)
        {
            return;
        }
        let row = key.page_idx - self.thumb_window.retained.start;
        self.thumb_window.images[row] = Some(pixmap.clone());
        with_ui_models(|_, thumbs| {
            if row < thumbs.row_count() {
                thumbs.set_row_data(
                    row,
                    ReaderThumbItem {
                        page_number: (key.page_idx + 1) as i32,
                        has_image: true,
                        thumb_image: Image::from_rgba8_premultiplied(pixmap),
                    },
                );
            }
        });
    }
}

impl ReaderManager {
    pub(super) fn refresh_thumbnails(&self, st: &mut ReaderState) {
        let (jobs, rows) = plan_thumbnails(st);
        publish_thumbnails(st, &self.models, &self.pool, jobs, rows);
    }

    pub(super) fn thumbnail_viewport_changed(&self, id: i32, top: f32, bottom: f32) {
        if !top.is_finite() || !bottom.is_finite() || bottom <= top {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let Some(tab) = st.active_tab() else { return };
        if id != tab.id || !st.sidebar_open || tab.sidebar_tab != 0 {
            return;
        }
        let Some(doc) = &tab.doc else { return };
        let visible = top.floor() as usize..(bottom.ceil() as usize).min(doc.page_count());
        if visible.is_empty() || visible == st.thumb_window.visible {
            return;
        }
        let rows = retained_rows(&visible, doc.page_count());
        st.thumb_window.visible = visible;
        if rows != st.thumb_window.retained {
            self.refresh_thumbnails(&mut st);
        }
    }
}
