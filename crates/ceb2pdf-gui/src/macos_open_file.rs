//! macOS Finder "Open With" (`application:openURLs:`) bridge.
//!
//! Works alongside `winit 0.30.x` by dynamically attaching `application:openURLs:` to
//! `NSApplication.sharedApplication.delegate`'s runtime class (after `AppWindow::new()`
//! initializes winit's event loop), falling back to a dedicated delegate only when none exists.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, sel};
use objc2_app_kit::{NSApplication, NSApplicationDelegate};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSURL};

type OpenCallback = dyn Fn(Vec<PathBuf>) + Send + Sync + 'static;

static PENDING_PATHS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static CALLBACK: OnceLock<Mutex<Option<Arc<OpenCallback>>>> = OnceLock::new();
static DELEGATE_GUARD: OnceLock<Mutex<usize>> = OnceLock::new();

fn push_paths(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let cb_opt = CALLBACK
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|g| g.clone());
    if let Some(cb) = cb_opt {
        cb(paths);
        return;
    }
    if let Ok(mut pending) = PENDING_PATHS.get_or_init(|| Mutex::new(Vec::new())).lock() {
        pending.extend(paths);
    }
}

fn collect_file_urls(urls: &NSArray<NSURL>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let count = urls.count();
    for i in 0..count {
        let url = urls.objectAtIndex(i);
        if !url.isFileURL() {
            continue;
        }
        if let Some(ns_path) = url.path() {
            paths.push(PathBuf::from(ns_path.to_string()));
        }
    }
    paths
}

unsafe extern "C-unwind" fn open_urls_trampoline(
    _this: *mut AnyObject,
    _cmd: Sel,
    _app: *mut NSApplication,
    urls: *mut NSArray<NSURL>,
) {
    if urls.is_null() {
        return;
    }
    let urls_ref = unsafe { &*urls };
    push_paths(collect_file_urls(urls_ref));
}

#[derive(Debug, Default)]
struct OpenFileDelegateIvars;

define_class!(
    #[unsafe(super = NSObject)]
    #[name = "Ceb2PdfOpenFileDelegate"]
    #[thread_kind = MainThreadOnly]
    #[ivars = OpenFileDelegateIvars]
    struct OpenFileDelegate;

    unsafe impl NSObjectProtocol for OpenFileDelegate {}

    unsafe impl NSApplicationDelegate for OpenFileDelegate {
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _application: &NSApplication, urls: &NSArray<NSURL>) {
            push_paths(collect_file_urls(urls));
        }
    }
);

impl OpenFileDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(OpenFileDelegateIvars);
        unsafe { objc2::msg_send![super(this), init] }
    }
}

/// Install the macOS open-file handler on the main thread.
///
/// Must be called **after** `AppWindow::new()` so winit's `WinitApplicationDelegate`
/// is already installed and we can attach `application:openURLs:` to it without clobbering it.
pub fn install() {
    let Some(mtm) = MainThreadMarker::new() else {
        log_warn!("macos_open_file", "not on main thread; skipping install");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    if let Some(delegate) = app.delegate() {
        let obj: &AnyObject = ProtocolObject::as_ref(&*delegate);
        let cls: *mut AnyClass = obj.class() as *const AnyClass as *mut AnyClass;
        let method_sel = sel!(application:openURLs:);
        let imp: Imp = unsafe {
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut NSApplication, *mut NSArray<NSURL>),
                Imp,
            >(open_urls_trampoline)
        };
        let added = unsafe {
            objc2::ffi::class_addMethod(cls, method_sel, imp, c"v@:@@".as_ptr())
        };
        if added.as_bool() {
            // Refresh AppKit's cached respondsToSelector flags on the existing delegate.
            app.setDelegate(None);
            app.setDelegate(Some(&delegate));
            log_info!(
                "macos_open_file",
                "attached application:openURLs: to existing NSApplicationDelegate ({:?})",
                obj.class()
            );
        } else {
            log_info!(
                "macos_open_file",
                "existing NSApplicationDelegate already implements application:openURLs:"
            );
        }
        return;
    }

    let delegate = OpenFileDelegate::new(mtm);
    let proto: Retained<ProtocolObject<dyn NSApplicationDelegate>> =
        ProtocolObject::from_retained(delegate);
    app.setDelegate(Some(&proto));
    let raw = Retained::into_raw(proto) as usize;
    let _ = DELEGATE_GUARD.set(Mutex::new(raw));
    log_info!("macos_open_file", "installed fallback Ceb2PdfOpenFileDelegate");
}

/// Register the runtime callback and drain any file paths delivered before UI initialization.
pub fn set_handler<F>(handler: F)
where
    F: Fn(Vec<PathBuf>) + Send + Sync + 'static,
{
    let pending: Vec<PathBuf> = PENDING_PATHS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();

    let cb_arc: Arc<OpenCallback> = Arc::new(handler);
    let cb_slot = CALLBACK.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cb_slot.lock() {
        *guard = Some(Arc::clone(&cb_arc));
    }
    if !pending.is_empty() {
        cb_arc(pending);
    }
}
