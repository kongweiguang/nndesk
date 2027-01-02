//! `MacCgEventInjector` 的 `InputInjector` 特征实现。
//!
//! 设计原因：将事件分派、滚轮 `Shift+Scroll` 剥离与相对移动安全区回弹逻辑从
//! CoreGraphics 底层执行辅助中拆出，保持 `platform/mod.rs` 规模可控且职责清晰。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_protocol::{
    KeyState, MacKeyboardLayout, ModifierFlags, ReliableInputEvent,
    hid::{hid_to_mac_keycode, hid_to_mac_keycode_for_layout, resolve_hid_usage},
};

use super::{
    MacCgEventInjector,
    ffi::{cg_event_create_scroll_wheel_event2, query_main_display_logical_rect},
};
use crate::input::mac_cgevent::{
    CG_EVENT_FLAG_SHIFT, NX_DEVICE_LSHIFT_MASK, NX_DEVICE_RSHIFT_MASK,
    map_normalized_to_mac_logical_point,
};

impl InputInjector for MacCgEventInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let Some(mac_kc) = (match self.keyboard_layout {
                    MacKeyboardLayout::Ansi => hid_to_mac_keycode(hid),
                    layout => hid_to_mac_keycode_for_layout(hid, layout),
                }) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                // 与鼠标一致，先预检再更新修饰键和按键表，避免未投递的 Cmd 污染后续鼠标 flags。
                self.ensure_accessibility_trusted()?;
                let plan = self
                    .keyboard
                    .plan_key_event(hid, mac_kc, pressed, *modifiers);
                self.execute_key_plan(&plan)
            }
            ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let target_pos = (*pos).map(|coord| {
                    let display = self.resolve_display(*display_id);
                    map_normalized_to_mac_logical_point(display, coord.x, coord.y)
                });
                self.send_mouse_button(*button, *state == KeyState::Pressed, target_pos)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let shift_held = self
                    .keyboard
                    .modifier_flags()
                    .contains(ModifierFlags::SHIFT);
                let Some(action) = self.wheel_accumulator.compute_action(
                    *delta_x,
                    *delta_y,
                    *high_resolution,
                    shift_held,
                ) else {
                    return Ok(());
                };
                let wheel_count = if action.wheel_x != 0 { 2 } else { 1 };
                // SAFETY: 非变参 `CGEventCreateScrollWheelEvent2` 在 arm64/x86_64 ABI 下均完全安全。
                let ev = unsafe {
                    cg_event_create_scroll_wheel_event2(
                        self.event_source,
                        action.unit as u32,
                        wheel_count,
                        action.wheel_y,
                        action.wheel_x,
                        0,
                    )
                };
                let mut flags = self.keyboard.mouse_cg_flags();
                if action.clear_shift_flag {
                    flags &=
                        !(CG_EVENT_FLAG_SHIFT | NX_DEVICE_LSHIFT_MASK | NX_DEVICE_RSHIFT_MASK);
                }
                self.post_event(ev, flags, true)
            }
            ReliableInputEvent::ReleaseAllModifiers => self.release_all_modifiers(),
        }
    }

    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        let display = self.resolve_display(display_id);
        let pos = map_normalized_to_mac_logical_point(display, x_norm, y_norm);
        self.send_mouse_motion(pos, None)
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let bounds = self
            .primary_display_id
            .and_then(|id| self.displays.get(&id).copied())
            .unwrap_or_else(query_main_display_logical_rect);
        let cursor_pos = self.mouse_state.cursor_pos();
        let mut next_x = cursor_pos.0 + f64::from(dx);
        let mut next_y = cursor_pos.1 + f64::from(dy);

        // 临近屏幕边界 5% 安全区时回弹到屏幕中心，同时保留真实 delta 写入，确保 FPS/Pointer Lock 连续旋转不撞墙。
        let margin = (bounds.logical_width.min(bounds.logical_height) * 0.05).max(32.0);
        let min_x = bounds.origin_x + margin;
        let max_x = bounds.origin_x + (bounds.logical_width - margin).max(0.0);
        let min_y = bounds.origin_y + margin;
        let max_y = bounds.origin_y + (bounds.logical_height - margin).max(0.0);
        if next_x < min_x || next_x > max_x || next_y < min_y || next_y > max_y {
            next_x = bounds.origin_x + bounds.logical_width * 0.5;
            next_y = bounds.origin_y + bounds.logical_height * 0.5;
        }
        let clamp_max_x = bounds.origin_x + (bounds.logical_width - 1.0).max(0.0);
        let clamp_max_y = bounds.origin_y + (bounds.logical_height - 1.0).max(0.0);
        let pos = (
            next_x.clamp(bounds.origin_x, clamp_max_x),
            next_y.clamp(bounds.origin_y, clamp_max_y),
        );
        self.send_mouse_motion(pos, Some((i32::from(dx), i32::from(dy))))
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_displays(displays);
        self.mouse_state.reset_click_tracking();
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_accumulator.reset();
        // 1. 经纯状态机释放全部按住普通键与修饰键，保留当前 CapsLock 锁状态。
        let key_plans = self.keyboard.plan_release_all();
        for plan in &key_plans {
            let _ = self.execute_key_plan(plan);
        }
        // 2. 先保存每个按住键的 Up 身份，再由状态机统一清理，防止断链后卡在拖拽状态。
        let flags = self.keyboard.mouse_cg_flags();
        let plans = self.mouse_state.plan_release_all_buttons(flags);
        for plan in &plans {
            let _ = self.execute_mouse_plan(plan);
        }
        Ok(())
    }
}
