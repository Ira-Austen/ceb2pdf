//! Select visible pages first, then prefetch only as many neighbours as fit.
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::render_worker::{HIGH_RES_BUDGET_BYTES, PageRenderKey, RenderJob};
use super::thumbnails::plan_thumbnails;
use super::{LoadedDocument, ReaderState, ReaderTab};

const PREFETCH_RADIUS: usize = 2;

impl ReaderState {
    pub(super) fn activate_tab(&mut self, id: i32) {
        // A late prefetch can evict visible pixels from the LRU while Slint still shows them.
        // Refresh only the visible pages before the incoming tab replaces the display slots.
        if id != self.active_tab_id
            && self.active_displayed_doc_id == self.active_tab_id
            && let Some(tab) = self.active_tab()
        {
            let (first, last, _) = tab.visible_page_range(tab.scroll_y, self.viewport_h);
            if let Some(visible) = self.active_displayed_images.get(first..=last) {
                for (key, pixels) in visible.iter().flatten() {
                    self.page_cache.insert(*key, pixels.clone());
                }
            }
        }
        self.active_tab_id = id;
        self.last_retain_window = None;
    }
}

pub(super) struct PageWindow {
    pub first: usize,
    pub last: usize,
    pub start: usize,
    pub end: usize,
}

impl PageWindow {
    pub fn new(tab: &ReaderTab, doc: &LoadedDocument, viewport_h: f32, dpi_scale: f32) -> Self {
        let (first, last, _) = tab.visible_page_range(tab.scroll_y, viewport_h);
        let scale = tab.base_scale() * dpi_scale;
        let page_bytes = |idx| {
            let (w, h, _) = doc.render_size(idx, tab.rotation_deg, scale);
            usize::from(w) * usize::from(h) * 4
        };
        // Never drop or downsample a visible page, even on unusually large displays.
        let mut remaining = HIGH_RES_BUDGET_BYTES;
        for idx in first..=last {
            remaining = remaining.saturating_sub(page_bytes(idx));
        }
        let (mut start, mut end) = (first, last);
        for _ in 0..PREFETCH_RADIUS {
            if end + 1 < doc.page_count() {
                let bytes = page_bytes(end + 1);
                if bytes <= remaining {
                    end += 1;
                    remaining -= bytes;
                }
            }
            if start > 0 {
                let bytes = page_bytes(start - 1);
                if bytes <= remaining {
                    start -= 1;
                    remaining -= bytes;
                }
            }
        }
        Self {
            first,
            last,
            start,
            end,
        }
    }

    fn render_order(&self) -> impl Iterator<Item = usize> {
        (self.first..=self.last)
            .chain(self.last + 1..=self.end)
            .chain((self.start..self.first).rev())
    }
}

pub(super) struct RenderPlan {
    pub high_jobs: Vec<RenderJob>,
    pub thumb_jobs: Vec<RenderJob>,
    pub dirty_page_rows: Vec<usize>,
    pub dirty_thumb_rows: std::ops::Range<usize>,
    pub retain_window: (usize, usize),
    pub window_changed: bool,
}

pub(super) fn hydrate_and_plan_renders(
    st: &mut ReaderState,
    include_thumbs: bool,
) -> Option<RenderPlan> {
    let tab = st.tabs.iter().find(|t| t.id == st.active_tab_id)?;
    let doc = tab.doc.as_ref()?;
    let count = doc.page_count();
    if count == 0 {
        return None;
    }

    let scale = tab.base_scale() * st.dpi_scale;
    let cur_scale_q = PageRenderKey::quantize_scale(scale);
    if st.active_displayed_doc_id != tab.id || st.active_displayed_images.len() != count {
        st.active_displayed_doc_id = tab.id;
        st.active_displayed_scale_q = cur_scale_q;
        st.active_displayed_images = vec![None; count];
        st.thumb_window = Default::default();
        st.last_retain_window = None;
    } else if st.active_displayed_scale_q != cur_scale_q {
        st.active_displayed_scale_q = cur_scale_q;
        st.active_displayed_images.fill(None);
        st.last_retain_window = None;
    }

    let window = PageWindow::new(tab, doc, st.viewport_h, st.dpi_scale);
    let previous = st
        .last_retain_window
        .replace((tab.id, window.start, window.end));
    let window_changed = previous != Some((tab.id, window.start, window.end));
    let mut dirty_page_rows = Vec::new();
    if let Some((_, start, end)) = previous {
        let clamped_end = end.min(st.active_displayed_images.len().saturating_sub(1));
        if start <= clamped_end {
            for (offset, slot) in st.active_displayed_images[start..=clamped_end]
                .iter_mut()
                .enumerate()
            {
                let idx = start + offset;
                if !(window.start..=window.end).contains(&idx) {
                    *slot = None;
                    dirty_page_rows.push(idx);
                }
            }
        }
    }

    let generation = tab.gen_token.load(Ordering::Relaxed);
    let mut high_jobs = Vec::new();
    for idx in window.render_order() {
        let entering = !previous.is_some_and(|(_, start, end)| (start..=end).contains(&idx));
        let key =
            PageRenderKey::from_params(tab.id, idx, scale, tab.rotation_deg, tab.eye_care_mode);
        let slot = &mut st.active_displayed_images[idx];
        let mut changed = entering;
        if !st.failed_pages.contains(&key) {
            if let Some(pm) = st.page_cache.get(&key) {
                if slot.as_ref().is_none_or(|(shown, _)| *shown != key) {
                    *slot = Some((key, pm));
                    changed = true;
                }
            } else if let Some((shown, pm)) = slot
                && *shown == key
            {
                // Only reuse evicted pixels at their original scale, rotation and color mode.
                st.page_cache.insert(key, pm.clone());
            } else {
                high_jobs.push(RenderJob::Page {
                    key,
                    doc: Arc::clone(doc),
                    scale,
                    generation,
                    gen_token: Arc::clone(&tab.gen_token),
                });
            }
        }
        if changed {
            dirty_page_rows.push(idx);
        }
    }

    let (thumb_jobs, dirty_thumb_rows) = if include_thumbs {
        plan_thumbnails(st)
    } else {
        (Vec::new(), 0..0)
    };

    Some(RenderPlan {
        high_jobs,
        thumb_jobs,
        dirty_page_rows,
        dirty_thumb_rows,
        retain_window: (window.start, window.end),
        window_changed,
    })
}
