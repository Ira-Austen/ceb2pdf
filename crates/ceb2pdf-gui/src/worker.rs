use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ceb2pdf_core::{ConvertOptions, convert_file_with_options};

#[derive(Debug, Clone)]
pub struct BatchJob {
    pub id: i32,
    pub input_path: PathBuf,
    pub output_dir: Option<PathBuf>,
    pub options: ConvertOptions,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Started {
        id: i32,
    },
    Progress {
        id: i32,
        progress: f32,
        detail: String,
    },
    Finished {
        id: i32,
        written_files: Vec<PathBuf>,
        elapsed_ms: u128,
        summary: String,
        warnings: Vec<String>,
    },
    Failed {
        id: i32,
        error: String,
    },
    Cancelled {
        id: i32,
    },
    BatchDone,
}

pub struct BatchController {
    paused: Arc<AtomicBool>,
    cancelled_ids: Arc<Mutex<HashSet<i32>>>,
}

impl BatchController {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            cancelled_ids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn cancel_task(&self, id: i32) {
        if let Ok(mut set) = self.cancelled_ids.lock() {
            set.insert(id);
        }
    }

    pub fn reset(&self) {
        self.paused.store(false, Ordering::Relaxed);
        if let Ok(mut set) = self.cancelled_ids.lock() {
            set.clear();
        }
    }

    /// Spawn a fixed-size worker pool to execute `jobs` concurrently, invoking `on_event` on each state transition.
    pub fn start_batch<F>(&self, jobs: Vec<BatchJob>, threads: usize, on_event: F)
    where
        F: Fn(WorkerEvent) + Send + Sync + 'static,
    {
        let worker_count = threads.max(1).min(16);
        if let Some(first) = jobs.first() {
            log_info!(
                "worker",
                "batch start: jobs={} threads={} format={:?} stamps={} toc={} norm_fonts={} verify={} docx_breaks={} has_password={}",
                jobs.len(),
                worker_count,
                first.options.format,
                first.options.pdf.embed_stamps,
                first.options.pdf.embed_toc,
                first.options.pdf.normalize_fonts,
                first.options.pdf.verify_streams,
                first.options.docx.preserve_page_breaks,
                first.options.pdf.password.is_some()
            );
        }
        let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
        let paused = Arc::clone(&self.paused);
        let cancelled = Arc::clone(&self.cancelled_ids);
        let callback = Arc::new(on_event);

        thread::spawn(move || {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let q = Arc::clone(&queue);
                let p = Arc::clone(&paused);
                let c = Arc::clone(&cancelled);
                let cb = Arc::clone(&callback);

                handles.push(thread::spawn(move || {
                    loop {
                        while p.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(60));
                        }

                        let job = {
                            let mut guard = match q.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            guard.pop_front()
                        };

                        let Some(job) = job else {
                            break;
                        };

                        let is_cancelled = c
                            .lock()
                            .map(|set| set.contains(&job.id))
                            .unwrap_or(false);
                        if is_cancelled {
                            log_info!("worker", "job id={} cancelled before start", job.id);
                            cb(WorkerEvent::Cancelled { id: job.id });
                            continue;
                        }

                        cb(WorkerEvent::Started { id: job.id });
                        cb(WorkerEvent::Progress {
                            id: job.id,
                            progress: 0.35,
                            detail: "正在解析文档流...".to_string(),
                        });

                        let start = Instant::now();
                        let res = convert_file_with_options(
                            &job.input_path,
                            job.output_dir.as_deref(),
                            &job.options,
                        );
                        let elapsed_ms = start.elapsed().as_millis();

                        let cancelled_after = c
                            .lock()
                            .map(|set| set.contains(&job.id))
                            .unwrap_or(false);
                        if cancelled_after {
                            log_info!("worker", "job id={} cancelled after run ({}ms)", job.id, elapsed_ms);
                            cb(WorkerEvent::Cancelled { id: job.id });
                            continue;
                        }

                        match res {
                            Ok(conv) => {
                                let out_list: Vec<String> = conv
                                    .written_files
                                    .iter()
                                    .map(|p| p.display().to_string())
                                    .collect();
                                log_info!(
                                    "worker",
                                    "job id={} OK in {}ms: input={} pages={} streams={} seals={} toc={} out=[{}]",
                                    job.id,
                                    elapsed_ms,
                                    job.input_path.display(),
                                    conv.stats.page_count,
                                    conv.stats.stream_count,
                                    conv.stats.stamps_embedded,
                                    conv.stats.toc_entries_embedded,
                                    out_list.join(", ")
                                );
                                for (si, pl) in conv.stats.stamp_placements.iter().enumerate() {
                                    log_info!(
                                        "worker",
                                        "  seal[{}] id={} p.{} signer={:?} bmp={}x{} rect=({:.1},{:.1})-({:.1},{:.1}) mb=[{:.1},{:.1},{:.1},{:.1}] pdf=(x={:.2},y={:.2},w={:.2},h={:.2})",
                                        si,
                                        job.id,
                                        pl.page,
                                        pl.signer,
                                        pl.bmp_width,
                                        pl.bmp_height,
                                        pl.rect_left,
                                        pl.rect_top,
                                        pl.rect_right,
                                        pl.rect_bottom,
                                        pl.media_box[0],
                                        pl.media_box[1],
                                        pl.media_box[2],
                                        pl.media_box[3],
                                        pl.pdf_x,
                                        pl.pdf_y,
                                        pl.pdf_w,
                                        pl.pdf_h
                                    );
                                }
                                for w in &conv.warnings {
                                    log_warn!("worker", "job id={} warning: {}", job.id, w);
                                }
                                let mut notes = Vec::new();
                                if conv.stats.stamps_embedded > 0 {
                                    notes.push(format!("已合成 {} 枚红章", conv.stats.stamps_embedded));
                                }
                                if conv.stats.toc_entries_embedded > 0 {
                                    notes.push(format!("已保留 {} 条目录", conv.stats.toc_entries_embedded));
                                }
                                if job.options.pdf.verify_streams {
                                    notes.push(format!(
                                        "流校验通过 ({} Flate / {} JPEG)",
                                        conv.stats.flate_verified, conv.stats.jpeg_verified
                                    ));
                                }
                                cb(WorkerEvent::Finished {
                                    id: job.id,
                                    written_files: conv.written_files,
                                    elapsed_ms,
                                    summary: notes.join(" · "),
                                    warnings: conv.warnings,
                                });
                            }
                            Err(e) => {
                                let msg = format!("{:#}", e);
                                log_error!(
                                    "worker",
                                    "job id={} FAILED in {}ms: input={} error={}",
                                    job.id,
                                    elapsed_ms,
                                    job.input_path.display(),
                                    msg
                                );
                                cb(WorkerEvent::Failed {
                                    id: job.id,
                                    error: msg,
                                });
                            }
                        }
                    }
                }));
            }

            for h in handles {
                let _ = h.join();
            }
            callback(WorkerEvent::BatchDone);
        });
    }
}
