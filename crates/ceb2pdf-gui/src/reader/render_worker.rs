//! Background priority render pool with generation-based cancellation and strict LRU byte budgets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::document::{LoadedDocument, RenderScratch, RenderedPixmap};

/// Budget for high-resolution page bitmaps (64 MiB).
pub const HIGH_RES_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Budget for sidebar thumbnail bitmaps (24 MiB).
pub const THUMB_BUDGET_BYTES: usize = 24 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageRenderKey {
    pub doc_id: i32,
    pub page_idx: usize,
    /// Render scale quantized to integer hundredths (e.g. `125` = `1.25x`).
    pub scale_q: u32,
    pub rotation_deg: u16,
    /// `0 = PaperWhite`, `1 = WarmSepia`, `2 = DarkInvert`.
    pub eye_care_mode: u8,
}

impl PageRenderKey {
    pub fn quantize_scale(scale: f32) -> u32 {
        (scale.clamp(0.08, 6.0) * 100.0).round() as u32
    }

    pub fn from_params(
        doc_id: i32,
        page_idx: usize,
        scale: f32,
        rotation_deg: u16,
        eye_care_mode: u8,
    ) -> Self {
        Self {
            doc_id,
            page_idx,
            scale_q: Self::quantize_scale(scale),
            rotation_deg: rotation_deg % 360,
            eye_care_mode: eye_care_mode.min(2),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThumbRenderKey {
    pub doc_id: i32,
    pub page_idx: usize,
    pub rotation_deg: u16,
    pub eye_care_mode: u8,
}

/// Byte-budgeted LRU cache backed by a `HashMap` + recency `VecDeque`.
pub struct LruPixmapCache<K: Eq + std::hash::Hash + Clone> {
    budget_bytes: usize,
    used_bytes: usize,
    entries: HashMap<K, RenderedPixmap>,
    order: VecDeque<K>,
}

impl<K: Eq + std::hash::Hash + Clone> LruPixmapCache<K> {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            used_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn get(&mut self, key: &K) -> Option<RenderedPixmap> {
        let val = self.entries.get(key).cloned()?;
        self.touch(key);
        Some(val)
    }

    pub fn insert(&mut self, key: K, pixmap: RenderedPixmap) {
        let bytes = pixmap.as_bytes().len();
        if let Some(old) = self.entries.insert(key.clone(), pixmap) {
            self.used_bytes = self.used_bytes.saturating_sub(old.as_bytes().len());
            self.order.retain(|k| k != &key);
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.order.push_back(key);

        while self.used_bytes > self.budget_bytes && self.order.len() > 1 {
            if let Some(oldest_key) = self.order.pop_front()
                && let Some(removed) = self.entries.remove(&oldest_key)
            {
                self.used_bytes = self.used_bytes.saturating_sub(removed.as_bytes().len());
            }
        }
    }

    pub fn remove_matching(&mut self, pred: impl Fn(&K) -> bool) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|k, pm| {
            if pred(k) {
                removed_bytes = removed_bytes.saturating_add(pm.as_bytes().len());
                false
            } else {
                true
            }
        });
        if removed_bytes > 0 {
            self.used_bytes = self.used_bytes.saturating_sub(removed_bytes);
            self.order.retain(|k| !pred(k));
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    fn touch(&mut self, key: &K) {
        self.order.retain(|k| k != key);
        self.order.push_back(key.clone());
    }
}

pub enum RenderJob {
    Page {
        key: PageRenderKey,
        doc: Arc<LoadedDocument>,
        scale: f32,
        generation: u64,
        gen_token: Arc<AtomicU64>,
    },
    Thumb {
        key: ThumbRenderKey,
        doc: Arc<LoadedDocument>,
        max_width_px: f32,
    },
}

pub enum RenderEvent {
    PageReady {
        key: PageRenderKey,
        pixmap: RenderedPixmap,
    },
    ThumbReady {
        key: ThumbRenderKey,
        pixmap: RenderedPixmap,
    },
    Failed {
        key: PageRenderKey,
        error: String,
    },
}

struct QueueState {
    high_priority: VecDeque<RenderJob>,
    low_priority: VecDeque<RenderJob>,
    in_flight_pages: HashSet<PageRenderKey>,
    in_flight_thumbs: HashSet<ThumbRenderKey>,
    shutdown: bool,
}

struct InFlightGuard {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    page_key: Option<PageRenderKey>,
    thumb_key: Option<ThumbRenderKey>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut q) = self.shared.0.lock() {
            if let Some(k) = self.page_key {
                q.in_flight_pages.remove(&k);
            }
            if let Some(k) = self.thumb_key {
                q.in_flight_thumbs.remove(&k);
                // Only one worker renders thumbnails at a time; wake a waiting worker
                // when another thumbnail is queued.
                if q.in_flight_thumbs.is_empty() && !q.low_priority.is_empty() {
                    self.shared.1.notify_one();
                }
            }
        }
    }
}

pub struct RenderWorkerPool {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl RenderWorkerPool {
    pub fn spawn<F>(threads: usize, on_event: F) -> Self
    where
        F: Fn(RenderEvent) + Send + Sync + 'static,
    {
        let shared = Arc::new((
            Mutex::new(QueueState {
                high_priority: VecDeque::new(),
                low_priority: VecDeque::new(),
                in_flight_pages: HashSet::new(),
                in_flight_thumbs: HashSet::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let cb = Arc::new(on_event);
        let worker_count = threads.clamp(1, 2);
        let mut handles = Vec::with_capacity(worker_count);

        for idx in 0..worker_count {
            let s = Arc::clone(&shared);
            let cb_t = Arc::clone(&cb);
            let handle = thread::Builder::new()
                .name(format!("ceb-render-{idx}"))
                .spawn(move || {
                    let mut scratch = RenderScratch::default();
                    loop {
                        let job = {
                            let (lock, cvar) = &*s;
                            let mut q = match lock.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            while q.high_priority.is_empty()
                                && (q.low_priority.is_empty() || !q.in_flight_thumbs.is_empty())
                                && !q.shutdown
                            {
                                q = match cvar.wait(q) {
                                    Ok(g) => g,
                                    Err(_) => return,
                                };
                            }
                            if q.shutdown {
                                break;
                            }
                            let picked = q.high_priority.pop_front().or_else(|| {
                                if q.in_flight_thumbs.is_empty() {
                                    q.low_priority.pop_front()
                                } else {
                                    None
                                }
                            });
                            if let Some(ref j) = picked {
                                match j {
                                    RenderJob::Page { key, .. } => {
                                        q.in_flight_pages.insert(*key);
                                    }
                                    RenderJob::Thumb { key, .. } => {
                                        q.in_flight_thumbs.insert(*key);
                                    }
                                }
                            }
                            picked
                        };

                        let Some(job) = job else {
                            continue;
                        };

                        match job {
                            RenderJob::Page {
                                key,
                                doc,
                                scale,
                                generation,
                                gen_token,
                            } => {
                                let _guard = InFlightGuard {
                                    shared: Arc::clone(&s),
                                    page_key: Some(key),
                                    thumb_key: None,
                                };
                                if gen_token.load(Ordering::Relaxed) != generation {
                                    continue;
                                }
                                let bg = eye_care_bg_rgba(key.eye_care_mode);
                                match doc.render_page_with_scratch(
                                    key.doc_id,
                                    key.page_idx,
                                    scale,
                                    key.rotation_deg,
                                    bg,
                                    &mut scratch,
                                ) {
                                    Ok(mut pm) => {
                                        if key.eye_care_mode == 2 {
                                            apply_dark_eye_care(&mut pm);
                                        }
                                        // Always deliver a completed bitmap for this exact key so
                                        // newer generations deduplicated by `in_flight_pages`
                                        // never stall on "rendering...".
                                        cb_t(RenderEvent::PageReady { key, pixmap: pm });
                                    }
                                    Err(e) => {
                                        if gen_token.load(Ordering::Relaxed) == generation {
                                            cb_t(RenderEvent::Failed {
                                                key,
                                                error: format!("{:#}", e),
                                            });
                                        }
                                    }
                                }
                            }
                            RenderJob::Thumb {
                                key,
                                doc,
                                max_width_px,
                            } => {
                                let _guard = InFlightGuard {
                                    shared: Arc::clone(&s),
                                    page_key: None,
                                    thumb_key: Some(key),
                                };
                                let (pw, _ph) =
                                    doc.page_size_rotated(key.page_idx, key.rotation_deg);
                                let scale = (max_width_px / pw.max(1.0)).clamp(0.08, 0.5);
                                let bg = eye_care_bg_rgba(key.eye_care_mode);
                                match doc.render_page_with_scratch(
                                    key.doc_id,
                                    key.page_idx,
                                    scale,
                                    key.rotation_deg,
                                    bg,
                                    &mut scratch,
                                ) {
                                    Ok(mut pm) => {
                                        if key.eye_care_mode == 2 {
                                            apply_dark_eye_care(&mut pm);
                                        }
                                        cb_t(RenderEvent::ThumbReady { key, pixmap: pm });
                                    }
                                    Err(e) => {
                                        log_warn!(
                                            "render",
                                            "thumb doc={} page={} failed: {:#}",
                                            key.doc_id,
                                            key.page_idx + 1,
                                            e
                                        );
                                    }
                                }
                            }
                        }
                    }
                })
                .expect("failed to spawn render worker thread");
            handles.push(handle);
        }

        Self { shared, handles }
    }

    pub fn submit_high_batch(&self, jobs: Vec<RenderJob>) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.high_priority.clear();
            let mut seen = HashSet::new();
            for j in jobs {
                if let RenderJob::Page { key, .. } = &j
                    && (q.in_flight_pages.contains(key) || !seen.insert(*key))
                {
                    continue;
                }
                q.high_priority.push_back(j);
            }
            if !q.high_priority.is_empty() {
                cvar.notify_all();
            }
        }
    }

    pub fn submit_thumbs(&self, jobs: Vec<RenderJob>) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            // Only the active sidebar can request thumbnails.
            q.low_priority.clear();
            let mut seen = HashSet::new();
            for j in jobs {
                if let RenderJob::Thumb { key, .. } = &j
                    && (q.in_flight_thumbs.contains(key) || !seen.insert(*key))
                {
                    continue;
                }
                q.low_priority.push_back(j);
            }
            if !q.low_priority.is_empty() {
                cvar.notify_all();
            }
        }
    }

    pub fn clear_for_doc(&self, doc_id: i32) {
        let (lock, _cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.high_priority.retain(|j| job_doc_id(j) != doc_id);
            q.low_priority.retain(|j| job_doc_id(j) != doc_id);
        }
    }
}

impl Drop for RenderWorkerPool {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            cvar.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn job_doc_id(job: &RenderJob) -> i32 {
    match job {
        RenderJob::Page { key, .. } => key.doc_id,
        RenderJob::Thumb { key, .. } => key.doc_id,
    }
}

pub fn eye_care_bg_rgba(eye_care_mode: u8) -> [u8; 4] {
    match eye_care_mode {
        1 => [249, 243, 227, 255], // warm sepia paper
        _ => [255, 255, 255, 255], // crisp white (inverted in place for dark mode)
    }
}

struct DarkLuts {
    inv_r: [u8; 256],
    inv_g: [u8; 256],
    inv_b: [u8; 256],
    red_r: [u8; 256],
    red_gb: [u8; 256],
}

const fn build_dark_luts() -> DarkLuts {
    let mut inv_r = [0u8; 256];
    let mut inv_g = [0u8; 256];
    let mut inv_b = [0u8; 256];
    let mut red_r = [0u8; 256];
    let mut red_gb = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let inv = 255 - i;
        // Exact integer rounding matching `(base + (255 - c) / 255 * span).round()`.
        inv_r[i] = (30 + (inv * 196 + 127) / 255) as u8;
        inv_g[i] = (32 + (inv * 197 + 127) / 255) as u8;
        inv_b[i] = (38 + (inv * 198 + 127) / 255) as u8;
        let rr = (i * 92 + 50) / 100 + 20;
        red_r[i] = if rr > 255 { 255 } else { rr as u8 };
        let rgb = (i * 85 + 50) / 100 + 12;
        red_gb[i] = if rgb > 255 { 255 } else { rgb as u8 };
        i += 1;
    }
    DarkLuts {
        inv_r,
        inv_g,
        inv_b,
        red_r,
        red_gb,
    }
}

const DARK_LUTS: DarkLuts = build_dark_luts();

/// Smart dark-mode reading transform for premultiplied RGBA8:
/// - Inverts neutral/dark ink and white paper to soft dark-charcoal `#1E2026` with crisp light text;
/// - Preserves high-saturation red official seals / red letterheads so stamps stay unmistakably red.
pub fn apply_dark_eye_care(pm: &mut RenderedPixmap) {
    let DarkLuts {
        inv_r,
        inv_g,
        inv_b,
        red_r,
        red_gb,
    } = &DARK_LUTS;
    for px in pm.make_mut_bytes().as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 255 {
            let r = px[0];
            let g = px[1];
            let b = px[2];
            // Exact integer form of `r > g * 1.45 + 18.0 && r > b * 1.45 + 18.0`.
            let ri = u32::from(r) * 20;
            if ri > u32::from(g) * 29 + 360 && ri > u32::from(b) * 29 + 360 {
                px[0] = red_r[r as usize];
                px[1] = red_gb[g as usize];
                px[2] = red_gb[b as usize];
            } else {
                px[0] = inv_r[r as usize];
                px[1] = inv_g[g as usize];
                px[2] = inv_b[b as usize];
            }
            continue;
        }
        if a == 0 {
            continue;
        }
        let af = a as f32 / 255.0;
        let max_a = a as f32;
        // Unpremultiply RGB before red-seal detection and paper inversion.
        let r = (px[0] as f32 / af).min(255.0);
        let g = (px[1] as f32 / af).min(255.0);
        let b = (px[2] as f32 / af).min(255.0);
        let is_red_accent = r > g * 1.45 + 18.0 && r > b * 1.45 + 18.0;
        if is_red_accent {
            px[0] = ((r * 0.92 + 20.0).min(255.0) * af)
                .round()
                .clamp(0.0, max_a) as u8;
            px[1] = ((g * 0.85 + 12.0).min(255.0) * af)
                .round()
                .clamp(0.0, max_a) as u8;
            px[2] = ((b * 0.85 + 12.0).min(255.0) * af)
                .round()
                .clamp(0.0, max_a) as u8;
            continue;
        }
        // Soft inversion: white (255) -> #1E2026 (30,32,38), black (0) -> #E2E5EC (226,229,236).
        let nr = ((255.0 - r) / 255.0).clamp(0.0, 1.0);
        let ng = ((255.0 - g) / 255.0).clamp(0.0, 1.0);
        let nb = ((255.0 - b) / 255.0).clamp(0.0, 1.0);
        px[0] = ((30.0 + nr * 196.0) * af).round().clamp(0.0, max_a) as u8;
        px[1] = ((32.0 + ng * 197.0) * af).round().clamp(0.0, max_a) as u8;
        px[2] = ((38.0 + nb * 198.0) * af).round().clamp(0.0, max_a) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_pixmap(bytes: usize) -> RenderedPixmap {
        RenderedPixmap::clone_from_slice(&vec![255u8; bytes], 1, (bytes / 4) as u32)
    }

    #[test]
    fn lru_cache_evicts_oldest_and_respects_budget() {
        let mut cache = LruPixmapCache::new(100);
        cache.insert(1u32, dummy_pixmap(40));
        cache.insert(2u32, dummy_pixmap(40));
        // Touch key 1 so key 2 becomes oldest.
        assert!(cache.get(&1).is_some());
        cache.insert(3u32, dummy_pixmap(40));
        assert_eq!(cache.used_bytes(), 80);
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&2).is_none());
        assert!(cache.get(&3).is_some());
        cache.remove_matching(|k| *k == 1);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 40);
    }

    #[test]
    fn dark_eye_care_inverts_paper_and_preserves_red_seal() {
        let mut pm = RenderedPixmap::clone_from_slice(
            &[
                255u8, 255, 255, 255, // white paper
                0, 0, 0, 255, // black ink
                220, 24, 24, 255, // red seal
            ],
            3,
            1,
        );
        apply_dark_eye_care(&mut pm);
        let pixels = pm.as_bytes();
        // White paper becomes dark charcoal.
        assert!(pixels[0] < 50 && pixels[1] < 50 && pixels[2] < 50);
        // Black ink becomes bright light gray.
        assert!(pixels[4] > 200 && pixels[5] > 200 && pixels[6] > 200);
        // Red seal stays predominantly red.
        assert!(pixels[8] > 180 && pixels[9] < 60 && pixels[10] < 60);
    }

    #[test]
    fn dark_eye_care_handles_semitransparent_premultiplied_pixels() {
        // 50% alpha white (premul: 128,128,128,128) and 50% alpha red (premul: 112,12,12,128).
        let mut pm =
            RenderedPixmap::clone_from_slice(&[128u8, 128, 128, 128, 112, 12, 12, 128], 2, 1);
        apply_dark_eye_care(&mut pm);
        let pixels = pm.as_bytes();
        // Semi-transparent white inverts to ~50% dark charcoal (#1E2026 * 0.5 ≈ 15,16,19).
        assert!(pixels[0] < 25 && pixels[1] < 25 && pixels[2] < 25);
        assert_eq!(pixels[3], 128);
        // Semi-transparent red stays strictly <= alpha and red-dominant.
        assert!(pixels[4] > 90 && pixels[4] <= 128);
        assert!(pixels[5] < 30 && pixels[6] < 30);
        assert_eq!(pixels[7], 128);
    }

    #[test]
    fn dark_eye_care_lut_matches_float_formula_for_opaque_pixels() {
        let DarkLuts {
            inv_r,
            inv_g,
            inv_b,
            red_r,
            red_gb,
        } = &DARK_LUTS;
        for c in 0u8..=255 {
            let cf = c as f32;
            let nr = (255.0 - cf) / 255.0;
            assert!((inv_r[c as usize] as i32 - (30.0 + nr * 196.0).round() as i32).abs() <= 1);
            assert!((inv_g[c as usize] as i32 - (32.0 + nr * 197.0).round() as i32).abs() <= 1);
            assert!((inv_b[c as usize] as i32 - (38.0 + nr * 198.0).round() as i32).abs() <= 1);
            assert!(
                (red_r[c as usize] as i32 - (cf * 0.92 + 20.0).min(255.0).round() as i32).abs()
                    <= 1
            );
            assert!(
                (red_gb[c as usize] as i32 - (cf * 0.85 + 12.0).min(255.0).round() as i32).abs()
                    <= 1
            );
        }
    }
}
