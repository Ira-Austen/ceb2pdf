use std::sync::Arc;
use std::thread;

use super::ReaderManager;
use crate::ReaderToastKind;

impl ReaderManager {
    pub fn copy_current_page_text(&self) {
        self.copy_current_page_with(|text| arboard::Clipboard::new()?.set_text(text));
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
