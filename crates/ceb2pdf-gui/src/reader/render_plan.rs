//! Select visible pages first, then prefetch only as many neighbours as fit.
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::render_worker::{HIGH_RES_BUDGET_BYTES, PageRenderKey, RenderJob, ThumbRenderKey};
use super::{LoadedDocument, ReaderState, ReaderTab, THUMB_MAX_WIDTH_PX};

const PREFETCH_RADIUS: usize = 2;

pub(super) struct PageWindow {
    first: usize,
    last: usize,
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
    pub doc_id: i32,
    pub high_jobs: Vec<RenderJob>,
    pub thumb_jobs: Vec<RenderJob>,
    pub dirty_page_rows: Vec<usize>,
    pub dirty_thumb_rows: Vec<usize>,
    pub retain_window: (usize, usize),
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
        st.active_thumb_images = vec![None; count];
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
    let mut dirty_page_rows = Vec::new();
    if let Some((_, start, end)) = previous {
        for (offset, slot) in st.active_displayed_images[start..=end]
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
                if slot.is_none() {
                    *slot = Some(pm);
                    changed = true;
                }
            } else if let Some(pm) = slot {
                // Another tab or a late result evicted this still-visible page.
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

    let mut thumb_jobs = Vec::new();
    let mut dirty_thumb_rows = Vec::new();
    if include_thumbs && st.sidebar_open && tab.sidebar_tab == 0 {
        for (idx, slot) in st.active_thumb_images.iter_mut().enumerate() {
            if slot.is_some() {
                continue;
            }
            let key = ThumbRenderKey {
                doc_id: tab.id,
                page_idx: idx,
                rotation_deg: tab.rotation_deg % 360,
                eye_care_mode: tab.eye_care_mode,
            };
            if let Some(pm) = st.thumb_cache.get(&key) {
                *slot = Some(pm);
                dirty_thumb_rows.push(idx);
                continue;
            }
            thumb_jobs.push(RenderJob::Thumb {
                key,
                doc: Arc::clone(doc),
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
        retain_window: (window.start, window.end),
    })
}
