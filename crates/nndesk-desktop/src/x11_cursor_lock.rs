//! Linux X11 原生硬件鼠标增量锁鼠子模块（`XI_RawMotion` + `XWarpPointer`）：
//! 通过 `libloading` 按需动态加载 `libX11.so.6` 与 `libXi.so.6`，无需编译期系统头文件依赖即可支持无限 360° 旋转。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    os::raw::{c_char, c_int, c_uchar, c_ulong},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{RawMouseDeltaCallback, emit_split_raw_delta};

const GENERIC_EVENT: c_int = 35;
const XI_ALL_MASTER_DEVICES: c_int = 1;
const XI_RAW_MOTION: c_int = 17;

#[repr(C)]
struct XIEventMask {
    deviceid: c_int,
    mask_len: c_int,
    mask: *mut c_uchar,
}

#[repr(C)]
struct XIValuatorState {
    mask_len: c_int,
    mask: *mut c_uchar,
    values: *mut f64,
}

#[repr(C)]
struct XIRawEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    extension: c_int,
    evtype: c_int,
    time: c_ulong,
    deviceid: c_int,
    sourceid: c_int,
    detail: c_int,
    flags: c_int,
    valuators: XIValuatorState,
    raw_values: *mut f64,
}

#[repr(C)]
struct XGenericEventCookie {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    extension: c_int,
    evtype: c_int,
    cookie: u32,
    data: *mut c_void,
}

#[repr(C)]
union XEvent {
    type_: c_int,
    xcookie: std::mem::ManuallyDrop<XGenericEventCookie>,
    pad: [c_ulong; 24],
}

/// 在纯 X11 会话下动态加载 `libX11.so.6` + `libXi.so.6`，订阅 `XI_RawMotion` 并持续将指针回中至会话窗口。
pub(super) fn activate(
    x11_window: u64,
    on_delta: RawMouseDeltaCallback,
    worker_slot: &Mutex<Option<Arc<AtomicBool>>>,
) -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_none() {
        return false;
    }
    let Ok(xlib) = (unsafe { libloading::Library::new("libX11.so.6") }) else {
        return false;
    };
    let Ok(xi) = (unsafe { libloading::Library::new("libXi.so.6") }) else {
        return false;
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("nndesk-x11-raw-mouse".to_owned())
        .spawn(move || unsafe {
            run_x11_raw_loop(xlib, xi, x11_window, on_delta, stop_loop);
        })
        .is_ok();
    if !spawned {
        return false;
    }
    *worker_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(stop);
    true
}

/// 独立 X11 连接线程循环：订阅 `XI_RawMotion`，提取硬件 `raw_values` 并按需回中窗口指针。
unsafe fn run_x11_raw_loop(
    xlib: libloading::Library,
    xi: libloading::Library,
    target_win: u64,
    on_delta: RawMouseDeltaCallback,
    stop: Arc<AtomicBool>,
) {
    type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type XPendingFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XNextEventFn = unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int;
    type XGetEventDataFn = unsafe extern "C" fn(*mut c_void, *mut XGenericEventCookie) -> c_int;
    type XFreeEventDataFn = unsafe extern "C" fn(*mut c_void, *mut XGenericEventCookie);
    type XQueryExtensionFn = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *mut c_int,
        *mut c_int,
        *mut c_int,
    ) -> c_int;
    type XWarpPointerFn = unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        u32,
        u32,
        c_int,
        c_int,
    ) -> c_int;
    type XFlushFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XISelectEventsFn =
        unsafe extern "C" fn(*mut c_void, c_ulong, *mut XIEventMask, c_int) -> c_int;

    let (
        Ok(open_display),
        Ok(close_display),
        Ok(default_root),
        Ok(pending),
        Ok(next_event),
        Ok(get_event_data),
        Ok(free_event_data),
        Ok(query_ext),
        Ok(warp_pointer),
        Ok(flush),
        Ok(xi_select),
    ) = (
        unsafe { xlib.get::<XOpenDisplayFn>(b"XOpenDisplay\0") },
        unsafe { xlib.get::<XCloseDisplayFn>(b"XCloseDisplay\0") },
        unsafe { xlib.get::<XDefaultRootWindowFn>(b"XDefaultRootWindow\0") },
        unsafe { xlib.get::<XPendingFn>(b"XPending\0") },
        unsafe { xlib.get::<XNextEventFn>(b"XNextEvent\0") },
        unsafe { xlib.get::<XGetEventDataFn>(b"XGetEventData\0") },
        unsafe { xlib.get::<XFreeEventDataFn>(b"XFreeEventData\0") },
        unsafe { xlib.get::<XQueryExtensionFn>(b"XQueryExtension\0") },
        unsafe { xlib.get::<XWarpPointerFn>(b"XWarpPointer\0") },
        unsafe { xlib.get::<XFlushFn>(b"XFlush\0") },
        unsafe { xi.get::<XISelectEventsFn>(b"XISelectEvents\0") },
    )
    else {
        return;
    };

    let dpy = unsafe { open_display(std::ptr::null()) };
    if dpy.is_null() {
        return;
    }
    let mut xi_opcode: c_int = 0;
    let mut ev_base: c_int = 0;
    let mut err_base: c_int = 0;
    if unsafe {
        query_ext(
            dpy,
            c"XInputExtension".as_ptr(),
            &mut xi_opcode,
            &mut ev_base,
            &mut err_base,
        )
    } == 0
    {
        unsafe { close_display(dpy) };
        return;
    }

    let mut mask_bits = [0u8; 4];
    mask_bits[(XI_RAW_MOTION >> 3) as usize] |= 1u8 << (XI_RAW_MOTION & 7);
    let mut ev_mask = XIEventMask {
        deviceid: XI_ALL_MASTER_DEVICES,
        mask_len: mask_bits.len() as c_int,
        mask: mask_bits.as_mut_ptr(),
    };
    let root = unsafe { default_root(dpy) };
    let _ = unsafe { xi_select(dpy, root, &mut ev_mask, 1) };
    let _ = unsafe { flush(dpy) };

    let mut frac_x = 0.0_f64;
    let mut frac_y = 0.0_f64;
    while !stop.load(Ordering::Acquire) {
        while unsafe { pending(dpy) } > 0 {
            let mut xev: XEvent = unsafe { std::mem::zeroed() };
            let _ = unsafe { next_event(dpy, &mut xev) };
            if unsafe { xev.type_ } == GENERIC_EVENT {
                let cookie: *mut XGenericEventCookie = std::ptr::addr_of_mut!(xev.xcookie).cast();
                if unsafe { (*cookie).extension == xi_opcode && get_event_data(dpy, cookie) != 0 } {
                    if unsafe { (*cookie).evtype } == XI_RAW_MOTION
                        && !unsafe { (*cookie).data }.is_null()
                    {
                        let raw: &XIRawEvent = unsafe { &*((*cookie).data as *const XIRawEvent) };
                        let (dx_f, dy_f) = unsafe { extract_xi_raw_xy(raw) };
                        frac_x += dx_f;
                        frac_y += dy_f;
                        let dx = frac_x.trunc() as i32;
                        let dy = frac_y.trunc() as i32;
                        frac_x -= f64::from(dx);
                        frac_y -= f64::from(dy);
                        if dx != 0 || dy != 0 {
                            emit_split_raw_delta(dx, dy, &*on_delta);
                            if target_win != 0 {
                                let _ = unsafe {
                                    warp_pointer(
                                        dpy,
                                        0,
                                        c_ulong::try_from(target_win).unwrap_or(0),
                                        0,
                                        0,
                                        0,
                                        0,
                                        260,
                                        170,
                                    )
                                };
                                let _ = unsafe { flush(dpy) };
                            }
                        }
                    }
                    unsafe { free_event_data(dpy, cookie) };
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    unsafe { close_display(dpy) };
}

/// 从 `XIRawEvent` 位掩码与紧凑 `raw_values` 数组中安全提取轴 0 (X) 与轴 1 (Y) 的原始增量。
unsafe fn extract_xi_raw_xy(raw: &XIRawEvent) -> (f64, f64) {
    if raw.valuators.mask.is_null() || raw.raw_values.is_null() || raw.valuators.mask_len <= 0 {
        return (0.0, 0.0);
    }
    let mask_slice =
        unsafe { std::slice::from_raw_parts(raw.valuators.mask, raw.valuators.mask_len as usize) };
    let mut idx = 0usize;
    let mut dx = 0.0;
    let mut dy = 0.0;
    if (mask_slice[0] & 0b01) != 0 {
        dx = unsafe { *raw.raw_values.add(idx) };
        idx += 1;
    }
    if (mask_slice[0] & 0b10) != 0 {
        dy = unsafe { *raw.raw_values.add(idx) };
    }
    (dx, dy)
}
