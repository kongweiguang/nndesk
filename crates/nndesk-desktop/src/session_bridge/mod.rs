//! 远程桌面会话窗口命令桥接结构体与生命周期管理（`DesktopSessionBridge`）：
//! - 精确绑定会话专属 `SessionWindowTarget`（彻底废除易误伤其他窗口的 `GetForegroundWindow()`）；
//! - 锁鼠态由 `PointerLockHandle` 硬件原始位移（Win32 `WM_INPUT` / macOS `CGAssociate` / X11 `XI_RawMotion`）直推
//!   `mouse_move_tx` 并屏蔽 GPUI 窗口坐标相减回跳，实现无限 360° 丝滑旋转。
//!
//! @author kongweiguang

mod builder;
#[path = "../session_bridge_commands/mod.rs"]
mod commands;
mod cursor_runtime;
#[path = "../session_bridge_ext.rs"]
mod ext;
#[path = "../session_bridge_hook_policy.rs"]
mod hook_policy;
#[path = "../mouse_coalescer.rs"]
pub mod mouse_coalescer;
#[path = "../session_bridge_native_cursor/mod.rs"]
mod native_cursor;
#[path = "../session_bridge_os.rs"]
mod os_state;
#[path = "../session_bridge_ports.rs"]
mod ports;
#[path = "../session_bridge_x11.rs"]
mod x11_cursor;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use builder::SessionBridgeBuildSpec;
use crossbeam_channel::Sender;
use nndesk_session_core::{ControlMessage, ReliableInputEvent};
use nndesk_ui::{SystemControlAck, UiAppBridge};
use tokio::sync::mpsc;
use tracing::warn;

pub use hook_policy::HookModifierPolicySnapshot;
pub use mouse_coalescer::{CoalescedMouseEvent, MouseMoveCoalescer};
pub use native_cursor::{
    DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS, NativeCursorRestoreRuntime,
    NativeCursorVisibilityState, NativeRestoreRetrySlotGuard, RestoreRetryStep,
    SharedNativeCursorRestoreCoordinator,
};
use os_state::control_message_to_system_kind;
pub use os_state::{
    hidden_cursor_owner_count, is_gui_thread, is_real_gui_thread,
    last_native_cursor_visibility_result, native_hide_failed, native_hide_supported,
    next_native_cursor_visibility_sequence, reassert_hidden_cursor_if_active, record_gui_thread,
    record_native_cursor_visibility_result, run_macos_cursor_depth_op,
    run_macos_cursor_visibility_with_transparent_op, run_show_cursor_visibility_op,
    should_reassert_macos_transparent_cursor, sync_system_cursor_visibility,
};
pub use ports::{
    WHEEL_SCROLL_SCALE_CACHE_TTL, WheelScrollScaleCache, cached_local_wheel_system_scroll_scale,
    query_local_wheel_system_scroll_scale,
};

use crate::{
    desktop_prefs::DesktopPrefsManager,
    port_forward_runtime::PortForwardRuntime,
    runtime::WindowCommand,
    transfer_manager::TransferManager,
    viewer_session::LiveViewerSession,
    win_cursor_lock::PointerLockHandle,
    win_key_hook::KeyboardHookHandle,
    win_taskbar_identity::{
        assign_session_window_taskbar_identity, clear_session_window_taskbar_identity,
    },
    win_window_ops::{SessionWindowTarget, clear_saved_mini_window_rect},
};

/// 测试专用光标运行时及共享协调器；生产构造路径始终传入 `None`。
type CursorRuntimeOverride = (
    Arc<dyn NativeCursorRestoreRuntime>,
    Arc<SharedNativeCursorRestoreCoordinator>,
);

/// 可靠输入序列屏障门控：钩子队列满溢时推进 epoch 并挂起屏障，泵端丢弃旧 epoch 事件后强制全释放。
#[derive(Debug, Default)]
pub struct ReliableInputSequenceGate {
    epoch: AtomicU64,
    barrier_pending: AtomicBool,
}

impl ReliableInputSequenceGate {
    /// 构造初始 epoch=0 且无待处理屏障的门控。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取当前入队事件应携带的 epoch 快照。
    pub fn snapshot_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// 队列满溢时推进 epoch 并登记强制键鼠释放屏障，使旧 epoch 队列事件全部失效。
    pub fn mark_overflow(&self) -> u64 {
        self.barrier_pending.store(true, Ordering::Release);
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 若存在待执行屏障则原子消费并返回当前 epoch。
    pub fn take_barrier(&self) -> Option<u64> {
        self.barrier_pending
            .swap(false, Ordering::AcqRel)
            .then(|| self.epoch.load(Ordering::Acquire))
    }

    /// 判断指定 epoch 的入队事件是否已过期（必须丢弃以避免屏障后重建按住键）。
    pub fn is_stale(&self, item_epoch: u64) -> bool {
        item_epoch < self.snapshot_epoch()
    }

    /// 当前是否存在尚未被泵消费的屏障标记。
    pub fn barrier_pending(&self) -> bool {
        self.barrier_pending.load(Ordering::Acquire)
    }
}

pub(super) enum ReliableInputQueueItem {
    Input {
        event: ReliableInputEvent,
        epoch: u64,
        /// 该事件是粘贴触发键：泵端必须在同一 FIFO 位置先完成剪贴板抢同步再发送，
        /// 彻底消除“超时后的后台读取晚于 `V Pressed` 入队”与“队满把两者拆到两个 epoch”的竞态。
        pre_paste: bool,
    },
    ReleaseAllModifiers {
        epoch: u64,
    },
}

impl ReliableInputQueueItem {
    /// 返回入队时携带的序列 epoch，用于泵端识别满溢屏障前的陈旧事件。
    fn epoch(&self) -> u64 {
        match self {
            Self::Input { epoch, .. } | Self::ReleaseAllModifiers { epoch } => *epoch,
        }
    }
}

/// 实现 `SessionCommandBridge`，驱动单会话或单连接副屏窗口的输入、窗口控制、多屏拆窗与工具路由。
pub struct DesktopSessionBridge {
    pub(crate) session: Arc<LiveViewerSession>,
    pub(crate) secondary_display_id: Option<u16>,
    pub(crate) window_cmd_tx: Option<Sender<WindowCommand>>,
    pub(crate) transfer_manager: Option<Arc<TransferManager>>,
    pub(super) port_forward_runtime: Option<Arc<PortForwardRuntime>>,
    pub(super) ui_bridge: Option<Arc<dyn UiAppBridge>>,
    /// 桌面端持久化偏好管理器（可选，保持无头单元测试与旧构造入口轻量解耦）。
    pub(super) prefs: Option<Arc<DesktopPrefsManager>>,
    pub(super) window_target: Mutex<Option<SessionWindowTarget>>,
    pub(super) reliable_input_tx: mpsc::Sender<ReliableInputQueueItem>,
    pub(super) input_sequence: Arc<ReliableInputSequenceGate>,
    pub(super) mouse_coalescer: Arc<MouseMoveCoalescer>,
    pub(super) pending_release_all: Arc<AtomicBool>,
    /// GPUI 直发路径的待执行抢同步标记：由 `pre_paste_clipboard_sync` 置位，
    /// 下一条可靠输入入队时与之合并成同一个 FIFO 项，保证与钩子路径同构且严格保序。
    pub(super) pending_pre_paste: AtomicBool,
    pub(super) hook_generation: AtomicU64,
    /// 钩子线程无锁读取的修饰键映射策略快照：由 GPUI 侧 `set_hook_modifier_policy` 维护，
    /// 与 `InputBridge::modifier_policy` 同源，保证 Windows→macOS `Ctrl↔Command` 对钩子同样生效。
    pub(super) hook_modifier_policy: Arc<HookModifierPolicySnapshot>,
    pub(super) keyboard_hook: KeyboardHookHandle,
    pub(super) pointer_lock: PointerLockHandle,
    /// P2-01：原生系统光标可见性状态机（挂起恢复、引用计数与有界重试共用）。
    pub(super) native_cursor_visibility: Arc<NativeCursorVisibilityState>,
    pub(super) local_display_probed: AtomicBool,
    pub(super) last_seen_ack_seq: AtomicU64,
    /// 带序号系统控制回执独立游标，避免与旧版回执共用游标时跳号或重复提交。
    pub(super) last_seen_tracked_ack_seq: AtomicU64,
    /// 会话级安全反馈游标：每个窗口独立读取不可变结果，不会抢占其它窗口反馈。
    pub(super) last_seen_security_feedback_seq: AtomicU64,
    /// 手动重连异步任务早期失败的一次性错误槽，由 UI 通过 `take_reconnect_error` 消费。
    pub(super) reconnect_error: Arc<Mutex<Option<String>>>,
}

impl DesktopSessionBridge {
    /// 绑定指定 `LiveViewerSession` 创建独立命令桥接句柄（兼容无窗口单元测试）。
    pub fn new(session: Arc<LiveViewerSession>) -> Arc<Self> {
        Self::build(session, None, None, None, None, None, None)
    }

    /// 绑定桌面组合根窗口命令通道与文件传输追踪器（主会话窗默认构造入口）。
    pub fn with_desktop_hooks(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
    ) -> Arc<Self> {
        Self::build(
            session,
            None,
            Some(window_cmd_tx),
            Some(transfer_manager),
            None,
            None,
            None,
        )
    }

    /// 测试专用构造入口：注入成功/失败可控的光标运行时与共享协调器，避免无头 CI 触碰真实 OS。
    ///
    /// 该入口仅用于外部集成测试；生产组合并不使用它，真实 `DISPLAY`/Window System 检查保持不变。
    #[doc(hidden)]
    pub fn with_desktop_hooks_and_cursor_runtime_for_test(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        runtime: Arc<dyn NativeCursorRestoreRuntime>,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    ) -> Arc<Self> {
        Self::build_with_spec(SessionBridgeBuildSpec {
            session,
            secondary_display_id: None,
            window_cmd_tx: Some(window_cmd_tx),
            transfer_manager: Some(transfer_manager),
            port_forward_runtime: None,
            ui_bridge: None,
            prefs: None,
            cursor_runtime: Some((runtime, coordinator)),
        })
    }

    /// 绑定主会话窗或单连接拆出副屏窗口（`secondary_display_id`）及端口映射计数引用。
    pub fn with_desktop_hooks_for_display(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        port_forward_runtime: Arc<PortForwardRuntime>,
    ) -> Arc<Self> {
        Self::build(
            session,
            secondary_display_id,
            Some(window_cmd_tx),
            Some(transfer_manager),
            Some(port_forward_runtime),
            None,
            None,
        )
    }

    /// 完整绑定主/副屏窗口通道、文件传输、端口映射运行时与 `UiAppBridge`（供远控窗内聚管理端口映射规则与剪贴板）。
    pub fn with_desktop_hooks_and_ui_for_display(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        port_forward_runtime: Arc<PortForwardRuntime>,
        ui_bridge: Arc<dyn UiAppBridge>,
    ) -> Arc<Self> {
        Self::build(
            session,
            secondary_display_id,
            Some(window_cmd_tx),
            Some(transfer_manager),
            Some(port_forward_runtime),
            Some(ui_bridge),
            None,
        )
    }

    /// 完整绑定主/副屏窗口通道、运行时组件、`UiAppBridge` 与 `DesktopPrefsManager`，
    /// 供会话窗直接读写 HUD 显隐、全屏自动锁定与按设备/全局兜底的缩放模式记忆。
    pub fn with_desktop_hooks_ui_and_prefs_for_display(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        port_forward_runtime: Arc<PortForwardRuntime>,
        ui_bridge: Arc<dyn UiAppBridge>,
        prefs: Arc<DesktopPrefsManager>,
    ) -> Arc<Self> {
        Self::build(
            session,
            secondary_display_id,
            Some(window_cmd_tx),
            Some(transfer_manager),
            Some(port_forward_runtime),
            Some(ui_bridge),
            Some(prefs),
        )
    }

    /// 在 GPUI 窗口创建线程绑定精确原生窗口句柄，供置顶/透明度/小窗模式、统一任务栏分组 ID 与 Win32 `WM_INPUT` 硬件锁鼠使用。
    pub fn attach_window_on_gui_thread(&self, target: SessionWindowTarget) {
        self.pointer_lock.attach_window_on_gui_thread(&target);
        if target.win32_hwnd.is_some()
            && let Err(err) = assign_session_window_taskbar_identity(&target)
        {
            warn!("为远控会话窗口设置统一任务栏分组 AppUserModelID 失败：{err}");
        }
        self.hook_generation.fetch_add(1, Ordering::AcqRel);
        *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) = Some(target);
    }

    /// 返回当前是否已由本窗口桥接隐藏本地系统光标。
    pub fn is_local_cursor_hidden(&self) -> bool {
        self.native_cursor_visibility.is_local_cursor_hidden()
    }

    /// 可靠输入唯一入队入口（钩子与 GPUI 共用）：队列满时推进屏障 epoch 后重试一次，
    /// 保证粘贴键与其抢同步始终落在同一个 epoch、同一个 FIFO 项中。
    pub(super) fn enqueue_reliable_input(
        &self,
        event: ReliableInputEvent,
        pre_paste: bool,
    ) -> Result<(), String> {
        let mut item = ReliableInputQueueItem::Input {
            event,
            epoch: self.input_sequence.snapshot_epoch(),
            pre_paste,
        };
        for attempt in 0..2 {
            match self.reliable_input_tx.try_send(item) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    let epoch = self.input_sequence.mark_overflow();
                    item = match returned {
                        ReliableInputQueueItem::Input {
                            event, pre_paste, ..
                        } => ReliableInputQueueItem::Input {
                            event,
                            pre_paste,
                            epoch,
                        },
                        other => other,
                    };
                    if attempt == 1 {
                        return Err("可靠输入发送队列已满或会话已关闭".to_owned());
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err("可靠输入发送队列已满或会话已关闭".to_owned());
                }
            }
        }
        Err("可靠输入发送队列已满或会话已关闭".to_owned())
    }

    pub(super) fn spawn_control(
        &self,
        message: ControlMessage,
        label: &'static str,
    ) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "当前会话尚未建立连接".to_owned())?;
        let ack_kind = control_message_to_system_kind(&message);
        let tracked_failure = match &message {
            ControlMessage::TrackedSetPrivacyMode { request_seq, .. } => Some((
                nndesk_session_core::SystemControlKind::PrivacyScreen,
                *request_seq,
            )),
            ControlMessage::TrackedLockRemoteInput { request_seq, .. } => Some((
                nndesk_session_core::SystemControlKind::LockRemoteInput,
                *request_seq,
            )),
            _ => None,
        };
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport.send_control(&message).await {
                warn!(action = label, "发送会话控制消息失败：{err}");
                if let Some((action, request_seq)) = tracked_failure {
                    session.push_local_tracked_send_failure(action, request_seq, &err.to_string());
                } else if let Some(action) = ack_kind {
                    session.push_system_control_ack(SystemControlAck {
                        action,
                        accepted: false,
                        detail: Some(format!("指令发送失败：{err}")),
                    });
                }
            }
        });
        Ok(())
    }
}

impl Drop for DesktopSessionBridge {
    /// 销毁会话桥接句柄时关闭锁鼠、低级键盘钩子与鼠标合并器后台协程，并按引用计数恢复系统光标可见性。
    fn drop(&mut self) {
        self.pointer_lock.set_active(false);
        self.mouse_coalescer.close();
        self.keyboard_hook.update_state(false, false);
        // P2-02：销毁桥接时仅退役本桥自己的隐藏声明；进程级挂起恢复与重试任务
        // 归共享协调器所有，绝不在桥接销毁时取消，确保最后关闭窗口遗留的
        // 原生光标恢复仍继续重试直至 OS 确认可见。
        if let Some(ref target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            clear_session_window_taskbar_identity(target);
            clear_saved_mini_window_rect(target);
        }
        // 销毁路径强制归还本桥所有权计数，不被挂起恢复门禁挡住。
        self.native_cursor_visibility
            .release_hidden_cursor_owner_on_drop();
    }
}
