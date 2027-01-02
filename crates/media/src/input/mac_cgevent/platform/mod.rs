//! macOS `CGEvent` 键鼠输入注入器平台实现。
//!
//! @author kongweiguang

mod ffi;
mod injector;

use std::{
    collections::HashMap,
    ptr,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{MacKeyboardLayout, MouseButton};

use self::ffi::{
    CfTypeRef, CgEventRef, CgEventSourceRef, CgPoint, K_CG_EVENT_FLAGS_CHANGED,
    K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_CG_EVENT_SOURCE_STATE_PRIVATE,
    K_CG_EVENT_SOURCE_USER_DATA, K_CG_HID_EVENT_TAP, K_CG_MOUSE_EVENT_BUTTON_NUMBER,
    K_CG_MOUSE_EVENT_CLICK_STATE, K_CG_MOUSE_EVENT_DELTA_X, K_CG_MOUSE_EVENT_DELTA_Y,
    K_CG_MOUSE_EVENT_NUMBER, K_CG_MOUSE_EVENT_PRESSURE, NNDESK_EVENT_SOURCE_USER_DATA,
    ax_is_process_trusted, cf_release, cg_event_create, cg_event_create_keyboard_event,
    cg_event_create_mouse_event, cg_event_get_flags, cg_event_get_location,
    cg_event_keyboard_set_unicode_string, cg_event_post, cg_event_set_double_value_field,
    cg_event_set_flags, cg_event_set_integer_value_field, cg_event_set_type,
    cg_event_source_create, cg_event_source_flags_state, mouse_event_type,
    query_all_display_logical_rects, query_main_display_logical_rect, set_mac_system_caps_lock,
};
use super::{
    CG_EVENT_FLAG_ALPHA_SHIFT, MacHighResWheelAccumulator, MacKeyEventKind, MacKeyEventPlan,
    MacKeyboardLifecycle, MacLogicalDisplayRect, MacMouseLifecycle, MouseEventPlan,
    chunk_unicode_for_cgevent, compose_cg_flags,
};

/// 辅助功能权限缓存刷新周期（500ms），兼顾高频 500Hz 鼠标注入零开销与授权后秒级生效。
const AX_TRUST_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

/// macOS `CGEvent` 键鼠注入器：基于统一 USB HID 0x07 键码枢纽、实时 `CGDisplayBounds` 浮点逻辑坐标与 `AXIsProcessTrusted` 权限守卫。
pub struct MacCgEventInjector {
    pub(super) event_source: CgEventSourceRef,
    pub(super) displays: HashMap<u16, MacLogicalDisplayRect>,
    pub(super) primary_display_id: Option<u16>,
    pub(super) keyboard_layout: MacKeyboardLayout,
    pub(super) mouse_state: MacMouseLifecycle,
    pub(super) keyboard: MacKeyboardLifecycle,
    pub(super) wheel_accumulator: MacHighResWheelAccumulator,
    ax_trusted_cache: Option<(Instant, bool)>,
}

// SAFETY: `MacCgEventInjector` 由单一输入注入线程独占持有，`CGEventSourceRef` 为线程安全 CoreGraphics 句柄。
unsafe impl Send for MacCgEventInjector {}

impl MacCgEventInjector {
    /// 按初始显示器拓扑创建 macOS `CGEvent` 键鼠注入器：使用私有事件源隔离本地物理键盘态，
    /// 并通过 `CGEventSourceFlagsState` 读取系统初始 CapsLock 锁状态。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        // SAFETY: 创建私有事件源隔离物理键盘污染，并通过组合会话标志位读取真实 CapsLock 锁态。
        let event_source = unsafe { cg_event_source_create(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
        let caps_lock_on = unsafe {
            (cg_event_source_flags_state(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION)
                & CG_EVENT_FLAG_ALPHA_SHIFT)
                != 0
        };
        let main_bounds = query_main_display_logical_rect();
        let initial_cursor = (
            main_bounds.origin_x + main_bounds.logical_width * 0.5,
            main_bounds.origin_y + main_bounds.logical_height * 0.5,
        );

        let mut injector = Self {
            event_source,
            displays: HashMap::new(),
            primary_display_id: None,
            keyboard_layout: MacKeyboardLayout::Ansi,
            mouse_state: MacMouseLifecycle::new(initial_cursor),
            keyboard: MacKeyboardLifecycle::new(caps_lock_on),
            wheel_accumulator: MacHighResWheelAccumulator::new(),
            ax_trusted_cache: None,
        };
        injector.apply_displays(displays);
        injector
    }

    /// 配置物理键盘 ANSI / ISO 布局（用于精确区分 `0x0A` 与 `0x32`）。
    pub fn set_keyboard_layout(&mut self, layout: MacKeyboardLayout) {
        self.keyboard_layout = layout;
    }

    /// 更新内部显示器逻辑点拓扑缓存：优先匹配 CoreGraphics 实时浮点 `CGDisplayBounds`，
    /// 消除 4K / MacBook 非整数缩放档位由整数 `scale_percent` 反推导致的 4~8pt 右下角偏移。
    pub(super) fn apply_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.displays.clear();
        self.primary_display_id = None;
        let live_bounds = query_all_display_logical_rects();
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            let exact_rect = live_bounds
                .iter()
                .find(|rect| {
                    (rect.origin_x - f64::from(info.x)).abs() <= 1.5
                        && (rect.origin_y - f64::from(info.y)).abs() <= 1.5
                })
                .copied()
                .unwrap_or_else(|| MacLogicalDisplayRect::from_display_info(&info));
            self.displays.insert(info.id, exact_rect);
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.displays.keys().copied().min();
        }
    }

    /// 解析目标显示器的逻辑点边界，缺失时回退主屏或实时查询 `CGMainDisplayID`。
    pub(super) fn resolve_display(&self, display_id: u16) -> MacLogicalDisplayRect {
        if let Some(rect) = self.displays.get(&display_id) {
            return *rect;
        }
        if let Some(primary) = self
            .primary_display_id
            .and_then(|id| self.displays.get(&id))
        {
            return *primary;
        }
        query_main_display_logical_rect()
    }

    /// 检查当前进程是否已获 macOS 辅助功能（Accessibility）授权（带 500ms 缓存，避免高频事件开销）。
    pub(super) fn ensure_accessibility_trusted(&mut self) -> Result<(), AppError> {
        let now = Instant::now();
        let trusted = match self.ax_trusted_cache {
            Some((checked_at, cached))
                if now.saturating_duration_since(checked_at) < AX_TRUST_RECHECK_INTERVAL =>
            {
                cached
            }
            _ => {
                // SAFETY: `AXIsProcessTrusted` 为只读非阻塞系统权限查询。
                let current = unsafe { ax_is_process_trusted() };
                self.ax_trusted_cache = Some((now, current));
                current
            }
        };
        if !trusted {
            return Err(AppError::PermissionDenied(
                "macOS 缺少辅助功能（Accessibility）权限，键鼠事件被系统静默丢弃；请在「系统设置 -> 隐私与安全性 -> 辅助功能」勾选 nnDesk".to_owned(),
            ));
        }
        Ok(())
    }

    /// 将事件附带权威 `CGEventFlags` 与 NNDesk 来源标记投递至 `kCGHIDEventTap` 后释放。
    /// 只继承系统事件的 NonCoalesced 位，鼠标/滚轮强制该位，键盘则保持原有语义。
    pub(super) fn post_event(
        &mut self,
        event: CgEventRef,
        flags: u64,
        ensure_non_coalesced: bool,
    ) -> Result<(), AppError> {
        if event.is_null() {
            return Err(AppError::PermissionDenied(
                "创建 CGEvent 失败，请检查 macOS 辅助功能（Accessibility）权限".to_owned(),
            ));
        }
        if let Err(err) = self.ensure_accessibility_trusted() {
            // SAFETY: 权限不足提前返回前必须释放已创建的 `CGEventRef`，防止内核句柄泄漏。
            unsafe { cf_release(event as CfTypeRef) };
            return Err(err);
        }
        // SAFETY: `event` 非空且由本函数负责最终 `CFRelease`；读取标志不会转移所有权。
        unsafe {
            let existing_flags = cg_event_get_flags(event);
            cg_event_set_flags(
                event,
                compose_cg_flags(flags, existing_flags, ensure_non_coalesced),
            );
            cg_event_set_integer_value_field(
                event,
                K_CG_EVENT_SOURCE_USER_DATA,
                NNDESK_EVENT_SOURCE_USER_DATA,
            );
            cg_event_post(K_CG_HID_EVENT_TAP, event);
            cf_release(event as CfTypeRef);
        }
        Ok(())
    }

    /// 将纯状态机生成的运动计划交给统一 FFI 执行器，保留相对移动的 delta。
    /// 先完成权限预检，避免授权失败后仍留下已移动的内部坐标。
    pub(super) fn send_mouse_motion(
        &mut self,
        pos: (f64, f64),
        delta: Option<(i32, i32)>,
    ) -> Result<(), AppError> {
        self.ensure_accessibility_trusted()?;
        let flags = self.keyboard.mouse_cg_flags();
        let plan = self.mouse_state.plan_mouse_motion(pos, delta, flags);
        self.execute_mouse_plan(&plan)
    }

    /// 按下时只采样一次真实光标，再由状态机决定是否补 Motion/Drag；抬起不采样。
    /// 权限预检先于任何生命周期变更，防止拒绝投递后留下幽灵按键。
    pub(super) fn send_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        target_pos: Option<(f64, f64)>,
    ) -> Result<(), AppError> {
        self.ensure_accessibility_trusted()?;
        let flags = self.keyboard.mouse_cg_flags();
        let plans = if pressed {
            let observed = self.query_observed_cursor_pos();
            self.mouse_state.plan_mouse_press(
                button,
                target_pos,
                observed,
                flags,
                Instant::now(),
            )
        } else {
            self.mouse_state
                .plan_mouse_release(button, target_pos, flags)
        };
        self.execute_mouse_plans(&plans)
    }

    /// 通过临时 CGEvent 读取真实光标位置；创建失败或坐标非有限时回退且始终释放句柄。
    fn query_observed_cursor_pos(&self) -> (f64, f64) {
        // SAFETY: `CGEventCreate` 接受空 source，返回的临时事件由本函数独占并释放。
        let event = unsafe { cg_event_create(ptr::null_mut()) };
        if event.is_null() {
            return self.mouse_state.cursor_pos();
        }
        // SAFETY: `event` 是有效的临时 CGEvent，读取坐标后立即释放。
        let point = unsafe {
            let point = cg_event_get_location(event);
            cf_release(event as CfTypeRef);
            point
        };
        if point.x.is_finite() && point.y.is_finite() {
            (point.x, point.y)
        } else {
            self.mouse_state.cursor_pos()
        }
    }

    /// 按计划顺序投递，前面的 Motion/Drag 成功后才继续 Down/Up，失败时保留原错误。
    fn execute_mouse_plans(&mut self, plans: &[MouseEventPlan]) -> Result<(), AppError> {
        for plan in plans {
            self.execute_mouse_plan(plan)?;
        }
        Ok(())
    }

    /// 统一写入所有鼠标字段，避免 Down、Drag、Up 各自遗漏 numbering/pressure/clickState。
    pub(super) fn execute_mouse_plan(&mut self, plan: &MouseEventPlan) -> Result<(), AppError> {
        let (event_type, cg_button) = mouse_event_type(plan);
        let pt = CgPoint {
            x: plan.pos.0,
            y: plan.pos.1,
        };
        // SAFETY: `event_source` 允许为空或有效句柄，返回的事件立即转交 `post_event` 释放。
        let event = unsafe {
            cg_event_create_mouse_event(self.event_source, event_type, pt, cg_button)
        };
        if event.is_null() {
            return Err(AppError::PermissionDenied(
                "创建鼠标 CGEvent 失败".to_owned(),
            ));
        }
        // SAFETY: `event` 非空；所有字段值均由纯状态机生成，投递后由 `post_event` 释放。
        unsafe {
            cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_NUMBER, plan.event_number);
            cg_event_set_integer_value_field(
                event,
                K_CG_MOUSE_EVENT_CLICK_STATE,
                plan.click_state,
            );
            cg_event_set_double_value_field(event, K_CG_MOUSE_EVENT_PRESSURE, plan.pressure);
            if let Some(number) = plan.button_number {
                cg_event_set_integer_value_field(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER, number);
            }
            if let Some((dx, dy)) = plan.delta {
                cg_event_set_integer_value_field(
                    event,
                    K_CG_MOUSE_EVENT_DELTA_X,
                    i64::from(dx),
                );
                cg_event_set_integer_value_field(
                    event,
                    K_CG_MOUSE_EVENT_DELTA_Y,
                    i64::from(dy),
                );
            }
        }
        self.post_event(event, plan.flags, true)
    }

    /// 执行由 `MacKeyboardLifecycle` 产出的单条键盘事件计划；修饰键与 CapsLock 强制转为 `FlagsChanged`。
    pub(super) fn execute_key_plan(&mut self, plan: &MacKeyEventPlan) -> Result<(), AppError> {
        if let Some(enabled) = plan.target_caps_lock {
            set_mac_system_caps_lock(enabled);
        }
        let key_down = matches!(plan.kind, MacKeyEventKind::KeyDown);
        // SAFETY: 构造键盘事件并交由 `post_event` 释放；修饰/锁键覆写类型为 `kCGEventFlagsChanged`。
        let event = unsafe {
            cg_event_create_keyboard_event(self.event_source, plan.keycode, key_down)
        };
        if plan.kind == MacKeyEventKind::FlagsChanged && !event.is_null() {
            unsafe { cg_event_set_type(event, K_CG_EVENT_FLAGS_CHANGED) };
        }
        self.post_event(event, plan.flags, false)
    }

    /// 将 UTF-8 文本按 Grapheme 簇且每块 <= 20 UTF-16 码元注入 macOS 键盘流（传 `flags = 0` 不受锁态干扰）。
    pub(super) fn send_unicode_text(&mut self, text: &str) -> Result<(), AppError> {
        for chunk in chunk_unicode_for_cgevent(text) {
            let flags = 0u64;
            // SAFETY: 虚拟键码 0 配合 `CGEventKeyboardSetUnicodeString` 发送纯 Unicode 字符事件。
            let down = unsafe { cg_event_create_keyboard_event(self.event_source, 0, true) };
            if down.is_null() {
                return Err(AppError::PermissionDenied(
                    "创建 Unicode key-down CGEvent 失败".to_owned(),
                ));
            }
            unsafe {
                cg_event_keyboard_set_unicode_string(down, chunk.len(), chunk.as_ptr());
            }
            self.post_event(down, flags, false)?;

            let up = unsafe { cg_event_create_keyboard_event(self.event_source, 0, false) };
            if up.is_null() {
                return Err(AppError::PermissionDenied(
                    "创建 Unicode key-up CGEvent 失败".to_owned(),
                ));
            }
            unsafe {
                cg_event_keyboard_set_unicode_string(up, chunk.len(), chunk.as_ptr());
            }
            self.post_event(up, flags, false)?;
        }
        Ok(())
    }
}

impl Drop for MacCgEventInjector {
    fn drop(&mut self) {
        let _ = self.release_all_modifiers();
        if !self.event_source.is_null() {
            // SAFETY: `self.event_source` 由 `CGEventSourceCreate` 创建且归本实例独占。
            unsafe { cf_release(self.event_source as CfTypeRef) };
            self.event_source = ptr::null_mut();
        }
    }
}

