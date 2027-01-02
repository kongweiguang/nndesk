//! 修饰键差异同步与失焦释放逻辑（自 `input_bridge.rs` 拆离）。
//!
//! @author kongweiguang

use super::input_bridge::InputBridge;
use super::input_bridge::{
    MOD_SLOT_ALT, MOD_SLOT_CTRL, MOD_SLOT_META, MOD_SLOT_SHIFT, hid_to_wire_scancode,
};

use gpui_kit::Modifiers;
use nndesk_application::{KeyState, ReliableInputEvent, hid};
use nndesk_domain::{AccessMode, DeviceOs};

impl InputBridge {
    pub fn on_modifiers_changed(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, self.capslock_on, access_mode, true)
    }

    /// 处理修饰键与 CapsLock 状态变化：当已有基线且 CapsLock 发生真实翻转时，合成成对的 `CAPS_LOCK` 按下与抬起。
    ///
    /// 设计原因：macOS 下 GPUI 不会为 CapsLock 派发普通 `KeyDownEvent`/`KeyUpEvent`，而是仅通过
    /// `ModifiersChangedEvent.capslock.on` 上报锁状态变化；合成成对的 HID `CAPS_LOCK` 边缘事件可使远端
    /// （Windows/macOS/Linux）确定性同步大小写锁状态。
    pub fn on_modifiers_changed_with_capslock(
        &mut self,
        next: Modifiers,
        capslock_on: bool,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, Some(capslock_on), access_mode, true)
    }

    /// 阻塞期只释放已经登记的修饰键和补偿键，绝不把新物理按下登记成远端持键。
    pub fn on_modifiers_changed_release_only(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, self.capslock_on, access_mode, false)
    }

    /// 阻塞期修饰键释放路径（同时静默更新 CapsLock 基线而不合成翻转事件）。
    pub fn on_modifiers_changed_release_only_with_capslock(
        &mut self,
        next: Modifiers,
        capslock_on: bool,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        self.on_modifiers_changed_inner(next, Some(capslock_on), access_mode, false)
    }

    /// 修饰键差分的共同内核；`allow_press` 由调用方的实时输入资格显式决定。
    fn on_modifiers_changed_inner(
        &mut self,
        next: Modifiers,
        next_capslock: Option<bool>,
        access_mode: AccessMode,
        allow_press: bool,
    ) -> Vec<ReliableInputEvent> {
        let old = self.modifiers;
        self.modifiers = next;

        if access_mode == AccessMode::ViewOnly {
            if let Some(on) = next_capslock {
                self.capslock_on = Some(on);
            }
            if !next.platform {
                self.cmd_held_keys.clear();
            }
            self.pinch_accumulator = 0.0;
            self.synthetic_pinch_modifier = None;
            return Vec::new();
        }

        let policy = self.modifier_policy();
        let mut events = Vec::new();

        // 若触摸板捏合手势曾合成过 `LCtrl`，当物理修饰键发生切换时优先释放合成态，避免与真实 Ctrl 交错卡键。
        if self.synthetic_pinch_modifier.is_some() && next.control != old.control {
            if next.control {
                // 物理 Ctrl 已接管，仅清掉合成标记，后续由物理 Ctrl 松开统一释放。
                self.synthetic_pinch_modifier = None;
            } else {
                events.extend(self.release_synthetic_pinch_modifier());
            }
        }

        // 1. macOS Command 吞 KeyUp 补偿：必须先释放所有受影响的非修饰键，再释放 Command 本身。
        if self.local_os == DeviceOs::MacOs
            && old.platform
            && !next.platform
            && !self.cmd_held_keys.is_empty()
        {
            let release_flags = self.effective_mapped_flags(next, policy);
            let pending: Vec<u16> = self.cmd_held_keys.drain(..).rev().collect();
            for raw_hid in pending {
                if let Some(tracked) = self.pressed_keys.remove(&raw_hid) {
                    events.push(ReliableInputEvent::Key {
                        scancode: tracked.scancode,
                        hid_usage: Some(tracked.hid_usage),
                        state: KeyState::Released,
                        modifiers: release_flags,
                    });
                }
            }
        }

        let mapped_flags = self.effective_mapped_flags(next, policy);

        // 2. 先按逆序释放已松开的修饰键（Meta -> Shift -> Alt -> Ctrl）
        let release_slots = [
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
        ];
        for (slot, was, is, raw_hid) in release_slots {
            if was && !is {
                self.push_modifier_release(slot, raw_hid, policy, mapped_flags, &mut events);
            }
        }

        // 3. 再按正序按下新按下的修饰键（Ctrl -> Alt -> Shift -> Meta）
        let press_slots = [
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
        ];
        if allow_press {
            for (slot, was, is, raw_hid) in press_slots {
                if !was && is {
                    self.push_modifier_press(slot, raw_hid, policy, mapped_flags, &mut events);
                }
            }
        }

        // 4. CapsLock 翻转合成：仅在已建立基线且允许按下（非阻塞、FullControl）时发出成对边缘事件。
        if let Some(on) = next_capslock {
            if allow_press
                && let Some(prev) = self.capslock_on
                && prev != on
            {
                let caps_sc = hid_to_wire_scancode(hid::usage::CAPS_LOCK);
                events.push(ReliableInputEvent::Key {
                    scancode: caps_sc,
                    hid_usage: Some(hid::usage::CAPS_LOCK),
                    state: KeyState::Pressed,
                    modifiers: mapped_flags,
                });
                events.push(ReliableInputEvent::Key {
                    scancode: caps_sc,
                    hid_usage: Some(hid::usage::CAPS_LOCK),
                    state: KeyState::Released,
                    modifiers: mapped_flags,
                });
            }
            self.capslock_on = Some(on);
        }

        events
    }

    /// 窗口失焦、弹出本地菜单、进入断线/重连或代次变化时调用：对称释放所有已按下鼠标键与键盘键并附加 `ReleaseAllModifiers`。
    pub fn on_focus_lost(&mut self, access_mode: AccessMode) -> Vec<ReliableInputEvent> {
        self.capturing = false;
        self.last_window_cursor = None;
        self.capslock_on = None;
        self.wheel_accumulator.reset();
        if access_mode == AccessMode::ViewOnly {
            self.clear_local_tracking();
            return Vec::new();
        }
        self.release_all_for_guard()
    }

    /// 显式清空滚轮按轴余量与连续高精度序列状态（用于会话换代、退出推流等场景）。
    pub fn reset_wheel_accumulator(&mut self) {
        self.wheel_accumulator.reset();
    }
}
