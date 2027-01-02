//! Windows 原生 `SendInput` 键鼠注入器：
//! 支持 USB HID 0x07 优先映射（`Pause/Break` / `PrintScreen` / `ScrollLock` 走虚拟键避免混淆或截屏钩子失效）、
//! `MapVirtualKeyW` 扫描码与虚拟键双填充、UTF-16 代理对不断帧 Unicode 注入、120×120 滚轮微步契约、
//! 多屏虚拟桌面坐标热更新、防弹出开始菜单修饰键全释放，以及专用零窗口线程与双路 UIPI 探测。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use nndesk_domain::SessionId;
use nndesk_protocol::{KeyState, MouseButton, ReliableInputEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
};

use crate::input::{
    DesktopRect, VirtualDesktopBounds, map_normalized_to_virtual_desktop,
    resolve_display_rect_aligned,
    win_sendinput_worker::{
        build_unicode_input_batch, encode_mouse_button_flags, map_normalized_to_screen_pixel,
        query_virtual_desktop_bounds,
    },
};

pub(super) mod held;
mod key_map;
mod pointer;
mod uipi;

pub use crate::input::win_sendinput_worker::{
    DF_ALLOWOTHERACCOUNTHOOK_FLAG, DesktopSyncThrottle, FALLBACK_INPUT_DESKTOP_ACCESS,
    GENERIC_ALL_DESKTOP_ACCESS, INPUT_DESKTOP_SYNC_INTERVAL, WIN_INPUT_WORKER_THREAD_NAME,
    WinSendInputWorker, WorkerThreadProbe, build_keyboard_input, build_mouse_input,
    run_input_batch_with_desktop_follow, run_input_slice_with_desktop_follow,
    scancode_to_virtual_key, shared_win_sendinput_worker, sync_current_thread_to_input_desktop,
};
#[cfg(test)]
use key_map::{ALL_MODIFIER_KEYS, sc_key};
pub use key_map::{
    ResolvedWinKey, VK_PAUSE_CODE, VK_SCROLL_CODE, VK_SNAPSHOT_CODE, VK_START_MENU_SUPPRESS_MASK,
    WinKeyAction, compute_wheel_mouse_data, plan_release_all_modifiers, plan_unicode_text_inputs,
    resolve_win_key, win_key_action_to_input,
};
pub use pointer::{PointerIntent, PointerPlan};
pub use uipi::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID, SECURITY_MANDATORY_UNTRUSTED_RID, TargetPrivilegeProbe,
    UipiTargetProbe, WinProcessPrivilege, check_dual_uipi_targets, current_process_privilege,
    is_dual_uipi_blocked, is_uipi_target_blocked,
};


/// Windows `SendInput` 键鼠注入器（底层绑定 `WinSendInputWorker` 纯净零窗口桌面跟随线程）。
pub struct WinSendInputInjector {
    topology: super::DisplayInputTopologyCache,
    last_probe: Option<pointer::PointerProbe>,
    pressed_keys: HashSet<ResolvedWinKey>,
    pressed_mouse_buttons: HashSet<MouseButton>,
    uipi_probe: UipiTargetProbe,
    worker: Arc<WinSendInputWorker>,
    owner: super::win_window_input::InputOwner,
    /// 记录最近一次输入调用是否真正进入归属、非 `Skip`/非空且同时通过 `SendInput` 与 UIPI 探针。
    last_input_dispatched: bool,
}

impl Drop for WinSendInputInjector {
    /// 仅在仍持有当前归属时释放其持键；RemoteApp 前台时关闭桌面不影响其输入。
    fn drop(&mut self) {
        super::win_window_input::release_desktop_input(
            &self.owner,
            &self.pressed_keys,
            &self.pressed_mouse_buttons,
        );
    }
}

/// 桌面注入事件是否允许申请输入归属：抬起、空文本、空滚轮与 `ReleaseAllModifiers` 一律不得
/// 驱逐 RemoteApp 归属，避免延迟到达的尾部事件抢走前台会话的持键。
pub(super) fn desktop_event_claims_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { text } => !text.is_empty(),
        ReliableInputEvent::MouseWheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

impl WinSendInputInjector {
    /// 会话独立持有编号历史，重连后从新握手拓扑重新建立绑定，不继承旧会话的冲突；
    /// 默认绑定进程级共享输入线程，确保 SendInput 与 BlockInput 同线程。
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        Self::with_shared_worker(displays)
    }

    /// 使用进程级共享 WinSendInputWorker 构造生产注入器。
    pub fn with_shared_worker(displays: Vec<DisplayInfo>) -> Self {
        Self::with_worker(displays, shared_win_sendinput_worker())
    }

    /// 显式注入指定输入线程工作器（供组合根与隔离测试共享同一 OS 线程）。
    pub fn with_worker(displays: Vec<DisplayInfo>, worker: Arc<WinSendInputWorker>) -> Self {
        let mut injector = Self {
            topology: super::DisplayInputTopologyCache::default(),
            last_probe: None,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            uipi_probe: UipiTargetProbe::new(),
            worker,
            owner: super::win_window_input::desktop_input_owner(),
            last_input_dispatched: false,
        };
        injector.apply_display_topology(displays);
        injector
    }

    /// 单次桌面注入在协调器锁内完成归属确认、执行与账本同步，绝不在会话寿命期间占锁。
    fn with_owner<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut guard = super::win_window_input::enter_desktop_input(&self.owner)?;
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// 按事件语义决定是否申请归属：抬键/抬鼠标/空移动/空滚轮绝不驱逐 RemoteApp 归属。
    ///
    /// 根因：桌面注入器原来对每条事件都调用 `with_owner`，于是 RemoteApp 前台时一条迟到的
    /// key-up 或 `(0,0)` 相对移动就能把归属抢回来并释放 RemoteApp 按住的键。
    fn run_as_owner(
        &mut self,
        acquire: bool,
        operation: impl FnOnce(&mut Self) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if acquire {
            return self.with_owner(operation);
        }
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        if guard.reset_local() {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
        }
        let result = operation(self);
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }

    /// 返回关联的专用零窗口工作线程控制器引用（供外置测试探测线程隔离与生命周期）。
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// 热更新显示器拓扑（切屏、DPI 变更或虚拟屏增删后即时生效）。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    /// 查询已缓存的指定显示器矩形，供单测验证 `InputInjector::update_displays` 拓扑热更新生效。
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.topology.display_rect(display_id)
    }

    /// 返回当前解析出的主显示器编号。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.topology.primary_display_id()
    }

    /// 广播快照会替换几何，不能继续复用上次验证旧矩形时的冷却窗口。
    fn apply_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.last_probe = None;
        self.topology.update_displays(displays);
    }

    /// 解析目标显示器桌面矩形，未命中或与实时虚拟桌面失配时自动对齐/钳制以杜绝比例漂移（保留供只读诊断与旧测试复用）。
    pub fn resolve_display_rect(
        &self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> DesktopRect {
        let rects = self.topology.rects_map();
        resolve_display_rect_aligned(
            &rects,
            self.topology.primary_display_id(),
            display_id,
            vdesk,
        )
    }

    /// 将单键事件交由专用零窗口线程执行 `SendInput`。
    fn send_resolved_key(&self, key: ResolvedWinKey, pressed: bool) -> Result<(), AppError> {
        let input = win_key_action_to_input(WinKeyAction { key, pressed });
        self.worker.dispatch_inputs(vec![input])
    }

    /// 通过 `KEYEVENTF_UNICODE` 注入任意 UTF-8 字符串（经 `plan_unicode_text_inputs` 保持代理对连续按下）。
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        let plan = plan_unicode_text_inputs(text);
        if plan.is_empty() {
            return Ok(());
        }
        self.worker
            .dispatch_inputs(build_unicode_input_batch(&plan))
    }
}


impl InputInjector for WinSendInputInjector {
    /// 鼠标先核验设备，再成批投递移动和按键；仅成功投递且通过完整性校验的事件改变账本并标记真实派发。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        self.last_input_dispatched = false;
        if matches!(event, ReliableInputEvent::ReleaseAllModifiers) {
            return self.release_all_modifiers();
        }
        self.run_as_owner(desktop_event_claims_ownership(event), |this| match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(resolved) = resolve_win_key(*scancode, *hid_usage) else {
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                let result = this
                    .send_resolved_key(resolved, pressed)
                    .and_then(|()| this.uipi_probe.check_foreground());
                held::commit(&mut this.pressed_keys, resolved, pressed, result)?;
                this.last_input_dispatched = true;
                Ok(())
            }
            ReliableInputEvent::UnicodeText { text } => {
                if text.is_empty() {
                    return Ok(());
                }
                this.send_unicode_text(text)?;
                this.uipi_probe.check_foreground()?;
                this.last_input_dispatched = true;
                Ok(())
            }
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                let pressed = *state == KeyState::Pressed;
                let intent = if pressed {
                    PointerIntent::Press
                } else {
                    PointerIntent::Release {
                        held: this.pressed_mouse_buttons.contains(button),
                    }
                };
                let mut batch = Vec::with_capacity(2);
                let target_screen_pt = match this.checked_pointer(*display_id, intent) {
                    (PointerPlan::Skip, _) => return Ok(()),
                    (PointerPlan::ReleaseOnly, _) => None,
                    (PointerPlan::Target(rect), vdesk) => match pos {
                        Some(coord) => {
                            batch.push(pointer::absolute_move(rect, vdesk, coord.x, coord.y));
                            Some(map_normalized_to_screen_pixel(rect, coord.x, coord.y))
                        }
                        None if pressed && !pointer::cursor_inside(rect) => return Ok(()),
                        None => None,
                    },
                };
                let (flags, mouse_data) = encode_mouse_button_flags(*button, pressed);
                batch.push(build_mouse_input(0, 0, mouse_data, flags));
                let result =
                    this.worker
                        .dispatch_inputs(batch)
                        .and_then(|()| match target_screen_pt {
                            Some((sx, sy)) => this.uipi_probe.check_point(sx, sy),
                            None => this.uipi_probe.check_cursor_point(),
                        });
                held::commit(&mut this.pressed_mouse_buttons, *button, pressed, result)?;
                this.last_input_dispatched = true;
                Ok(())
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut batch = Vec::with_capacity(2);
                if *delta_y != 0 {
                    let amount = compute_wheel_mouse_data(*delta_y, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_WHEEL));
                }
                if *delta_x != 0 {
                    let amount = compute_wheel_mouse_data(*delta_x, *high_resolution);
                    batch.push(build_mouse_input(0, 0, amount as u32, MOUSEEVENTF_HWHEEL));
                }
                if !batch.is_empty() {
                    this.worker.dispatch_inputs(batch)?;
                    this.uipi_probe.check_cursor_point()?;
                    this.last_input_dispatched = true;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => unreachable!(),
        })
    }

    /// 普通移动与按住按钮的拖动都走目标设备实时核验，避免冷却期内首条拖动落到替换屏。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        self.last_input_dispatched = false;
        self.with_owner(|this| {
            let (PointerPlan::Target(rect), vdesk) =
                this.checked_pointer(display_id, PointerIntent::Move)
            else {
                return Ok(());
            };
            this.worker
                .dispatch_inputs(vec![pointer::absolute_move(rect, vdesk, x_norm, y_norm)])?;
            let (screen_x, screen_y) = map_normalized_to_screen_pixel(rect, x_norm, y_norm);
            this.uipi_probe.check_point(screen_x, screen_y)?;
            this.last_input_dispatched = true;
            Ok(())
        })
    }

    /// 相对鼠标与可靠消息共享输入代次，避免绕过窗口交接。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        self.last_input_dispatched = false;
        self.run_as_owner(dx != 0 || dy != 0, |this| {
            if dx == 0 && dy == 0 {
                return Ok(());
            }
            let input = build_mouse_input(i32::from(dx), i32::from(dy), 0, MOUSEEVENTF_MOVE);
            this.worker.dispatch_inputs(vec![input])?;
            this.uipi_probe.check_foreground()?;
            this.last_input_dispatched = true;
            Ok(())
        })
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_topology(displays);
    }

    fn reset_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.topology.reset_and_update_displays(displays);
        self.last_probe = None;
    }

    fn take_topology_resync_requested(&mut self) -> bool {
        self.topology.take_needs_resync()
    }

    /// 消费最近一次注入是否真正完成系统派发与 UIPI 校验的标志。
    fn take_last_input_dispatched(&mut self) -> bool {
        std::mem::take(&mut self.last_input_dispatched)
    }

    /// 注入器创建后立即绑定真实会话身份，避免所有桌面连接共享占位归属。
    fn set_input_owner_session(&mut self, session_id: SessionId, generation: u64) {
        self.owner = super::win_window_input::InputOwner::Desktop {
            session_id,
            generation,
        };
    }

    /// 批量释放与前台检查共同成功才清空快照，失败时仍能补发；非当前归属只清旧本地账本，不抢 RemoteApp 输入。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.last_input_dispatched = false;
        let Some(mut guard) = super::win_window_input::enter_desktop_input_if_owner(&self.owner)
        else {
            self.pressed_keys.clear();
            self.pressed_mouse_buttons.clear();
            return Ok(());
        };
        let worker = &self.worker;
        let probe = &mut self.uipi_probe;
        let result = held::release(
            &mut self.pressed_keys,
            &mut self.pressed_mouse_buttons,
            |batch| {
                worker.dispatch_inputs(batch)?;
                probe.check_foreground()
            },
        );
        guard.sync_held(&self.pressed_keys, &self.pressed_mouse_buttons);
        result
    }
}

/// 按缓存矩形的左上像素查询实际挂载的监视器。禁用最近屏回退，并同时核对设备名与完整矩形。
fn live_target_matches(device_name: &str, rect: DesktopRect) -> bool {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromPoint},
    };
    let point = POINT {
        x: rect.left,
        y: rect.top,
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if monitor.is_invalid() || !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool()
    {
        return false;
    }
    let live = info.monitorInfo.rcMonitor;
    live.left == rect.left
        && live.top == rect.top
        && live.right.abs_diff(live.left) == rect.width
        && live.bottom.abs_diff(live.top) == rect.height
        && info
            .szDevice
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .eq(device_name.encode_utf16())
}
