use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;

use crate::AppWindow;
use crate::dialog::PickOutcome;

/// Execute a native OS file/folder picker on a background thread with re-entrancy protection
/// and marshal the `PickOutcome<T>` back onto the Slint event loop.
pub fn spawn_picker<T, P, H>(
    busy: &Arc<AtomicBool>,
    x11_id: &Arc<AtomicU32>,
    ui_weak: &slint::Weak<AppWindow>,
    picker: P,
    on_outcome: H,
) where
    T: Send + 'static,
    P: FnOnce(Option<u32>) -> PickOutcome<T> + Send + 'static,
    H: FnOnce(AppWindow, PickOutcome<T>) + Send + 'static,
{
    if busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let parent_x11 = match x11_id.load(Ordering::Relaxed) {
        0 => None,
        v => Some(v),
    };
    let busy_done = Arc::clone(busy);
    let weak_done = ui_weak.clone();
    thread::spawn(move || {
        struct ResetBusyOnDrop(Arc<AtomicBool>);
        impl Drop for ResetBusyOnDrop {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset_guard = ResetBusyOnDrop(busy_done);
        let outcome = picker(parent_x11);
        drop(_reset_guard);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_done.upgrade() {
                on_outcome(ui, outcome);
            }
        });
    });
}
