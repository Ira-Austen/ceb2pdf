//! Zero-link-dependency native GTK3 file/folder chooser invoked in an isolated
//! child process (`ceb2pdf --internal-gtk-dialog <files|folder> <title> <start_dir>`).
//!
//! Uses runtime `dlopen("libgtk-3.so.0")` so the main binary carries zero GTK3/GLib
//! dynamic link dependencies and remains `GLIBC <= 2.28` compliant on Kylin/UOS.
//!
//! Exit codes:
//! - `0`: selected path(s) written to stdout, one per line
//! - `1`: user cancelled
//! - `2`: GTK3 unavailable or initialization failed (diagnostic written to stderr)

#![cfg(target_os = "linux")]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;
use std::ptr;

const GTK_FILE_CHOOSER_ACTION_OPEN: c_int = 0;
const GTK_FILE_CHOOSER_ACTION_SELECT_FOLDER: c_int = 2;
const GTK_RESPONSE_ACCEPT: c_int = -3;
const GTK_RESPONSE_CANCEL: c_int = -6;

#[repr(C)]
struct GSList {
    data: *mut c_void,
    next: *mut GSList,
}

type FnGtkInitCheck = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int;
type FnGtkFileChooserDialogNew = unsafe extern "C" fn(
    *const c_char,
    *mut c_void,
    c_int,
    *const c_char,
    ...
) -> *mut c_void;
type FnGtkDialogAddButton =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *mut c_void;
type FnGtkDialogSetDefaultResponse = unsafe extern "C" fn(*mut c_void, c_int);
type FnGtkFileChooserSetSelectMultiple = unsafe extern "C" fn(*mut c_void, c_int);
type FnGtkFileChooserSetCurrentFolder =
    unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
type FnGtkFileFilterNew = unsafe extern "C" fn() -> *mut c_void;
type FnGtkFileFilterSetName = unsafe extern "C" fn(*mut c_void, *const c_char);
type FnGtkFileFilterAddPattern = unsafe extern "C" fn(*mut c_void, *const c_char);
type FnGtkFileChooserAddFilter = unsafe extern "C" fn(*mut c_void, *mut c_void);
type FnGtkDialogRun = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnGtkFileChooserGetFilenames = unsafe extern "C" fn(*mut c_void) -> *mut GSList;
type FnGtkFileChooserGetFilename = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
type FnGtkWidgetDestroy = unsafe extern "C" fn(*mut c_void);
type FnGtkEventsPending = unsafe extern "C" fn() -> c_int;
type FnGtkMainIteration = unsafe extern "C" fn() -> c_int;
type FnGSListFree = unsafe extern "C" fn(*mut GSList);
type FnGFree = unsafe extern "C" fn(*mut c_void);

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }
}

unsafe fn dlopen_first(names: &[&CStr]) -> *mut c_void {
    for name in names {
        let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL) };
        if !h.is_null() {
            return h;
        }
    }
    ptr::null_mut()
}

pub fn run_helper_from_args(args: &[String]) -> i32 {
    if args.len() < 3 {
        eprintln!("usage: --internal-gtk-dialog <files|folder> <title> <start_dir>");
        return 2;
    }
    let mode = args[0].as_str();
    let title = args[1].as_str();
    let start_dir = args[2].as_str();
    let select_folder = match mode {
        "folder" => true,
        "files" => false,
        other => {
            eprintln!("invalid mode: {other}");
            return 2;
        }
    };

    // Bypass portal indirection so GTK3 renders the dialog directly.
    unsafe {
        std::env::set_var("GTK_USE_PORTAL", "0");
    }

    let gtk = unsafe { dlopen_first(&[c"libgtk-3.so.0", c"libgtk-3.so"]) };
    if gtk.is_null() {
        let err = unsafe {
            let e = libc::dlerror();
            if e.is_null() {
                "unknown dlopen error".to_string()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        };
        eprintln!("libgtk-3 unavailable: {err}");
        return 2;
    }

    let glib_fallback = unsafe { dlopen_first(&[c"libglib-2.0.so.0", c"libglib-2.0.so"]) };

    let Some(gtk_init_check) = (unsafe { load_sym::<FnGtkInitCheck>(gtk, c"gtk_init_check") })
    else {
        eprintln!("missing symbol gtk_init_check");
        return 2;
    };
    let Some(gtk_file_chooser_dialog_new) =
        (unsafe { load_sym::<FnGtkFileChooserDialogNew>(gtk, c"gtk_file_chooser_dialog_new") })
    else {
        eprintln!("missing symbol gtk_file_chooser_dialog_new");
        return 2;
    };
    let Some(gtk_dialog_add_button) =
        (unsafe { load_sym::<FnGtkDialogAddButton>(gtk, c"gtk_dialog_add_button") })
    else {
        eprintln!("missing symbol gtk_dialog_add_button");
        return 2;
    };
    let gtk_dialog_set_default_response =
        unsafe { load_sym::<FnGtkDialogSetDefaultResponse>(gtk, c"gtk_dialog_set_default_response") };
    let gtk_file_chooser_set_select_multiple = unsafe {
        load_sym::<FnGtkFileChooserSetSelectMultiple>(gtk, c"gtk_file_chooser_set_select_multiple")
    };
    let gtk_file_chooser_set_current_folder = unsafe {
        load_sym::<FnGtkFileChooserSetCurrentFolder>(gtk, c"gtk_file_chooser_set_current_folder")
    };
    let gtk_file_filter_new =
        unsafe { load_sym::<FnGtkFileFilterNew>(gtk, c"gtk_file_filter_new") };
    let gtk_file_filter_set_name =
        unsafe { load_sym::<FnGtkFileFilterSetName>(gtk, c"gtk_file_filter_set_name") };
    let gtk_file_filter_add_pattern =
        unsafe { load_sym::<FnGtkFileFilterAddPattern>(gtk, c"gtk_file_filter_add_pattern") };
    let gtk_file_chooser_add_filter =
        unsafe { load_sym::<FnGtkFileChooserAddFilter>(gtk, c"gtk_file_chooser_add_filter") };
    let Some(gtk_dialog_run) = (unsafe { load_sym::<FnGtkDialogRun>(gtk, c"gtk_dialog_run") })
    else {
        eprintln!("missing symbol gtk_dialog_run");
        return 2;
    };
    let Some(gtk_file_chooser_get_filenames) =
        (unsafe { load_sym::<FnGtkFileChooserGetFilenames>(gtk, c"gtk_file_chooser_get_filenames") })
    else {
        eprintln!("missing symbol gtk_file_chooser_get_filenames");
        return 2;
    };
    let Some(gtk_file_chooser_get_filename) =
        (unsafe { load_sym::<FnGtkFileChooserGetFilename>(gtk, c"gtk_file_chooser_get_filename") })
    else {
        eprintln!("missing symbol gtk_file_chooser_get_filename");
        return 2;
    };
    let Some(gtk_widget_destroy) =
        (unsafe { load_sym::<FnGtkWidgetDestroy>(gtk, c"gtk_widget_destroy") })
    else {
        eprintln!("missing symbol gtk_widget_destroy");
        return 2;
    };
    let gtk_events_pending = unsafe { load_sym::<FnGtkEventsPending>(gtk, c"gtk_events_pending") };
    let gtk_main_iteration = unsafe { load_sym::<FnGtkMainIteration>(gtk, c"gtk_main_iteration") };

    let g_slist_free = unsafe {
        load_sym::<FnGSListFree>(gtk, c"g_slist_free").or_else(|| {
            if glib_fallback.is_null() {
                None
            } else {
                load_sym::<FnGSListFree>(glib_fallback, c"g_slist_free")
            }
        })
    };
    let g_free = unsafe {
        load_sym::<FnGFree>(gtk, c"g_free").or_else(|| {
            if glib_fallback.is_null() {
                None
            } else {
                load_sym::<FnGFree>(glib_fallback, c"g_free")
            }
        })
    };

    let mut argc: c_int = 0;
    let mut argv: *mut *mut c_char = ptr::null_mut();
    let ok = unsafe { gtk_init_check(&mut argc, &mut argv) };
    if ok == 0 {
        eprintln!("gtk_init_check failed (no usable display)");
        return 2;
    }

    let c_title = CString::new(title).unwrap_or_else(|_| CString::new("选择文件").unwrap());
    let action = if select_folder {
        GTK_FILE_CHOOSER_ACTION_SELECT_FOLDER
    } else {
        GTK_FILE_CHOOSER_ACTION_OPEN
    };

    // Pass ONLY the 4 fixed arguments with NULL terminating the varargs list (aarch64 ABI safe).
    let dialog = unsafe {
        gtk_file_chooser_dialog_new(c_title.as_ptr(), ptr::null_mut(), action, ptr::null())
    };
    if dialog.is_null() {
        eprintln!("gtk_file_chooser_dialog_new returned null");
        return 2;
    }

    let cancel_lbl = c"取消";
    let accept_lbl = if select_folder { c"选择" } else { c"打开" };
    unsafe {
        gtk_dialog_add_button(dialog, cancel_lbl.as_ptr(), GTK_RESPONSE_CANCEL);
        gtk_dialog_add_button(dialog, accept_lbl.as_ptr(), GTK_RESPONSE_ACCEPT);
        if let Some(set_def) = gtk_dialog_set_default_response {
            set_def(dialog, GTK_RESPONSE_ACCEPT);
        }
    }

    if !start_dir.is_empty() && start_dir != "." {
        if let (Some(set_dir), Ok(c_dir)) =
            (gtk_file_chooser_set_current_folder, CString::new(start_dir))
        {
            unsafe {
                set_dir(dialog, c_dir.as_ptr());
            }
        }
    }

    if !select_folder {
        if let Some(set_multi) = gtk_file_chooser_set_select_multiple {
            unsafe {
                set_multi(dialog, 1);
            }
        }
        if let (Some(filter_new), Some(set_name), Some(add_pat), Some(add_filter)) = (
            gtk_file_filter_new,
            gtk_file_filter_set_name,
            gtk_file_filter_add_pattern,
            gtk_file_chooser_add_filter,
        ) {
            unsafe {
                let ceb_filter = filter_new();
                if !ceb_filter.is_null() {
                    set_name(
                        ceb_filter,
                        c"方正 CEB / CEBX 文档 (*.ceb, *.cebx)".as_ptr(),
                    );
                    for pat in [c"*.ceb", c"*.CEB", c"*.cebx", c"*.CEBX"] {
                        add_pat(ceb_filter, pat.as_ptr());
                    }
                    add_filter(dialog, ceb_filter);
                }
                let all_filter = filter_new();
                if !all_filter.is_null() {
                    set_name(all_filter, c"所有文件".as_ptr());
                    add_pat(all_filter, c"*".as_ptr());
                    add_filter(dialog, all_filter);
                }
            }
        }
    }

    let response = unsafe { gtk_dialog_run(dialog) };
    let mut exit_code = 1;

    if response == GTK_RESPONSE_ACCEPT {
        let mut stdout = std::io::stdout().lock();
        if select_folder {
            let p = unsafe { gtk_file_chooser_get_filename(dialog) };
            if !p.is_null() {
                let bytes = unsafe { CStr::from_ptr(p).to_bytes() };
                if !bytes.is_empty() {
                    let _ = stdout.write_all(bytes);
                    let _ = stdout.write_all(b"\n");
                    exit_code = 0;
                }
                if let Some(free_fn) = g_free {
                    unsafe { free_fn(p.cast()) };
                }
            }
        } else {
            let list = unsafe { gtk_file_chooser_get_filenames(dialog) };
            if !list.is_null() {
                let mut cur = list;
                let mut wrote_any = false;
                while !cur.is_null() {
                    let data = unsafe { (*cur).data };
                    if !data.is_null() {
                        let bytes = unsafe { CStr::from_ptr(data.cast::<c_char>()).to_bytes() };
                        if !bytes.is_empty() {
                            let _ = stdout.write_all(bytes);
                            let _ = stdout.write_all(b"\n");
                            wrote_any = true;
                        }
                        if let Some(free_fn) = g_free {
                            unsafe { free_fn(data) };
                        }
                    }
                    cur = unsafe { (*cur).next };
                }
                if let Some(free_list) = g_slist_free {
                    unsafe { free_list(list) };
                }
                if wrote_any {
                    exit_code = 0;
                }
            }
        }
        let _ = stdout.flush();
    }

    unsafe {
        gtk_widget_destroy(dialog);
        if let (Some(pending), Some(iter_fn)) = (gtk_events_pending, gtk_main_iteration) {
            let mut guard = 0;
            while pending() != 0 && guard < 16 {
                iter_fn();
                guard += 1;
            }
        }
    }

    exit_code
}
