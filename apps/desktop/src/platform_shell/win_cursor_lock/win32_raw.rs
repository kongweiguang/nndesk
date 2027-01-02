//! Windows `RAWINPUT` 鼠标子类化监听、槽位状态与全局释放后端（`win_cursor_lock` 内部模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::{
            GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
            RAWINPUTHEADER, RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            ClipCursor, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
            WA_INACTIVE, WM_ACTIVATE, WM_DISPLAYCHANGE, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE,
            WM_INPUT, WM_KILLFOCUS, WM_MOVE, WM_NCDESTROY, WM_SIZE,
        },
    },
};

use super::{
    ACTIVE_RAW_COUNT, PointerLockMode, RawMouseDeltaCallback, emit_split_raw_delta,
    win32_clip::{clip_hwnd_exact, recenter_and_clip_hwnd, refresh_clip_for_mode},
};

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const CURSOR_LOCK_SUBCLASS_ID: usize = 0x4E4E_444B;

struct Win32RawSlot {
    mode: AtomicU8,
    /// 窗口正处于系统拖动或缩放循环中；期间必须暂停围栏以免把拖动本身锁死在旧矩形内。
    in_size_move: AtomicBool,
    on_delta: Option<RawMouseDeltaCallback>,
}

impl Win32RawSlot {
    /// 读取当前槽位的指针约束模式。
    fn current_mode(&self) -> PointerLockMode {
        PointerLockMode::from_u8(self.mode.load(Ordering::Acquire))
    }
}

static SLOTS: OnceLock<Mutex<HashMap<isize, Arc<Win32RawSlot>>>> = OnceLock::new();

fn slots() -> &'static Mutex<HashMap<isize, Arc<Win32RawSlot>>> {
    SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 校验句柄非空、有效且归属当前进程，防止跨进程子类化或误操作外部窗口。
fn validate_own_hwnd(hwnd_raw: isize) -> Option<HWND> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = hwnd_raw as HWND;
    // SAFETY: 仅查询窗口有效性及所属 PID，不修改外部窗口状态。
    unsafe {
        if IsWindow(hwnd) == 0 {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return None;
        }
    }
    Some(hwnd)
}

/// 校验窗口归属本进程、未最小化且当前处于前台激活态，防止后台或最小化窗口抢夺用户鼠标。
fn validate_foreground_own_hwnd(hwnd_raw: isize) -> Option<HWND> {
    let hwnd = validate_own_hwnd(hwnd_raw)?;
    // SAFETY: `hwnd` 已由 `validate_own_hwnd` 确认属于本进程且有效。
    unsafe {
        if IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
            return None;
        }
    }
    Some(hwnd)
}

/// 在 GPUI STA 主线程为指定会话 `HWND` 无条件安装幂等子类过程，确保无 raw 回调的窗口也能响应围栏消息。
pub(super) fn install_subclass_on_gui_thread(
    hwnd_raw: isize,
    on_delta: Option<RawMouseDeltaCallback>,
) {
    let Some(hwnd) = validate_own_hwnd(hwnd_raw) else {
        return;
    };
    {
        let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
        let prev_mode = guard
            .get(&hwnd_raw)
            .map_or(PointerLockMode::Off.as_u8(), |s| {
                s.mode.load(Ordering::Acquire)
            });
        let merged_cb = on_delta.or_else(|| guard.get(&hwnd_raw).and_then(|s| s.on_delta.clone()));
        guard.insert(
            hwnd_raw,
            Arc::new(Win32RawSlot {
                mode: AtomicU8::new(prev_mode),
                in_size_move: AtomicBool::new(false),
                on_delta: merged_cb,
            }),
        );
    }
    // SAFETY: 仅在窗口所属本进程主线程安装子类化回调，生命周期由 `WM_NCDESTROY` 自动卸载闭合。
    unsafe {
        let _ = SetWindowSubclass(
            hwnd,
            Some(raw_input_subclass_proc),
            CURSOR_LOCK_SUBCLASS_ID,
            0,
        );
    }
}

/// 启用桌面绝对坐标窗口围栏：仅施加 `0px` 内缩 `ClipCursor`，不注册 `RAWINPUT` 也不移动鼠标光标。
pub(super) fn activate_confine_for_hwnd(hwnd_raw: isize) -> bool {
    let Some(hwnd) = validate_foreground_own_hwnd(hwnd_raw) else {
        return false;
    };
    let slot = {
        let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(guard.entry(hwnd_raw).or_insert_with(|| {
            Arc::new(Win32RawSlot {
                mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
                in_size_move: AtomicBool::new(false),
                on_delta: None,
            })
        }))
    };
    if !clip_hwnd_exact(hwnd) {
        return false;
    }
    slot.mode
        .store(PointerLockMode::ConfineToWindow.as_u8(), Ordering::Release);
    true
}

/// 为已绑定会话 `HWND` 启用 `RegisterRawInputDevices` 鼠标原始增量订阅、客户区中心回中与安全内缩 `ClipCursor`。
pub(super) fn activate_relative_for_hwnd(hwnd_raw: isize, on_delta: RawMouseDeltaCallback) -> bool {
    let Some(hwnd) = validate_foreground_own_hwnd(hwnd_raw) else {
        return false;
    };

    let slot = {
        let mut guard = slots().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.get(&hwnd_raw)
            && existing.on_delta.is_some()
        {
            Arc::clone(existing)
        } else {
            let prev_mode = guard
                .get(&hwnd_raw)
                .map_or(PointerLockMode::Off.as_u8(), |s| {
                    s.mode.load(Ordering::Acquire)
                });
            let created = Arc::new(Win32RawSlot {
                mode: AtomicU8::new(prev_mode),
                in_size_move: AtomicBool::new(false),
                on_delta: Some(on_delta),
            });
            guard.insert(hwnd_raw, Arc::clone(&created));
            created
        }
    };

    let rid = RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: 向当前会话窗口注册标准 HID 鼠标原始输入（`dwFlags = 0` 仅在窗口聚焦时投递 `WM_INPUT`）。
    let registered = unsafe {
        RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) != 0
    };
    if !registered {
        return false;
    }
    if !recenter_and_clip_hwnd(hwnd) {
        // 部分失败回滚：仅当全局没有其他活跃 RawInput 持有者时立即卸载刚注册的设备，避免泄漏。
        if ACTIVE_RAW_COUNT.load(Ordering::Acquire) == 0 {
            release_global_raw_only();
        }
        return false;
    }
    slot.mode
        .store(PointerLockMode::RelativeRaw.as_u8(), Ordering::Release);
    true
}

/// 停用指定会话窗口的锁鼠/围栏模式标记（可跨线程安全调用）。
pub(super) fn deactivate_for_hwnd(hwnd_raw: isize) {
    if let Some(slot) = slots()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&hwnd_raw)
    {
        slot.mode
            .store(PointerLockMode::Off.as_u8(), Ordering::Release);
    }
}

/// 从全局映射表移除已销毁句柄槽位。
pub(super) fn unregister_slot(hwnd_raw: isize) {
    if let Some(slot) = slots()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&hwnd_raw)
    {
        slot.mode
            .store(PointerLockMode::Off.as_u8(), Ordering::Release);
    }
}

/// 仅注销本进程鼠标 RawInput 订阅，保留系统 `ClipCursor` 围栏以便平滑回落至 `ConfineToWindow`。
pub(super) fn release_global_raw_only() {
    let rid = RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: std::ptr::null_mut(),
    };
    // SAFETY: `RIDEV_REMOVE` 要求 `hwndTarget == NULL`。
    unsafe {
        let _ = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }
}

/// 仅调用 `ClipCursor(NULL)` 释放系统光标围栏，不动 `RAWINPUT` 订阅。
pub(super) fn release_global_clip_only() {
    // SAFETY: `ClipCursor(NULL)` 为 Win32 标准解锁调用。
    unsafe {
        let _ = ClipCursor(std::ptr::null());
    }
}

/// 查询指定窗口槽位快照（短临界区拷贝，不在锁内调用 Win32 API 或回调）。
fn lookup_slot(hwnd_key: isize) -> Option<Arc<Win32RawSlot>> {
    slots()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&hwnd_key)
        .cloned()
}

/// 会话窗口子类化回调：按模式隔离处理 `WM_INPUT`、窗口几何变化动态围栏刷新及失焦/销毁无条件解锁。
unsafe extern "system" fn raw_input_subclass_proc(
    hwnd: HWND,
    umsg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    _dwrefdata: usize,
) -> LRESULT {
    let hwnd_key = hwnd as isize;
    match umsg {
        WM_INPUT => {
            if let Some(slot) = lookup_slot(hwnd_key)
                && slot.current_mode() == PointerLockMode::RelativeRaw
                && let Some(cb) = &slot.on_delta
            {
                let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
                let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                let copied = unsafe {
                    GetRawInputData(
                        lparam as HRAWINPUT,
                        RID_INPUT,
                        (&mut raw as *mut RAWINPUT).cast(),
                        &mut size,
                        std::mem::size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if copied != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
                    let mouse = unsafe { raw.data.mouse };
                    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0
                        && (mouse.lLastX != 0 || mouse.lLastY != 0)
                    {
                        emit_split_raw_delta(mouse.lLastX, mouse.lLastY, &**cb);
                        let _ = recenter_and_clip_hwnd(hwnd);
                    }
                }
            }
        }
        WM_ENTERSIZEMOVE => {
            if let Some(slot) = lookup_slot(hwnd_key) {
                slot.in_size_move.store(true, Ordering::Release);
            }
            unsafe {
                let _ = ClipCursor(std::ptr::null());
            }
        }
        WM_EXITSIZEMOVE => {
            if let Some(slot) = lookup_slot(hwnd_key) {
                slot.in_size_move.store(false, Ordering::Release);
                refresh_clip_for_mode(hwnd, slot.current_mode());
            }
        }
        WM_SIZE | WM_MOVE | WM_DISPLAYCHANGE => {
            if let Some(slot) = lookup_slot(hwnd_key)
                && !slot.in_size_move.load(Ordering::Acquire)
            {
                refresh_clip_for_mode(hwnd, slot.current_mode());
            }
        }
        WM_KILLFOCUS => {
            if let Some(slot) = lookup_slot(hwnd_key) {
                slot.in_size_move.store(false, Ordering::Release);
            }
            unsafe {
                let _ = ClipCursor(std::ptr::null());
            }
        }
        WM_ACTIVATE => {
            let state = (wparam & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                if let Some(slot) = lookup_slot(hwnd_key) {
                    slot.in_size_move.store(false, Ordering::Release);
                }
                unsafe {
                    let _ = ClipCursor(std::ptr::null());
                }
            } else if let Some(slot) = lookup_slot(hwnd_key)
                && !slot.in_size_move.load(Ordering::Acquire)
            {
                match slot.current_mode() {
                    PointerLockMode::ConfineToWindow => {
                        let _ = clip_hwnd_exact(hwnd);
                    }
                    PointerLockMode::RelativeRaw => {
                        let _ = recenter_and_clip_hwnd(hwnd);
                    }
                    PointerLockMode::Off => {}
                }
            }
        }
        WM_NCDESTROY => {
            if let Some(slot) = lookup_slot(hwnd_key) {
                slot.in_size_move.store(false, Ordering::Release);
            }
            unregister_slot(hwnd_key);
            unsafe {
                let _ = ClipCursor(std::ptr::null());
                let _ = RemoveWindowSubclass(
                    hwnd,
                    Some(raw_input_subclass_proc),
                    CURSOR_LOCK_SUBCLASS_ID,
                );
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, umsg, wparam, lparam) }
}
