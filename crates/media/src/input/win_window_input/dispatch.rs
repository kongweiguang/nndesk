//! `WindowInputEngine` 的逐事件组装、几何降级坐标回退与受保护派发实现。
//!
//! 设计原因：将 `send_with_hooks` 及其释放坐标降级辅助拆出，保持引擎核心账本与
//! 逐事件 Win32 `INPUT` 构造各自清晰且不超过 500 行。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    NormalizedCoord,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
};

use super::{
    CheckKind, HeldInput, InputBlockReason, InputDispatch, InputTarget, ResolvedWinKey,
    WinKeyAction, WinSendInputWorker, WindowGuard, WindowInputEngine, WindowInputOutcome,
    absolute_from_pixel, blocked_key, build_mouse_input, build_unicode_input_batch,
    compute_wheel_mouse_data, encode_mouse_button_flags, held, map_point, plan_unicode_text_inputs,
    release_validation, resolve_win_key, win_key_action_to_input,
};

impl WindowInputEngine {
    /// 鼠标释放优先使用最新外框；几何不可信时回退到持键账本点，绝不因刚变化就拒绝。
    fn mapped_release_point(
        &self,
        target: &InputTarget,
        pos: NormalizedCoord,
        geometry_degraded: bool,
    ) -> Option<((i32, i32), (i32, i32))> {
        let desktop = target.system.virtual_desktop_bounds();
        if geometry_degraded && let Some(held) = self.held {
            if let Some(point) = held.point {
                return absolute_from_pixel(point, desktop).map(|absolute| (point, absolute));
            }
            return map_point(held.mapped_rect, pos, desktop);
        }
        map_point(target.window.rect, pos, desktop)
    }

    /// 同一注入主体允许替换系统 guard 和补偿发送，生产包装不改变任何校验顺序。
    pub(super) fn send_with_hooks(
        &mut self,
        dispatch: InputDispatch,
        mut guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            mut target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        // P0-01：释放事件在几何变化时不因 refresh_geometry 失败而丢弃。
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let mut geometry_degraded = false;
        match target.refresh_geometry() {
            Ok(_) => {}
            Err(WindowInputOutcome::GeometryChanged) if is_release => {
                geometry_degraded = true;
                // 几何刷新失败但事件是释放类：键盘直接放行，鼠标使用持键账本降级位置。
                if matches!(event, Event::Button { .. }) {
                    if let Some(held) = self.held {
                        target.window.rect = held.mapped_rect;
                    } else {
                        // 无持键记录的鼠标抬起本就无需处理。
                        return WindowInputOutcome::Ignored;
                    }
                }
            }
            Err(outcome) => return outcome,
        }
        let mut batch = Vec::new();
        let mut point = None;
        let kind;
        let mut key_change = None;
        let mut button_change = None;

        match &event {
            Event::Key {
                scancode,
                hid_usage,
                state,
                modifiers,
            } => {
                let Some(key) = resolve_win_key(*scancode, *hid_usage) else {
                    return WindowInputOutcome::Ignored;
                };
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.keys.contains(&key) {
                    return WindowInputOutcome::Ignored;
                }
                let mut modifiers = *modifiers;
                for (code, flag, vk) in [
                    (0x38, Mods::ALT, VK_MENU),
                    (0x1d, Mods::CTRL, VK_CONTROL),
                    (0x5b, Mods::META, VK_LWIN),
                    (0x5c, Mods::META, VK_RWIN),
                ] {
                    if self.keys.iter().any(
                        |held| matches!(held,ResolvedWinKey::Scancode{code:scan,..} if *scan==code),
                    ) || unsafe { GetAsyncKeyState(vk.0 as i32) } < 0
                    {
                        modifiers = modifiers.with(flag);
                    }
                }
                if pressed && blocked_key(key, modifiers) {
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = release_validation(target.check_keyboard(), is_release) {
                    return outcome;
                }
                batch.push(win_key_action_to_input(WinKeyAction { key, pressed }));
                key_change = Some((key, pressed));
                kind = CheckKind::Keyboard;
            }
            Event::Text { text } => {
                if text.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                if let Err(outcome) = target.check_keyboard() {
                    return outcome;
                }
                batch = build_unicode_input_batch(&plan_unicode_text_inputs(text));
                if batch.is_empty() {
                    return WindowInputOutcome::Ignored;
                }
                kind = CheckKind::Keyboard;
            }
            Event::Pointer { pos } => {
                let passive_pointer = self.buttons.is_empty();
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
                    return if passive_pointer {
                        WindowInputOutcome::Ignored
                    } else {
                        WindowInputOutcome::InputBlocked(InputBlockReason::Occluded)
                    };
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return if passive_pointer {
                        match outcome {
                            WindowInputOutcome::InputBlocked(_) => WindowInputOutcome::Ignored,
                            other => other,
                        }
                    } else {
                        outcome
                    };
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Button { pos, button, state } => {
                let pressed = *state == KeyState::Pressed;
                if !pressed && !self.buttons.contains(button) {
                    return WindowInputOutcome::Ignored;
                }
                let mapped = if is_release {
                    self.mapped_release_point(&target, *pos, geometry_degraded)
                } else {
                    map_point(
                        target.window.rect,
                        *pos,
                        target.system.virtual_desktop_bounds(),
                    )
                };
                let Some((mut pixel, (mut left, mut top))) = mapped else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                match target.check_positional(Some(pixel)) {
                    Err(WindowInputOutcome::GeometryChanged) if is_release => {
                        let Some((fallback_pixel, (fallback_left, fallback_top))) =
                            self.mapped_release_point(&target, *pos, true)
                        else {
                            return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                        };
                        pixel = fallback_pixel;
                        left = fallback_left;
                        top = fallback_top;
                    }
                    other => {
                        if let Err(outcome) = release_validation(other, is_release) {
                            return outcome;
                        }
                    }
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                let (flags, data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, data, flags));
                button_change = Some((*button, pressed));
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::Wheel {
                pos,
                delta_x,
                delta_y,
                high_resolution,
            } => {
                if *delta_x == 0 && *delta_y == 0 {
                    return WindowInputOutcome::Ignored;
                }
                let Some((pixel, (left, top))) = map_point(
                    target.window.rect,
                    *pos,
                    target.system.virtual_desktop_bounds(),
                ) else {
                    return WindowInputOutcome::InputBlocked(InputBlockReason::Occluded);
                };
                if let Err(outcome) = target.check_positional(Some(pixel)) {
                    return outcome;
                }
                batch.push(build_mouse_input(
                    left,
                    top,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                for (delta, flags) in [
                    (*delta_x, MOUSEEVENTF_HWHEEL),
                    (*delta_y, MOUSEEVENTF_WHEEL),
                ] {
                    if delta != 0 {
                        batch.push(build_mouse_input(
                            0,
                            0,
                            compute_wheel_mouse_data(delta, *high_resolution) as u32,
                            flags,
                        ));
                    }
                }
                point = Some(pixel);
                kind = CheckKind::Positional(Some(pixel));
            }
            Event::ReleaseAll => unreachable!("ReleaseAll 已在 inject 中处理"),
        }

        let mapped_rect = target.window.rect;
        let guard_target = target;
        let outcome = match guard(
            batch,
            Box::new(move || release_validation(guard_target.verify_kind(kind), is_release)),
        ) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(outcome) => outcome,
        };
        if outcome != WindowInputOutcome::Injected {
            return if is_release {
                self.compensate_release_with(outcome, compensate)
            } else {
                outcome
            };
        }
        if let Some((key, pressed)) = key_change
            && let Err(error) = held::commit(&mut self.keys, key, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口按键记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        if let Some((button, pressed)) = button_change
            && let Err(error) = held::commit(&mut self.buttons, button, pressed, Ok(()))
        {
            tracing::error!(%error, "提交窗口鼠标记账失败");
            return WindowInputOutcome::HardPause(Pause::CaptureError);
        }
        let drag = if self.buttons.is_empty() {
            None
        } else {
            point.or(self.held.and_then(|old| old.point))
        };
        self.rebound_pending_pointer = false;
        self.held = (!self.keys.is_empty() || !self.buttons.is_empty()).then_some(HeldInput {
            window_id: id,
            stream_slot: slot,
            generation,
            handle,
            input_epoch,
            point: drag,
            mapped_rect,
        });
        WindowInputOutcome::Injected
    }
}
