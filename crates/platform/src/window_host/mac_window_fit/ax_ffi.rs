//! macOS `ApplicationServices` (`AXUIElement`) 与 `CoreFoundation` / `CoreGraphics` 底层 FFI 封装。
//!
//! 设计约束：
//! - 所有对外调用前必须先经 [`ensure_accessibility_trusted`] 检查 `AXIsProcessTrusted()`；
//! - 所有构造或拷贝得到的 `AXUIElement` 必须立即设置 `0.15s`（`AXUIElementSetMessagingTimeout`）超时，
//!   防止无响应目标应用拖死宿主线程；
//! - 全部 `+1` 持有权的 CoreFoundation 对象由 [`CfOwned`] RAII 托管，杜绝错误路径泄漏。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{ffi::c_void, ptr, sync::OnceLock};

use super::MAC_AX_MESSAGING_TIMEOUT_SECS;
use crate::{error::InfraError, platform::viewport_ledger::WindowRect};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFBooleanRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXValueRef = *const c_void;
type CGEventSourceRef = *const c_void;
type CGEventRef = *const c_void;
type CFIndex = isize;
type CFTypeID = usize;
type AXError = i32;

const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_VALUE_TYPE_CGPOINT: u32 = 1;
const K_AX_VALUE_TYPE_CGSIZE: u32 = 2;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const K_VK_ANSI_EQUAL: u16 = 0x18;
const K_VK_ANSI_MINUS: u16 = 0x1B;
const MAX_ZOOM_KEY_REPEAT: u32 = 12;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    fn CFArrayGetTypeID() -> CFTypeID;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut libc::pid_t) -> AXError;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> AXValueRef;
    fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

type GetWindowFn = unsafe extern "C" fn(AXUIElementRef, *mut u32) -> AXError;

/// CoreFoundation `+1` 持有权 RAII 包装，离开作用域时自动 `CFRelease`。
pub(super) struct CfOwned(CFTypeRef);

impl CfOwned {
    /// 接管一个已由 Create/Copy API 分配且拥有 `+1` 引用计数的指针。
    fn from_owned(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    /// 对借用指针增加一次引用计数后转为独占托管。
    fn retain(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` 已确认非空且来源于有效 CoreFoundation 容器，调用 `CFRetain` 符合 CF 引用计数规则。
        let retained = unsafe { CFRetain(raw) };
        Self::from_owned(retained)
    }

    /// 返回底层只读指针，不转移所有权。
    pub(super) fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` 恒为非空且由本实例独占一次 `+1` CoreFoundation 引用计数。
        unsafe { CFRelease(self.0) };
    }
}

/// 校验当前进程已获 macOS 辅助功能（Accessibility）授权；未授权时直接拒绝所有 AX 操作。
pub(super) fn ensure_accessibility_trusted() -> Result<(), InfraError> {
    // SAFETY: `AXIsProcessTrusted` 为无参数系统权限只读查询。
    let trusted = unsafe { AXIsProcessTrusted() };
    if !trusted {
        return Err(InfraError::PermissionDenied {
            action: "mac_window_fit",
            reason: "缺少 macOS 辅助功能（Accessibility）权限，拒绝调用 AXUIElement".to_owned(),
        });
    }
    Ok(())
}

/// 为任意 `AXUIElement` 应用统一的 0.15s IPC 消息超时，防止卡死的目标进程阻塞宿主。
fn apply_messaging_timeout(element: AXUIElementRef) {
    // SAFETY: `element` 为非空有效 `AXUIElementRef`，超时值为有限正浮点数 0.15s。
    let _ = unsafe { AXUIElementSetMessagingTimeout(element, MAC_AX_MESSAGING_TIMEOUT_SECS) };
}

/// 构造 UTF-8 `CFStringRef` 包装，用于传递 AX 属性名与动作名。
fn cf_string(text: &str) -> Result<CfOwned, InfraError> {
    let len = CFIndex::try_from(text.len())
        .map_err(|_| InfraError::invalid_input("ax_attr", "CFString 长度溢出"))?;
    // SAFETY: `text.as_ptr()` 在 `len` 字节范围内有效，`alloc` 传空使用默认分配器。
    let raw = unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            text.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfOwned::from_owned(raw).ok_or_else(|| InfraError::SystemControl {
        action: "mac_cf_string",
        reason: format!("创建 CFString 失败：{text}"),
    })
}

/// 动态解析私有但长期稳定的 `_AXUIElementGetWindow`，实现 `AXUIElement` 与 `CGWindowID` 精确一一映射。
fn get_window_id_of(element: AXUIElementRef) -> Option<u32> {
    static RESOLVER: OnceLock<Option<GetWindowFn>> = OnceLock::new();
    let func = (*RESOLVER.get_or_init(|| {
        // SAFETY: `RTLD_DEFAULT` 查表仅读取已链接的 `ApplicationServices` 符号地址，不执行代码。
        let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: `_AXUIElementGetWindow` 在 macOS ApplicationServices 中遵循
            // `AXError (*)(AXUIElementRef, CGWindowID *)` C ABI。
            Some(unsafe { std::mem::transmute::<*mut c_void, GetWindowFn>(sym) })
        }
    }))?;
    let mut wid = 0u32;
    // SAFETY: `element` 为有效 `AXUIElementRef`，`wid` 为栈上可写 `u32`。
    let status = unsafe { func(element, &mut wid) };
    (status == K_AX_ERROR_SUCCESS && wid != 0).then_some(wid)
}

/// 读取 `AXUIElement` 的指定属性并返回 `+1` 托管对象；不存在或超时返回 `None`。
fn copy_attr(element: AXUIElementRef, attr: &str) -> Option<CfOwned> {
    let key = cf_string(attr).ok()?;
    let mut value: CFTypeRef = ptr::null();
    // SAFETY: `element`、`key` 有效，`value` 为接收输出的栈上指针。
    let status = unsafe { AXUIElementCopyAttributeValue(element, key.as_ptr(), &mut value) };
    if status != K_AX_ERROR_SUCCESS {
        return None;
    }
    CfOwned::from_owned(value)
}

/// 校验一个 `CfOwned` 是否确实是 `AXUIElement`，并在确认后立即挂载 0.15s 消息超时。
fn into_ax_element(obj: CfOwned) -> Option<CfOwned> {
    // SAFETY: `obj.as_ptr()` 非空，调用 CF/AX 类型 ID 比较函数无副作用。
    let is_ax = unsafe { CFGetTypeID(obj.as_ptr()) == AXUIElementGetTypeID() };
    if !is_ax {
        return None;
    }
    apply_messaging_timeout(obj.as_ptr());
    Some(obj)
}

/// 读取当前前台应用的焦点窗口，返回 `(pid, cg_window_id)`。
pub(super) fn foreground_window_pid_and_id() -> Result<Option<(i32, u32)>, InfraError> {
    ensure_accessibility_trusted()?;
    // SAFETY: `AXUIElementCreateSystemWide` 返回 `+1` 系统级 AX 句柄。
    let Some(sys) = CfOwned::from_owned(unsafe { AXUIElementCreateSystemWide() }) else {
        return Ok(None);
    };
    apply_messaging_timeout(sys.as_ptr());

    let Some(app) = copy_attr(sys.as_ptr(), "AXFocusedApplication").and_then(into_ax_element)
    else {
        return Ok(None);
    };
    let mut pid: libc::pid_t = 0;
    // SAFETY: `app` 为有效 `AXUIElementRef`，`pid` 为栈上可写指针。
    if unsafe { AXUIElementGetPid(app.as_ptr(), &mut pid) } != K_AX_ERROR_SUCCESS || pid <= 0 {
        return Ok(None);
    }
    let window = copy_attr(app.as_ptr(), "AXFocusedWindow")
        .and_then(into_ax_element)
        .or_else(|| copy_attr(app.as_ptr(), "AXMainWindow").and_then(into_ax_element));
    let Some(window) = window else {
        return Ok(None);
    };
    Ok(get_window_id_of(window.as_ptr()).map(|wid| (pid, wid)))
}

/// 创建应用级 `AXUIElement` 并立即设置 0.15s 超时。
fn create_app_element(pid: i32) -> Option<CfOwned> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: `pid > 0` 为合法 POSIX 进程号，返回 `+1` 持有权的 `AXUIElementRef`。
    let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid) })?;
    apply_messaging_timeout(app.as_ptr());
    Some(app)
}

/// 在目标进程的全部 AX 窗口（`AXWindows` + `AXFocusedWindow` + `AXMainWindow`）中按精确 `CGWindowID` 查找。
///
/// 设计取舍：绝不退化为 `windows[0]`，防止多窗口应用误操作错误窗口。
pub(super) fn find_window_element(pid: i32, target_wid: u32) -> Option<(CfOwned, CfOwned)> {
    let app = create_app_element(pid)?;
    if let Some(array) = copy_attr(app.as_ptr(), "AXWindows") {
        // SAFETY: `array.as_ptr()` 非空，校验其确实为 `CFArray` 后遍历元素。
        if unsafe { CFGetTypeID(array.as_ptr()) == CFArrayGetTypeID() } {
            // SAFETY: 已确认 `array` 为 `CFArrayRef`。
            let count = unsafe { CFArrayGetCount(array.as_ptr()) };
            for idx in 0..count {
                // SAFETY: `0 <= idx < count`，返回数组内的借用元素指针。
                let raw = unsafe { CFArrayGetValueAtIndex(array.as_ptr(), idx) };
                if let Some(elem) = CfOwned::retain(raw).and_then(into_ax_element)
                    && get_window_id_of(elem.as_ptr()) == Some(target_wid)
                {
                    return Some((app, elem));
                }
            }
        }
    }
    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(elem) = copy_attr(app.as_ptr(), attr).and_then(into_ax_element)
            && get_window_id_of(elem.as_ptr()) == Some(target_wid)
        {
            return Some((app, elem));
        }
    }
    None
}

/// 读取窗口的全局点坐标矩形（`AXPosition` + `AXSize`）。
pub(super) fn read_window_rect(window: AXUIElementRef) -> Option<WindowRect> {
    let pos_val = copy_attr(window, "AXPosition")?;
    let size_val = copy_attr(window, "AXSize")?;
    // SAFETY: 检查两个返回值均为 `AXValueRef` 后再解包为 `CGPoint`/`CGSize`。
    let types_ok = unsafe {
        CFGetTypeID(pos_val.as_ptr()) == AXValueGetTypeID()
            && CFGetTypeID(size_val.as_ptr()) == AXValueGetTypeID()
    };
    if !types_ok {
        return None;
    }
    let mut point = CGPoint::default();
    let mut size = CGSize::default();
    // SAFETY: 指针类型与 `K_AX_VALUE_TYPE_CGPOINT` / `K_AX_VALUE_TYPE_CGSIZE` 严格匹配。
    let ok = unsafe {
        AXValueGetValue(
            pos_val.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&raw mut point).cast::<c_void>(),
        ) != 0
            && AXValueGetValue(
                size_val.as_ptr(),
                K_AX_VALUE_TYPE_CGSIZE,
                (&raw mut size).cast::<c_void>(),
            ) != 0
    };
    if !ok {
        return None;
    }
    Some(WindowRect::new(
        point.x.round() as i32,
        point.y.round() as i32,
        size.width.round() as i32,
        size.height.round() as i32,
    ))
}

/// 读取布尔类 AX 属性（如 `AXMinimized`、`AXFullScreen`）；属性缺失时返回 `false`。
pub(super) fn read_bool_attr(window: AXUIElementRef, attr: &str) -> bool {
    let Some(val) = copy_attr(window, attr) else {
        return false;
    };
    // SAFETY: 先检查 `CFBooleanGetTypeID()` 再解包，避免把非布尔对象传给 `CFBooleanGetValue`。
    unsafe {
        CFGetTypeID(val.as_ptr()) == CFBooleanGetTypeID() && CFBooleanGetValue(val.as_ptr()) != 0
    }
}

/// 写入布尔类 AX 属性。
pub(super) fn set_bool_attr(
    element: AXUIElementRef,
    attr: &str,
    value: bool,
    action: &'static str,
) -> Result<(), InfraError> {
    let key = cf_string(attr)?;
    // SAFETY: `kCFBooleanTrue`/`kCFBooleanFalse` 为 CoreFoundation 进程级只读静态常量。
    let cf_bool = unsafe {
        if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    };
    // SAFETY: `element`、`key`、`cf_bool` 均合法且有效。
    let status = unsafe { AXUIElementSetAttributeValue(element, key.as_ptr(), cf_bool) };
    if status != K_AX_ERROR_SUCCESS {
        return Err(InfraError::SystemControl {
            action,
            reason: format!("设置 AX 属性 {attr} 失败（AXError={status}）"),
        });
    }
    Ok(())
}

/// 通过 `AXSize` → `AXPosition` → `AXSize` 三步设置窗口矩形，规避 macOS 跨屏时单次设尺寸被旧屏幕钳制的问题。
pub(super) fn set_window_rect(window: AXUIElementRef, rect: WindowRect) -> Result<(), InfraError> {
    let size = CGSize {
        width: f64::from(rect.width.max(1)),
        height: f64::from(rect.height.max(1)),
    };
    let point = CGPoint {
        x: f64::from(rect.x),
        y: f64::from(rect.y),
    };
    // SAFETY: 传入指向栈上 `CGSize`/`CGPoint` 的有效指针，`AXValueCreate` 拷贝值并返回 `+1` 对象。
    let size_val = CfOwned::from_owned(unsafe {
        AXValueCreate(K_AX_VALUE_TYPE_CGSIZE, (&raw const size).cast::<c_void>())
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_set_rect",
        reason: "创建 AXSize AXValue 失败".to_owned(),
    })?;
    // SAFETY: 同上。
    let pos_val = CfOwned::from_owned(unsafe {
        AXValueCreate(K_AX_VALUE_TYPE_CGPOINT, (&raw const point).cast::<c_void>())
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_set_rect",
        reason: "创建 AXPosition AXValue 失败".to_owned(),
    })?;

    let size_key = cf_string("AXSize")?;
    let pos_key = cf_string("AXPosition")?;
    // SAFETY: 所有指针均有效且处于本函数生命周期内；三步顺序（size→pos→size）与参考实现一致。
    let s1 = unsafe { AXUIElementSetAttributeValue(window, size_key.as_ptr(), size_val.as_ptr()) };
    // SAFETY: 同上。
    let s2 = unsafe { AXUIElementSetAttributeValue(window, pos_key.as_ptr(), pos_val.as_ptr()) };
    // SAFETY: 同上。
    let s3 = unsafe { AXUIElementSetAttributeValue(window, size_key.as_ptr(), size_val.as_ptr()) };
    if s2 != K_AX_ERROR_SUCCESS || (s1 != K_AX_ERROR_SUCCESS && s3 != K_AX_ERROR_SUCCESS) {
        return Err(InfraError::SystemControl {
            action: "mac_set_rect",
            reason: format!("设置 AX 窗口位置/尺寸失败（s1={s1}, s2={s2}, s3={s3}）"),
        });
    }
    Ok(())
}

/// 激活并前置窗口后发送 `Cmd+=` / `Cmd+-` 字号调节事件。
pub(super) fn send_cmd_zoom_steps(
    app: AXUIElementRef,
    window: AXUIElementRef,
    steps: i32,
) -> Result<(), InfraError> {
    if steps == 0 {
        return Ok(());
    }
    let _ = set_bool_attr(app, "AXFrontmost", true, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXMinimized", false, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXMain", true, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXFocused", true, "mac_send_zoom_steps");
    if let Ok(raise) = cf_string("AXRaise") {
        // SAFETY: `window` 与 `raise` 均有效，`AXRaise` 动作失败不引发内存问题。
        let _ = unsafe { AXUIElementPerformAction(window, raise.as_ptr()) };
    }

    // SAFETY: 创建系统 HID 事件源，返回 `+1` CoreFoundation 对象。
    let source = CfOwned::from_owned(unsafe {
        CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE)
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_send_zoom_steps",
        reason: "创建 CGEventSource 失败".to_owned(),
    })?;
    let keycode = if steps > 0 {
        K_VK_ANSI_EQUAL
    } else {
        K_VK_ANSI_MINUS
    };
    let count = steps.unsigned_abs().min(MAX_ZOOM_KEY_REPEAT);

    for _ in 0..count {
        // SAFETY: `source` 为有效 `CGEventSourceRef`，返回的键盘事件由 `CfOwned` 释放。
        let down = CfOwned::from_owned(unsafe {
            CGEventCreateKeyboardEvent(source.as_ptr(), keycode, true)
        })
        .ok_or_else(|| InfraError::SystemControl {
            action: "mac_send_zoom_steps",
            reason: "创建 CGEvent 按下事件失败".to_owned(),
        })?;
        // SAFETY: 同上。
        let up = CfOwned::from_owned(unsafe {
            CGEventCreateKeyboardEvent(source.as_ptr(), keycode, false)
        })
        .ok_or_else(|| InfraError::SystemControl {
            action: "mac_send_zoom_steps",
            reason: "创建 CGEvent 抬起事件失败".to_owned(),
        })?;
        // SAFETY: `down`/`up` 为刚创建的有效 `CGEventRef`，附加 Command 修饰符后投递至 HID 事件流。
        unsafe {
            CGEventSetFlags(down.as_ptr(), K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventSetFlags(up.as_ptr(), K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(K_CG_HID_EVENT_TAP, down.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, up.as_ptr());
        }
    }
    Ok(())
}
