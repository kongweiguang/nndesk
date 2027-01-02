//! macOS CoreGraphics / CoreFoundation / ApplicationServices / IOKit FFI 薄层绑定。
//!
//! 设计原因：集中维护 `CGEvent` 常量、framework 链接声明、CapsLock 硬件锁同步
//! 与实时显示器逻辑点查询，避免平台注入主状态机掺杂大量 FFI 细节。
//!
//! @author kongweiguang

use std::ffi::{c_char, c_void};

use nndesk_protocol::MouseButton;

use super::super::{MacLogicalDisplayRect, MouseEventKind, MouseEventPlan};

pub(super) type CfTypeRef = *const c_void;
pub(super) type CgEventSourceRef = *mut c_void;
pub(super) type CgEventRef = *mut c_void;

pub(super) const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
pub(super) const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
pub(super) const K_CG_HID_EVENT_TAP: u32 = 0;
pub(super) const NNDESK_EVENT_SOURCE_USER_DATA: i64 = 0x4E4E_4453; // "NNDS"

// `CGEventType` 枚举常量
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
pub(super) const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

// `IOKit` HID CapsLock 同步常量
const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
const K_IO_HID_PARAM_CONNECT_TYPE: u32 = 1;
const K_IO_HID_CAPS_LOCK_STATE: i32 = 1;

// `CGMouseButton` 枚举常量
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

// `CGEventField` 枚举常量
pub(super) const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
pub(super) const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
pub(super) const K_CG_MOUSE_EVENT_PRESSURE: u32 = 2;
pub(super) const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
pub(super) const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
pub(super) const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
pub(super) const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CgPoint {
    pub(super) x: f64,
    pub(super) y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CFRelease"]
    pub(super) fn cf_release(cf: CfTypeRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    #[link_name = "AXIsProcessTrusted"]
    pub(super) fn ax_is_process_trusted() -> bool;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    #[link_name = "IOServiceMatching"]
    fn io_service_matching(name: *const c_char) -> *mut c_void;
    #[link_name = "IOServiceGetMatchingService"]
    fn io_service_get_matching_service(main_port: u32, matching: *mut c_void) -> u32;
    #[link_name = "IOServiceOpen"]
    fn io_service_open(service: u32, owning_task: u32, r#type: u32, connect: *mut u32) -> i32;
    #[link_name = "IOServiceClose"]
    fn io_service_close(connect: u32) -> i32;
    #[link_name = "IOObjectRelease"]
    fn io_object_release(object: u32) -> i32;
    #[link_name = "IOHIDSetModifierLockState"]
    fn io_hid_set_modifier_lock_state(handle: u32, selector: i32, state: bool) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CGGetActiveDisplayList"]
    fn cg_get_active_display_list(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    #[link_name = "CGMainDisplayID"]
    fn cg_main_display_id() -> u32;
    #[link_name = "CGDisplayBounds"]
    fn cg_display_bounds(display: u32) -> CgRect;
    #[link_name = "CGEventSourceCreate"]
    pub(super) fn cg_event_source_create(state_id: i32) -> CgEventSourceRef;
    #[link_name = "CGEventSourceFlagsState"]
    pub(super) fn cg_event_source_flags_state(state_id: i32) -> u64;
    #[link_name = "CGEventCreate"]
    pub(super) fn cg_event_create(source: CgEventSourceRef) -> CgEventRef;
    #[link_name = "CGEventGetLocation"]
    pub(super) fn cg_event_get_location(event: CgEventRef) -> CgPoint;
    #[link_name = "CGEventGetFlags"]
    pub(super) fn cg_event_get_flags(event: CgEventRef) -> u64;
    #[link_name = "CGEventCreateMouseEvent"]
    pub(super) fn cg_event_create_mouse_event(
        source: CgEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CgPoint,
        mouse_button: u32,
    ) -> CgEventRef;
    #[link_name = "CGEventCreateKeyboardEvent"]
    pub(super) fn cg_event_create_keyboard_event(
        source: CgEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CgEventRef;
    #[link_name = "CGEventCreateScrollWheelEvent2"]
    pub(super) fn cg_event_create_scroll_wheel_event2(
        source: CgEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CgEventRef;
    #[link_name = "CGEventSetType"]
    pub(super) fn cg_event_set_type(event: CgEventRef, event_type: u32);
    #[link_name = "CGEventSetFlags"]
    pub(super) fn cg_event_set_flags(event: CgEventRef, flags: u64);
    #[link_name = "CGEventSetIntegerValueField"]
    pub(super) fn cg_event_set_integer_value_field(event: CgEventRef, field: u32, value: i64);
    #[link_name = "CGEventSetDoubleValueField"]
    pub(super) fn cg_event_set_double_value_field(event: CgEventRef, field: u32, value: f64);
    #[link_name = "CGEventKeyboardSetUnicodeString"]
    pub(super) fn cg_event_keyboard_set_unicode_string(
        event: CgEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    #[link_name = "CGEventPost"]
    pub(super) fn cg_event_post(tap: u32, event: CgEventRef);
}

/// 通过 IOKit `IOHIDSetModifierLockState` 同步 macOS 系统级 CapsLock 锁状态，确保句柄成对释放。
///
/// 设计原因：合成 `FlagsChanged` 并不总能翻转系统硬件 CapsLock 锁；显式调用 IOKit 保证
/// 系统指示态与远端大小写状态一致，失败仅记告警而不阻断后续键盘事件投递。
pub(super) fn set_mac_system_caps_lock(enabled: bool) {
    // SAFETY: `IOServiceMatching` 的字典所有权由 `IOServiceGetMatchingService` 消费；
    // `service` 与 `connect` 在退出前均成对释放/关闭。
    unsafe {
        let matching = io_service_matching(c"IOHIDSystem".as_ptr());
        if matching.is_null() {
            tracing::debug!("创建 IOHIDSystem 匹配字典失败，跳过 CapsLock 硬件态同步");
            return;
        }
        let service = io_service_get_matching_service(K_IO_MAIN_PORT_DEFAULT, matching);
        if service == 0 {
            tracing::debug!("未找到 IOHIDSystem 服务，跳过 CapsLock 硬件态同步");
            return;
        }
        let mut connect = 0u32;
        // 复用 libc 既有 Apple 绑定，避免仅为 mach_task_self 引入 mach2 依赖
        #[allow(deprecated)]
        let task_port = libc::mach_task_self();
        let open_rc = io_service_open(
            service,
            task_port,
            K_IO_HID_PARAM_CONNECT_TYPE,
            &mut connect,
        );
        if open_rc == 0 {
            let set_rc =
                io_hid_set_modifier_lock_state(connect, K_IO_HID_CAPS_LOCK_STATE, enabled);
            if set_rc != 0 {
                tracing::warn!(
                    rc = set_rc,
                    enabled,
                    "IOHIDSetModifierLockState 同步 CapsLock 失败"
                );
            }
            let _ = io_service_close(connect);
        } else {
            tracing::warn!(
                rc = open_rc,
                enabled,
                "打开 IOHIDSystem 参数连接失败，跳过 CapsLock 硬件态同步"
            );
        }
        let _ = io_object_release(service);
    }
}


/// 将纯计划映射为 CoreGraphics 事件类型和创建事件所需的物理按钮。
pub(super) fn mouse_event_type(plan: &MouseEventPlan) -> (u32, u32) {
    let cg_button = match plan.button {
        MouseButton::Left => K_CG_MOUSE_BUTTON_LEFT,
        MouseButton::Right => K_CG_MOUSE_BUTTON_RIGHT,
        MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
            K_CG_MOUSE_BUTTON_CENTER
        }
    };
    let event_type = match plan.kind {
        MouseEventKind::Moved => K_CG_EVENT_MOUSE_MOVED,
        MouseEventKind::Dragged => match plan.button {
            MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DRAGGED,
            MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
            MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                K_CG_EVENT_OTHER_MOUSE_DRAGGED
            }
        },
        MouseEventKind::Down => match plan.button {
            MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_DOWN,
            MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_DOWN,
            MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                K_CG_EVENT_OTHER_MOUSE_DOWN
            }
        },
        MouseEventKind::Up => match plan.button {
            MouseButton::Left => K_CG_EVENT_LEFT_MOUSE_UP,
            MouseButton::Right => K_CG_EVENT_RIGHT_MOUSE_UP,
            MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                K_CG_EVENT_OTHER_MOUSE_UP
            }
        },
    };
    (event_type, cg_button)
}

/// 实时查询全部活跃显示器的 Quartz 浮点逻辑点边界，避免非整数缩放反推精度误差。
pub(super) fn query_all_display_logical_rects() -> Vec<MacLogicalDisplayRect> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: `ids` 容量与 `32` 精确匹配，`CGGetActiveDisplayList` 与 `CGDisplayBounds` 均为只读线程安全 API。
    let rc = unsafe { cg_get_active_display_list(32, ids.as_mut_ptr(), &mut count) };
    if rc != 0 {
        return Vec::new();
    }
    ids.iter()
        .take((count as usize).min(32))
        .map(|&did| {
            let bounds = unsafe { cg_display_bounds(did) };
            MacLogicalDisplayRect {
                origin_x: bounds.origin.x,
                origin_y: bounds.origin.y,
                logical_width: bounds.size.width.max(1.0),
                logical_height: bounds.size.height.max(1.0),
            }
        })
        .collect()
}

/// 实时查询主显示器的 Quartz 逻辑点边界作为兜底拓扑。
pub(super) fn query_main_display_logical_rect() -> MacLogicalDisplayRect {
    // SAFETY: `CGMainDisplayID` 与 `CGDisplayBounds` 均为线程安全只读 CoreGraphics API。
    let bounds = unsafe { cg_display_bounds(cg_main_display_id()) };
    MacLogicalDisplayRect {
        origin_x: bounds.origin.x,
        origin_y: bounds.origin.y,
        logical_width: bounds.size.width.max(1.0),
        logical_height: bounds.size.height.max(1.0),
    }
}
