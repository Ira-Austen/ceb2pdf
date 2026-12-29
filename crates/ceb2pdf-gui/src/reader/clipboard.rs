use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use super::ReaderManager;
use crate::ReaderToastKind;

// Keep the platform clipboard handle alive on the UI thread so Linux X11 clipboard
// ownership survives after copying text (dropping `arboard::Clipboard` immediately clears it).
thread_local! {
    static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

pub(super) fn clear_clipboard_handle() {
    CLIPBOARD.with(|cell| {
        cell.borrow_mut().take();
    });
}

fn write_system_clipboard(text: String) -> Result<(), arboard::Error> {
    CLIPBOARD.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_none() {
            *guard = Some(arboard::Clipboard::new()?);
        }
        match guard.as_mut().unwrap().set_text(text.clone()) {
            Ok(()) => Ok(()),
            Err(_) => {
                // Reconnect once if the display/clipboard session restarted.
                let mut fresh = arboard::Clipboard::new()?;
                fresh.set_text(text)?;
                *guard = Some(fresh);
                Ok(())
            }
        }
    })
}

impl ReaderManager {
    pub fn copy_current_page_text(&self) {
        self.copy_current_page_with(write_system_clipboard);
    }

    pub(super) fn copy_current_page_with(
        &self,
        write_text: impl FnOnce(String) -> Result<(), arboard::Error> + Send + 'static,
    ) {
        let (doc, page_idx) = {
            let st = self.state.lock().unwrap();
            let Some(tab) = st.active_tab() else {
                return;
            };
            let Some(ref doc) = tab.doc else {
                return;
            };
            (Arc::clone(doc), tab.current_page.saturating_sub(1))
        };

        let seq = self.copy_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let copy_seq = Arc::clone(&self.copy_seq);
        let page = page_idx + 1;
        if let Some(ui) = self.ui_weak.upgrade() {
            ui.invoke_show_reader_toast(
                format!("正在提取第 {page} 页文本...").into(),
                ReaderToastKind::Progress,
            );
        }

        let weak_ui = self.ui_weak.clone();
        thread::spawn(move || {
            let text = doc.page_plain_text(page_idx);
            let _ = slint::invoke_from_event_loop(move || {
                // Discard stale extractions if the user triggered a newer copy request.
                if copy_seq.load(Ordering::Relaxed) != seq {
                    return;
                }
                let Some(ui) = weak_ui.upgrade() else {
                    return;
                };
                let message = if text.trim().is_empty() {
                    "当前页未检测到可复制的文本层（可能是扫描件或矢量轮廓）".into()
                } else {
                    let char_count = text.chars().count();
                    match write_text(text) {
                        Ok(()) => format!("已复制第 {page} 页文本（{char_count} 字）").into(),
                        Err(e) => {
                            log_warn!("reader", "clipboard write failed: {}", e);
                            "写入系统剪贴板失败".into()
                        }
                    }
                };
                ui.invoke_show_reader_toast(message, ReaderToastKind::Message);
            });
        });
    }
}
