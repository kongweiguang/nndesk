//! Linux X11 常驻光标隐藏所有者与 `XFixesHideCursor`/`XFixesShowCursor` 动态加载实现（拆离自 `session_bridge_os.rs`）。
//!
//! @author kongweiguang

#![cfg(target_os = "linux")]

use std::sync::Mutex;

/// Linux X11 持有的常驻光标可见性所有者：隐藏期间保持 X11 连接存活，
/// 避免短生命周期连接关闭导致 `XFixesHideCursor` 的隐藏状态被 X Server 自动撤销。
struct X11CursorHideOwner {
    display: *mut std::ffi::c_void,
    root: std::os::raw::c_ulong,
    /// 是否已执行且尚未撤销的 `XFixesHideCursor`；保证 `XFixesShowCursor` 最多调用一次。
    hidden_active: bool,
    close_display: unsafe extern "C" fn(*mut std::ffi::c_void) -> std::os::raw::c_int,
    sync: unsafe extern "C" fn(*mut std::ffi::c_void, std::os::raw::c_int) -> std::os::raw::c_int,
    show_cursor: unsafe extern "C" fn(*mut std::ffi::c_void, std::os::raw::c_ulong),
    // 库句柄必须晚于函数指针使用而释放：字段声明在最后，Drop::drop 先于字段 drop 执行。
    _xlib: libloading::Library,
    _xfixes: libloading::Library,
}

unsafe impl Send for X11CursorHideOwner {}

impl X11CursorHideOwner {
    /// 唯一负责调用 `XFixesShowCursor` 的入口：幂等释放隐藏状态（最多执行一次）并用 `XSync` 确认。
    fn release_hide(&mut self) -> bool {
        if !self.hidden_active {
            return true;
        }
        self.hidden_active = false;
        // SAFETY: 连接在所有者持有期间保持存活，函数指针由构造时校验的库符号复制而来。
        unsafe {
            (self.show_cursor)(self.display, self.root);
            (self.sync)(self.display, 0);
        }
        true
    }
}

impl Drop for X11CursorHideOwner {
    /// 连接释放前通过唯一的 `release_hide` 入口撤销隐藏（若尚未撤销），再关闭连接。
    fn drop(&mut self) {
        self.release_hide();
        // SAFETY: `display` 由 `XOpenDisplay` 返回且尚未关闭。
        unsafe {
            (self.close_display)(self.display);
        }
    }
}

/// 进程级持有的 X11 光标隐藏所有者；隐藏期间保持连接存活，恢复时释放。
static X11_CURSOR_OWNER: Mutex<Option<X11CursorHideOwner>> = Mutex::new(None);

/// Linux X11 下通过持有的常驻连接隐藏/显示光标指针。
pub(super) fn x11_set_cursor_visible(visible: bool) -> bool {
    use std::ffi::{c_char, c_int, c_ulong, c_void};

    type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type XSyncFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type XQueryExtensionFn = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *mut c_int,
        *mut c_int,
        *mut c_int,
    ) -> c_int;
    type XFixesQueryExtensionFn =
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
    type XFixesQueryVersionFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
    type XFixesHideCursorFn = unsafe extern "C" fn(*mut c_void, c_ulong);
    type XFixesShowCursorFn = unsafe extern "C" fn(*mut c_void, c_ulong);

    let mut guard = X11_CURSOR_OWNER.lock().unwrap_or_else(|p| p.into_inner());

    if visible {
        let Some(mut owner) = guard.take() else {
            return true;
        };
        let released = owner.release_hide();
        drop(owner);
        return released;
    }

    if guard.is_some() {
        return true;
    }

    let Ok(xlib) = (unsafe { libloading::Library::new("libX11.so.6") }) else {
        return false;
    };
    let Ok(xfixes) = (unsafe { libloading::Library::new("libXfixes.so.3") }) else {
        return false;
    };

    let (open_display, close_display, default_root, sync_fn, query_ext) = {
        let (Ok(open_display), Ok(close_display), Ok(default_root), Ok(sync_fn), Ok(query_ext)) = (
            unsafe { xlib.get::<XOpenDisplayFn>(b"XOpenDisplay\0") },
            unsafe { xlib.get::<XCloseDisplayFn>(b"XCloseDisplay\0") },
            unsafe { xlib.get::<XDefaultRootWindowFn>(b"XDefaultRootWindow\0") },
            unsafe { xlib.get::<XSyncFn>(b"XSync\0") },
            unsafe { xlib.get::<XQueryExtensionFn>(b"XQueryExtension\0") },
        ) else {
            return false;
        };
        (
            *open_display,
            *close_display,
            *default_root,
            *sync_fn,
            *query_ext,
        )
    };
    let (fixes_query_ext, fixes_query_version, hide_cursor, show_cursor) = {
        let (Ok(fixes_query_ext), Ok(fixes_query_version), Ok(hide_cursor), Ok(show_cursor)) = (
            unsafe { xfixes.get::<XFixesQueryExtensionFn>(b"XFixesQueryExtension\0") },
            unsafe { xfixes.get::<XFixesQueryVersionFn>(b"XFixesQueryVersion\0") },
            unsafe { xfixes.get::<XFixesHideCursorFn>(b"XFixesHideCursor\0") },
            unsafe { xfixes.get::<XFixesShowCursorFn>(b"XFixesShowCursor\0") },
        ) else {
            return false;
        };
        (
            *fixes_query_ext,
            *fixes_query_version,
            *hide_cursor,
            *show_cursor,
        )
    };

    // SAFETY: 以下 FFI 调用均在动态库加载成功后进行，指针由 XOpenDisplay 返回。
    let dpy = unsafe { open_display(std::ptr::null()) };
    if dpy.is_null() {
        return false;
    }
    let mut opcode: c_int = 0;
    let mut event_base: c_int = 0;
    let mut error_base: c_int = 0;
    let has_fixes = unsafe {
        query_ext(
            dpy,
            c"XFIXES".as_ptr(),
            &mut opcode,
            &mut event_base,
            &mut error_base,
        )
    } != 0
        && unsafe { fixes_query_ext(dpy, &mut event_base, &mut error_base) } != 0;
    if !has_fixes {
        unsafe { close_display(dpy) };
        return false;
    }
    let mut major: c_int = 0;
    let mut minor: c_int = 0;
    if unsafe { fixes_query_version(dpy, &mut major, &mut minor) } == 0 || major < 4 {
        unsafe { close_display(dpy) };
        return false;
    }
    let root = unsafe { default_root(dpy) };
    if root == 0 {
        unsafe { close_display(dpy) };
        return false;
    }
    unsafe {
        hide_cursor(dpy, root);
        sync_fn(dpy, 0);
    }
    *guard = Some(X11CursorHideOwner {
        display: dpy,
        root,
        hidden_active: true,
        close_display,
        sync: sync_fn,
        show_cursor,
        _xlib: xlib,
        _xfixes: xfixes,
    });
    true
}
