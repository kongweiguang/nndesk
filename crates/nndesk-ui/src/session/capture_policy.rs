//! 远程画布键鼠捕获归还、阻断弹层输入隔离、弹层期本地快捷键路由与终态清理策略纯函数。
//!
//! 设计原因：把捕获判定、鼠标/滚轮/修饰键弹层隔离、弹层打开时本地快捷键放行、静音滑块自动解静音
//! 以及会话终态浮层清理全部收敛为无 GPUI 窗口依赖的纯函数，确保视图层与 `tests/` 共享唯一真值。
//!
//! @author kongweiguang

use gpui_kit::{Context, Keystroke, Window};
use nndesk_proto::{AccessMode, SessionPhase};
use nndesk_session_core::RemotePowerAction;

use crate::bridge::SessionPointerLockMode;
use crate::session::{
    RemoteSessionView, TopbarPopover,
    control_center::ControlCenterState,
    fullscreen_hud::FullscreenHudState,
    input_bridge::{InputBridge, LocalShortcutAction},
};

/// 画布捕获判定输入快照（纯值，不持有任何窗口或实体引用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CanvasCaptureInput {
    /// 用户是否开启「透传系统快捷键」。
    pub capture_system_combos: bool,
    /// 会话是否处于推流中（`Streaming`）。
    pub is_streaming: bool,
    /// 当前是否为控制模式（观看模式绝不捕获）。
    pub full_control: bool,
    /// 是否仍存在控制中心 / 顶栏弹层 / 电源确认 / 端口映射等阻断浮层。
    pub has_blocking_overlay: bool,
}

impl CanvasCaptureInput {
    /// 构造判定输入；参数顺序与字段声明一致，避免外部 crate 依赖结构体字面量。
    pub fn new(
        capture_system_combos: bool,
        is_streaming: bool,
        full_control: bool,
        has_blocking_overlay: bool,
    ) -> Self {
        Self {
            capture_system_combos,
            is_streaming,
            full_control,
            has_blocking_overlay,
        }
    }
}

/// 计算画布是否应恢复系统组合键捕获：四个条件全部满足才捕获，任一阻断浮层存在即暂停。
pub fn resolve_canvas_capture(input: CanvasCaptureInput) -> bool {
    input.capture_system_combos
        && input.is_streaming
        && input.full_control
        && !input.has_blocking_overlay
}

/// 判定鼠标移动、滚轮或修饰键事件是否允许继续发往远端桌面：
/// 仅在推流中且不存在任何阻断弹层时放行，彻底杜绝浮层展开期间鼠标/滚轮/修饰键穿透画布。
pub const fn should_forward_remote_pointer_or_modifiers(
    is_streaming: bool,
    has_blocking_overlay: bool,
) -> bool {
    is_streaming && !has_blocking_overlay
}

/// 判定当前是否处于「已进入推流但尚未收到首帧」的等待覆盖层阻断态：
/// 覆盖层可见期间必须视同阻断浮层，彻底隔离远端键鼠输入，避免等待首帧时误操作远端锁屏。
pub const fn is_waiting_first_frame_blocking_input(
    is_streaming: bool,
    has_first_frame: bool,
) -> bool {
    is_streaming && !has_first_frame
}

/// 键盘按下事件在阻断弹层打开/关闭场景下的路由决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayKeyDecision {
    /// 命中本地保留快捷键：即使控制中心或顶栏浮层处于展开态也立即放行执行（如 `Ctrl+Alt+M`/`F`/`H`/`U`）。
    ExecuteLocalShortcut(LocalShortcutAction),
    /// 存在阻断弹层且未命中本地快捷键：严格阻断远端键位透传。
    BlockRemoteInOverlay,
    /// 无阻断弹层：进入常规 `InputBridge::on_key_down` 透传流程。
    ForwardToInputBridge,
}

/// 解析键盘按下事件在模态对话框 / 非模态浮层 / 无浮层场景下的本地快捷键与远端阻断策略。
///
/// 设计约束：
/// - 模态对话框（电源二次确认、居中端口映射弹框，`has_modal_dialog == true`）打开期间，
///   阻断除 `Esc` 外的全部本地保留快捷键与远端键位透传，彻底杜绝叠加控制中心或切换紧凑小窗；
/// - 仅非模态浮层（控制中心 / 顶栏弹层）打开时，优先放行 `Ctrl+Alt+M/F/H/U` 等本地快捷键，
///   非本地按键严格返回 `BlockRemoteInOverlay` 绝不透传远端。
pub fn resolve_overlay_key_decision(
    keystroke: &Keystroke,
    has_blocking_overlay: bool,
    has_modal_dialog: bool,
) -> OverlayKeyDecision {
    if has_modal_dialog {
        return OverlayKeyDecision::BlockRemoteInOverlay;
    }
    if let Some(action) = InputBridge::match_local_shortcut(keystroke) {
        return OverlayKeyDecision::ExecuteLocalShortcut(action);
    }
    if has_blocking_overlay {
        OverlayKeyDecision::BlockRemoteInOverlay
    } else {
        OverlayKeyDecision::ForwardToInputBridge
    }
}

/// 判定当前会话阶段是否允许打开顶栏弹层（安全状态 / 网络详情 / 控制中心）：
/// 终态（`Failed` / `Closed`）下禁止再叠弹浮层覆盖断线/失败恢复卡片。
pub fn can_open_session_topbar_popovers(phase: SessionPhase) -> bool {
    !phase.is_terminal()
}

/// 判定本地静音态下拖动音量滑块是否应自动解除静音并恢复远端声音播放。
pub const fn should_auto_unmute_on_volume_change(
    audio_enabled: bool,
    new_volume: f32,
    system_audio_supported: bool,
) -> bool {
    !audio_enabled && new_volume > 0.0 && system_audio_supported
}

/// 判定是否允许执行「恢复物理显示器拓扑 / 退出独占虚拟屏」：
/// 即便虚拟屏驱动能力探测异常返回 `false`，只要当前仍存在激活的虚拟屏就放行兜底恢复，绝不困住用户。
pub const fn can_restore_physical_displays(
    virtual_display_supported: bool,
    has_virtual_display: bool,
) -> bool {
    virtual_display_supported || has_virtual_display
}

/// OS 层输入锁定与键盘钩子策略计算输入快照（纯值，无窗口副作用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsInputLockInput {
    /// 远控画布当前是否处于可接管输入的活跃态（聚焦、推流中、控制模式且无阻断浮层）。
    pub canvas_active: bool,
    /// 用户是否显式开启「透传系统快捷键」。
    pub capture_system_combos: bool,
    /// 是否开启了桌面「锁定键鼠到远控窗口」。
    pub window_input_lock: bool,
    /// 是否处于 FPS 游戏相对锁鼠模式。
    pub game_relative_locked: bool,
    /// 用户是否通过 `Ctrl+Alt+K` 临时放行输入回本地主机（暂停钩子与光标围栏）。
    pub input_temporarily_released: bool,
    /// 主控端 OS 是否支持桌面窗口光标围栏（诚实能力门控）。
    pub supports_window_cursor_confinement: bool,
}

/// OS 层输入锁定与键盘钩子唯一真值计划，供视图层同步到桌面宿主桥接。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsInputLockPlan {
    /// 是否应激活低级键盘钩子。
    pub keyboard_hook_active: bool,
    /// 低级键盘钩子是否应拦截并转发系统组合键（`Alt+Tab` / `Win` 等）。
    pub keyboard_capture_system_combos: bool,
    /// 目标 OS 光标限制模式。
    pub pointer_lock_mode: SessionPointerLockMode,
}

/// 统一裁决 OS 层键盘钩子与光标围栏策略，避免散落的条件判断导致钩子与围栏状态失步。
///
/// 约束：当画布非活跃或处于 `input_temporarily_released` 临时释放态时，必须无条件关闭钩子与围栏，
/// 保障单屏全屏用户随时可切回本地系统；`RelativeRaw` 优先级高于 `ConfineToWindow`。
pub const fn resolve_os_input_lock_plan(input: OsInputLockInput) -> OsInputLockPlan {
    if !input.canvas_active || input.input_temporarily_released {
        return OsInputLockPlan {
            keyboard_hook_active: false,
            keyboard_capture_system_combos: false,
            pointer_lock_mode: SessionPointerLockMode::Off,
        };
    }
    let pointer_lock_mode = if input.game_relative_locked {
        SessionPointerLockMode::RelativeRaw
    } else if input.window_input_lock && input.supports_window_cursor_confinement {
        SessionPointerLockMode::ConfineToWindow
    } else {
        SessionPointerLockMode::Off
    };
    let keyboard_capture_system_combos =
        input.capture_system_combos || input.window_input_lock || input.game_relative_locked;
    OsInputLockPlan {
        keyboard_hook_active: true,
        keyboard_capture_system_combos,
        pointer_lock_mode,
    }
}

/// 按 `Ctrl+Alt+K` 切换「锁定键鼠到远控窗口」的状态迁移结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowInputLockToggleResult {
    /// 切换后的桌面窗口输入锁定态。
    pub next_window_input_lock: bool,
    /// 若此前处于游戏相对锁鼠态，必须一并退出以落实一键解锁回本地。
    pub exit_game_relative_lock: bool,
    /// 切换后的临时释放标记。
    pub next_input_temporarily_released: bool,
}

/// 解析「锁定 / 解锁键鼠到远控窗口」快捷键的状态迁移。
///
/// 设计取舍：只要当前处于任意锁定态（桌面围栏或游戏相对锁鼠），按一次即全部解除并置位
/// `next_input_temporarily_released`，让单屏全屏用户一键放行 `Alt+Tab` / `Win` 回本地；
/// 否则开启桌面围栏并清除临时释放位恢复接管。
pub const fn resolve_window_input_lock_toggle(
    window_input_lock: bool,
    game_relative_locked: bool,
    _input_temporarily_released: bool,
) -> WindowInputLockToggleResult {
    if window_input_lock || game_relative_locked {
        WindowInputLockToggleResult {
            next_window_input_lock: false,
            exit_game_relative_lock: game_relative_locked,
            next_input_temporarily_released: true,
        }
    } else {
        WindowInputLockToggleResult {
            next_window_input_lock: true,
            exit_game_relative_lock: false,
            next_input_temporarily_released: false,
        }
    }
}

/// 进出全屏时「全屏自动锁定键鼠」选项的状态迁移结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullscreenInputLockTransition {
    /// 迁移后的桌面窗口输入锁定态。
    pub next_window_input_lock: bool,
    /// 需记录的「进入全屏前原锁定态」（退出全屏后清空）。
    pub next_pre_fullscreen_lock: Option<bool>,
    /// 进入全屏自动上锁时清除临时释放位，确保围栏立即生效。
    pub clear_temporarily_released: bool,
}

/// 计算进出全屏时的桌面输入锁定状态迁移。
///
/// 约束：仅当首次进入全屏且开启 `auto_lock_in_fullscreen` 时记录原锁定态（避免重复触发覆盖快照），
/// 退出全屏时严格按快照还原，若无快照则保持用户当前手动状态不变。
pub const fn resolve_fullscreen_input_lock_transition(
    entering_fullscreen: bool,
    auto_lock_in_fullscreen: bool,
    current_window_input_lock: bool,
    pre_fullscreen_lock: Option<bool>,
) -> FullscreenInputLockTransition {
    if entering_fullscreen {
        if auto_lock_in_fullscreen {
            let next_pre_fullscreen_lock = match pre_fullscreen_lock {
                Some(prev) => Some(prev),
                None => Some(current_window_input_lock),
            };
            FullscreenInputLockTransition {
                next_window_input_lock: true,
                next_pre_fullscreen_lock,
                clear_temporarily_released: true,
            }
        } else {
            FullscreenInputLockTransition {
                next_window_input_lock: current_window_input_lock,
                next_pre_fullscreen_lock: pre_fullscreen_lock,
                clear_temporarily_released: false,
            }
        }
    } else {
        match pre_fullscreen_lock {
            Some(prev) => FullscreenInputLockTransition {
                next_window_input_lock: prev,
                next_pre_fullscreen_lock: None,
                clear_temporarily_released: false,
            },
            None => FullscreenInputLockTransition {
                next_window_input_lock: current_window_input_lock,
                next_pre_fullscreen_lock: None,
                clear_temporarily_released: false,
            },
        }
    }
}

/// 在会话进入终态（`Failed` / `Closed`）或发生代次切换时，一次性清理全部浮层与模态框状态，
/// 杜绝陈旧的 `deferred` 弹层覆盖在连接失败或断线卡片之上；返回是否确实清除了任一浮层。
pub fn clear_all_session_overlays(
    control_center: &mut ControlCenterState,
    fullscreen_hud: &mut FullscreenHudState,
    active_topbar_popover: &mut Option<TopbarPopover>,
    pending_power_confirm: &mut Option<RemotePowerAction>,
    port_forward_modal_open: &mut bool,
    port_forward_error: &mut Option<String>,
) -> bool {
    let mut changed = false;
    if control_center.open {
        control_center.close_menu();
        fullscreen_hud.set_menu_open(false);
        changed = true;
    }
    if active_topbar_popover.take().is_some() {
        changed = true;
    }
    if pending_power_confirm.take().is_some() {
        changed = true;
    }
    if *port_forward_modal_open {
        *port_forward_modal_open = false;
        *port_forward_error = None;
        changed = true;
    }
    changed
}

impl RemoteSessionView {
    /// 统一恢复远程画布焦点、键盘系统热键捕获与底层 OS 钩子状态。
    ///
    /// 捕获判定统一委托纯函数 `resolve_canvas_capture`，便于外置测试锁死
    /// 「弹层已全部收起 + 控制模式 + 推流中」时必须恢复 `input_bridge.capturing = true`。
    pub(crate) fn restore_canvas_capture_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_capture = !self.input_temporarily_released
            && resolve_canvas_capture(CanvasCaptureInput {
                capture_system_combos: self.capture_system_combos,
                is_streaming: self.is_streaming(),
                full_control: self.snapshot.access_mode == AccessMode::FullControl,
                has_blocking_overlay: self.has_blocking_overlay(),
            });
        self.input_bridge.set_capturing(should_capture);
        self.input_bridge
            .sync_capslock_baseline(window.capslock().on);
        window.focus(&self.focus_handle, cx);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 原子关闭当前展开的任意顶栏弹出层，返回本次是否确实收起了弹层。
    ///
    /// 注意：本方法只清弹层状态、不归还画布捕获；凡是用户点击触发的收起
    /// （切屏、拆合窗、销毁虚拟屏等）必须改用 `dismiss_menus_restoring_capture`，
    /// 否则打开弹层时暂停的 `input_bridge.capturing` 会永久残留 `false`。
    pub(crate) fn close_topbar_popovers(&mut self) -> bool {
        self.active_topbar_popover.take().is_some()
    }

    /// 收起全部顶栏弹层与控制中心，并**无条件**归还画布焦点、键盘捕获与底层 OS 钩子。
    pub(crate) fn dismiss_menus_restoring_capture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dismiss_open_menus_with_focus(window, cx) {
            self.restore_canvas_capture_state(window, cx);
        }
    }
}
