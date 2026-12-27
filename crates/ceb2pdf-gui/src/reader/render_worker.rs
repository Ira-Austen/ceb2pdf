//! Background priority render pool with generation-based cancellation and strict LRU byte budgets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::document::{LoadedDocument, RenderedPixmap};

/// Budget for high-resolution page bitmaps (128 MiB).
pub const HIGH_RES_BUDGET_BYTES: usize = 128 * 1024 * 1024;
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
    entries: HashMap<K, Arc<RenderedPixmap>>,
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

    pub fn get(&mut self, key: &K) -> Option<Arc<RenderedPixmap>> {
        let val = self.entries.get(key).cloned()?;
        self.touch(key);
        Some(val)
    }

    pub fn insert(&mut self, key: K, pixmap: Arc<RenderedPixmap>) {
        let bytes = pixmap.premul_rgba8.len();
        if let Some(old) = self.entries.insert(key.clone(), pixmap) {
            self.used_bytes = self.used_bytes.saturating_sub(old.premul_rgba8.len());
            self.order.retain(|k| k != &key);
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.order.push_back(key);

        while self.used_bytes > self.budget_bytes && self.order.len() > 1 {
            if let Some(oldest_key) = self.order.pop_front() {
                if let Some(removed) = self.entries.remove(&oldest_key) {
                    self.used_bytes = self.used_bytes.saturating_sub(removed.premul_rgba8.len());
                }
            }
        }
    }

    pub fn remove_matching(&mut self, pred: impl Fn(&K) -> bool) {
        let to_remove: Vec<K> = self.entries.keys().filter(|k| pred(k)).cloned().collect();
        for k in to_remove {
            if let Some(removed) = self.entries.remove(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.premul_rgba8.len());
            }
            self.order.retain(|existing| existing != &k);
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
        generation: u64,
        gen_token: Arc<AtomicU64>,
    },
}

pub enum RenderEvent {
    PageReady {
        key: PageRenderKey,
        pixmap: Arc<RenderedPixmap>,
    },
    ThumbReady {
        key: ThumbRenderKey,
        pixmap: Arc<RenderedPixmap>,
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
                .spawn(move || loop {
                    let job = {
                        let (lock, cvar) = &*s;
                        let mut q = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        while q.high_priority.is_empty() && q.low_priority.is_empty() && !q.shutdown {
                            q = match cvar.wait(q) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if q.shutdown {
                            break;
                        }
                        let picked = q
                            .high_priority
                            .pop_front()
                            .or_else(|| q.low_priority.pop_front());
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
                            match doc.render_page(key.page_idx, scale, key.rotation_deg, bg) {
                                Ok(mut pm) => {
                                    if key.eye_care_mode == 2 {
                                        apply_dark_eye_care(&mut pm);
                                    }
                                    if gen_token.load(Ordering::Relaxed) == generation {
                                        cb_t(RenderEvent::PageReady {
                                            key,
                                            pixmap: Arc::new(pm),
                                        });
                                    }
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
                            generation,
                            gen_token,
                        } => {
                            let _guard = InFlightGuard {
                                shared: Arc::clone(&s),
                                page_key: None,
                                thumb_key: Some(key),
                            };
                            if gen_token.load(Ordering::Relaxed) != generation {
                                continue;
                            }
                            let (pw, _ph) = doc.page_size_rotated(key.page_idx, key.rotation_deg);
                            let scale = (max_width_px / pw.max(1.0)).clamp(0.08, 0.5);
                            let bg = eye_care_bg_rgba(key.eye_care_mode);
                            match doc.render_page(key.page_idx, scale, key.rotation_deg, bg) {
                                Ok(mut pm) => {
                                    if key.eye_care_mode == 2 {
                                        apply_dark_eye_care(&mut pm);
                                    }
                                    if gen_token.load(Ordering::Relaxed) == generation {
                                        cb_t(RenderEvent::ThumbReady {
                                            key,
                                            pixmap: Arc::new(pm),
                                        });
                                    }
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
                if let RenderJob::Page { key, .. } = &j {
                    if q.in_flight_pages.contains(key) || !seen.insert(*key) {
                        continue;
                    }
                }
                q.high_priority.push_back(j);
            }
            if !q.high_priority.is_empty() {
                cvar.notify_all();
            }
        }
    }

    pub fn submit_thumbs_for_doc(&self, doc_id: i32, jobs: Vec<RenderJob>) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.low_priority.retain(|j| job_doc_id(j) != doc_id);
            let mut seen = HashSet::new();
            for j in jobs {
                if let RenderJob::Thumb { key, .. } = &j {
                    if q.in_flight_thumbs.contains(key) || !seen.insert(*key) {
                        continue;
                    }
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

/// Smart dark-mode reading transform for premultiplied RGBA8:
/// - Inverts neutral/dark ink and white paper to soft dark-charcoal `#1E2026` with crisp light text;
/// - Preserves high-saturation red official seals / red letterheads so stamps stay unmistakably red.
pub fn apply_dark_eye_care(pm: &mut RenderedPixmap) {
    for px in pm.premul_rgba8.chunks_exact_mut(4) {
        let a = px[3];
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
            px[0] = ((r * 0.92 + 20.0).min(255.0) * af).round().clamp(0.0, max_a) as u8;
            px[1] = ((g * 0.85 + 12.0).min(255.0) * af).round().clamp(0.0, max_a) as u8;
            px[2] = ((b * 0.85 + 12.0).min(255.0) * af).round().clamp(0.0, max_a) as u8;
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

    fn dummy_pixmap(bytes: usize) -> Arc<RenderedPixmap> {
        Arc::new(RenderedPixmap {
            width: 1,
            height: (bytes / 4).max(1) as u32,
            premul_rgba8: vec![255u8; bytes],
        })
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
        let mut pm = RenderedPixmap {
            width: 3,
            height: 1,
            premul_rgba8: vec![
                255, 255, 255, 255, // white paper
                0, 0, 0, 255, // black ink
                220, 24, 24, 255, // red seal
            ],
        };
        apply_dark_eye_care(&mut pm);
        // White paper becomes dark charcoal.
        assert!(pm.premul_rgba8[0] < 50 && pm.premul_rgba8[1] < 50 && pm.premul_rgba8[2] < 50);
        // Black ink becomes bright light gray.
        assert!(pm.premul_rgba8[4] > 200 && pm.premul_rgba8[5] > 200 && pm.premul_rgba8[6] > 200);
        // Red seal stays predominantly red.
        assert!(pm.premul_rgba8[8] > 180 && pm.premul_rgba8[9] < 60 && pm.premul_rgba8[10] < 60);
    }

    #[test]
    fn dark_eye_care_handles_semitransparent_premultiplied_pixels() {
        // 50% alpha white (premul: 128,128,128,128) and 50% alpha red (premul: 112,12,12,128).
        let mut pm = RenderedPixmap {
            width: 2,
            height: 1,
            premul_rgba8: vec![128, 128, 128, 128, 112, 12, 12, 128],
        };
        apply_dark_eye_care(&mut pm);
        // Semi-transparent white inverts to ~50% dark charcoal (#1E2026 * 0.5 ≈ 15,16,19).
        assert!(pm.premul_rgba8[0] < 25 && pm.premul_rgba8[1] < 25 && pm.premul_rgba8[2] < 25);
        assert_eq!(pm.premul_rgba8[3], 128);
        // Semi-transparent red stays strictly <= alpha and red-dominant.
        assert!(pm.premul_rgba8[4] > 90 && pm.premul_rgba8[4] <= 128);
        assert!(pm.premul_rgba8[5] < 30 && pm.premul_rgba8[6] < 30);
        assert_eq!(pm.premul_rgba8[7], 128);
    }
}
