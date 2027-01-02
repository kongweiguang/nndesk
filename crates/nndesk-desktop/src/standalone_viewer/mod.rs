//! 每台设备一个单应用连接，窗口和请求在连接任务中串行对账。
//! @author kongweiguang

mod activation;
mod actor;
mod bridge;
mod catalog;
mod clipboard;
mod connection;
mod input_hub;
mod intent;
mod policy;
mod routing;
mod state;
mod video;
mod window_state;

#[cfg(test)]
#[path = "../../tests/suites/standalone_viewer_candidate_epoch.rs"]
mod candidate_tests;
#[cfg(test)]
#[path = "../../tests/suites/standalone_viewer_state.rs"]
mod state_tests;

use self::window_state::{
    ActivationTransition, WindowState, request_roots, take_unattached_siblings,
};
use self::{
    bridge::{Bridge, InputContinuity, Intent, Ticket, wire_input},
    routing::{Binding, Router},
};
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    windowing::StandaloneCommand,
};
use nndesk_media::AtomicLatestFrameSlot;
use nndesk_proto::{AppLaunchStatus, AppWindowPauseReason};
use nndesk_proto::{DeviceId, QuickLaunchApp, SessionId};
use nndesk_session_core::{ControlMessage, ports::media::DecodedFrame};
use nndesk_ui::{StandaloneAppWindowSnapshot as Snapshot, StandaloneAppWindowStatus as Status};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio_util::sync::CancellationToken;

type FrameSlot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

/// 各类控制操作共用写入期限，确保拥塞时仍可进入断线与资源回收流程。
async fn send_control(
    transport: &Arc<dyn nndesk_session_core::ports::transport::PeerTransport>,
    message: &ControlMessage,
) -> Result<(), nndesk_session_core::AppError> {
    policy::bounded_control_write(
        transport.send_control(message),
        std::time::Duration::from_secs(2),
    )
    .await
}

pub(crate) struct Session {
    sender: Sender<Intent>,
    accepting: Arc<AtomicBool>,
    cancel: CancellationToken,
    done: tokio::sync::watch::Receiver<bool>,
}

struct Actor {
    runtime: Arc<DesktopRuntime>,
    device: DeviceId,
    logical_id: SessionId,
    generation: u64,
    sender: Sender<Intent>,
    accepting: Arc<AtomicBool>,
    receiver: Receiver<Intent>,
    input_hub: Arc<input_hub::StandaloneInputHub>,
    router: Router,
    windows: BTreeMap<SessionId, WindowState>,
    requests: HashMap<u64, SessionId>,
    cancelled_requests: std::collections::HashSet<u64>,
    detached_windows: std::collections::HashSet<u64>,
    requested_icons: std::collections::HashSet<String>,
    supports_icons: bool,
    supports_input_epoch: bool,
    next_input_epoch: u64,
    next_request: u64,
    cancel: CancellationToken,
    done: tokio::sync::watch::Sender<bool>,
    profile: nndesk_proto::StreamProfile,
    hard_pauses: BTreeMap<SessionId, (u64, AppWindowPauseReason)>,
    pending_activation: Option<state::PendingActivation>,
}

impl Session {
    /// 同设备入口共享一个单写者，避免重复拨号和重复鉴权。
    pub(crate) fn start(
        runtime: Arc<DesktopRuntime>,
        device: DeviceId,
        app: QuickLaunchApp,
    ) -> Arc<Self> {
        let (sender, receiver) =
            mpsc::channel(nndesk_client_runtime::STANDALONE_INTENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let accepting = Arc::new(AtomicBool::new(true));
        let (done, done_rx) = tokio::sync::watch::channel(false);
        let session = Arc::new(Self {
            sender: sender.clone(),
            accepting: accepting.clone(),
            cancel: cancel.clone(),
            done: done_rx,
        });
        let mut profile = runtime
            .resolve_device_record(device)
            .map(|record| record.default_profile)
            .unwrap_or_else(nndesk_proto::StreamProfile::balanced);
        profile.audio_enabled = false;
        let mut actor = Actor {
            runtime: runtime.clone(),
            device,
            logical_id: SessionId::new(),
            generation: 0,
            sender,
            accepting,
            receiver,
            input_hub: Arc::new(input_hub::StandaloneInputHub::default()),
            router: Router::default(),
            windows: BTreeMap::new(),
            requests: HashMap::new(),
            cancelled_requests: Default::default(),
            detached_windows: Default::default(),
            requested_icons: Default::default(),
            supports_icons: false,
            supports_input_epoch: false,
            next_input_epoch: 0,
            next_request: 0,
            cancel,
            done,
            profile,
            hard_pauses: BTreeMap::new(),
            pending_activation: None,
        };
        actor.add(app);
        runtime.runtime_handle.spawn(actor.run());
        session
    }

    /// 先通知全部设备退出，避免顺序等待推迟其他会话的撤权。
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 停机先中断所有等待，再按统一截止时间等待资源撤销完成。
    pub(crate) async fn shutdown(&self, deadline: std::time::Instant) {
        self.cancel.cancel();
        let mut done = self.done.clone();
        if !*done.borrow() {
            let _ = tokio::time::timeout_at(deadline.into(), done.changed()).await;
        }
    }

    /// 调用方持有设备会话注册表锁，和关闭入口串行决定请求归属。
    pub(crate) fn launch(&self, app: QuickLaunchApp) -> Result<(), String> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err("应用会话正在关闭，请稍后从设备列表重新打开".into());
        }
        self.sender
            .try_send(Intent::Launch(app))
            .map_err(|_| "应用会话繁忙或已关闭，请重试".into())
    }
}

impl Actor {
    /// 先在注册表锁下停止接收，再处理此前已确认入队的启动，确保关闭竞态可见。
    fn stop_accepting(&mut self) {
        {
            let _sessions = self
                .runtime
                .standalone_sessions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            self.accepting.store(false, Ordering::Release);
        }
        while let Ok(intent) = self.receiver.try_recv() {
            match intent {
                Intent::Launch(app) => {
                    let shell = self.add(app);
                    if let Some(state) = self.windows.get_mut(&shell) {
                        state.snapshot.status = Status::SessionEnded {
                            message: "应用会话正在关闭，请从设备列表重新打开".into(),
                        };
                    }
                    self.publish(shell);
                }
                Intent::Cancel(shell) | Intent::Detach(shell) => {
                    self.input_hub.remove_shell(shell);
                    self.retire_pending_for_shell(shell);
                    self.router.remove(shell);
                    self.windows.remove(&shell);
                    let _ = self
                        .runtime
                        .window_command_sender()
                        .send(WindowCommand::Standalone(Box::new(
                            StandaloneCommand::Close { shell_id: shell },
                        )));
                }
                _ => {}
            }
        }
    }

    /// 撤权后的旧壳只显示终态，新的授权只能由设备列表发起新逻辑会话。
    fn end_revoked(&mut self, message: String) {
        self.stop_accepting();
        self.revoke_bindings();
        for state in self.windows.values_mut() {
            state.snapshot.status = Status::SessionEnded {
                message: format!("{message}。如需重新连接，请从设备列表重新打开应用"),
            };
        }
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }

    /// 根请求终止后回收同应用尚未选定的旧壳，避免它们永久占用连接。
    fn close_unattached_siblings(&mut self, root: SessionId) {
        for shell in take_unattached_siblings(&mut self.router, &mut self.windows, root) {
            self.retire_pending_for_shell(shell);
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::Standalone(Box::new(
                    StandaloneCommand::Close { shell_id: shell },
                )));
        }
    }

    /// 失败壳仅供用户重试或关闭，不应独占连接和剪贴板资源。
    fn has_active_shells(&self) -> bool {
        self.windows
            .values()
            .any(|state| !policy::preserve_launch_failure(&state.snapshot.status))
    }

    /// 连接错误只覆盖连接相关状态，单应用失败保持原来的重试语义；
    /// Failed 同时清除命令票据与输入连续链，避免旧桥继续操作已失效连接。
    fn publish_connection_status(&mut self, status: Status) {
        let failed = matches!(&status, Status::Failed { .. });
        for state in self.windows.values_mut() {
            if failed {
                state.set_continuity(None);
                state.ticket = None;
            }
            if !policy::preserve_launch_failure(&state.snapshot.status) {
                state.snapshot.status = status.clone();
            }
        }
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }

    /// 先原子占用失败壳的重试资格并退休旧待确认激活，避免等待连接期间重复点击产生多次请求。
    fn prepare_retry(&mut self, shell: SessionId) -> Option<bool> {
        self.retire_pending_for_shell(shell);
        let state = self.windows.get_mut(&shell)?;
        let reattach = state.prepare_retry()?;
        self.publish(shell);
        Some(reattach)
    }

    /// 每个显式启动入口分配稳定壳，多个远端窗口仍共用设备连接。
    fn add(&mut self, app: QuickLaunchApp) -> SessionId {
        let app_id = app.app_id.clone().unwrap_or_default();
        if let Some(shell) = self.router.find_app(&app_id) {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::Standalone(Box::new(
                    StandaloneCommand::Focus { shell_id: shell },
                )));
            return shell;
        }
        let shell = self.router.create_shell(app_id);
        let quality_preset = self
            .windows
            .values()
            .next()
            .map_or_else(nndesk_ui::AppWindowQualityPreset::default, |state| {
                state.snapshot.quality_preset
            });
        let snapshot = Snapshot {
            app_name: app.name.clone(),
            device_name: self.runtime.resolve_device_display_name(self.device),
            status: Status::Connecting {
                stage: "正在连接设备".into(),
            },
            clipboard_enabled: self.profile.clipboard_sync,
            quality_preset,
            ..Default::default()
        };
        self.windows.insert(
            shell,
            WindowState {
                app,
                snapshot,
                frames: None,
                ticket: None,
                continuity: None,
                paused_slot: None,
                request: None,
                request_reattach: false,
                candidate_request: None,
                candidates: Vec::new(),
                bridge: Bridge::with_input_hub(
                    shell,
                    None,
                    None,
                    None,
                    self.sender.clone(),
                    Arc::clone(&self.input_hub),
                ),
            },
        );
        self.publish(shell);
        shell
    }

    /// 快照和帧槽一起交给 UI，旧代次的桥接器只持有旧票据。
    fn publish(&mut self, shell: SessionId) {
        let Some(state) = self.windows.get_mut(&shell) else {
            return;
        };
        if state.bridge.ticket != state.ticket
            || state.bridge.continuity != state.continuity
            || state.bridge.candidate_request != state.candidate_request
        {
            state.bridge =
                state
                    .bridge
                    .rebind(state.ticket, state.continuity, state.candidate_request);
        }
        let bridge = state.bridge.clone();
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::Standalone(Box::new(
                StandaloneCommand::Upsert {
                    shell_id: shell,
                    snapshot: Box::new(state.snapshot.clone()),
                    bridge,
                    frames: state.frames.clone(),
                },
            )));
    }

    /// 重连期间撤销全部输入与帧槽，不清理用户仍可看到的窗口。
    fn disconnected(&mut self, attempt: u32) {
        self.revoke_bindings();
        const MAX_ATTEMPTS: u32 = 3;
        let clamped_attempt = attempt.clamp(1, MAX_ATTEMPTS);
        for state in self.windows.values_mut() {
            if !matches!(state.snapshot.status, Status::LaunchFailed { .. }) {
                state.snapshot.status = Status::Reconnecting {
                    attempt: clamped_attempt,
                    max_attempts: MAX_ATTEMPTS,
                };
            }
        }
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }

    /// 关闭连接前立即撤销帧与输入票据，避免异步清理期间继续操作旧窗口。
    fn revoke_bindings(&mut self) {
        for state in self.windows.values_mut() {
            state.request_reattach = policy::reconnect_reattach(
                state.request_reattach,
                state.request.is_some(),
                state.snapshot.window_id != 0,
            );
            state.expire_candidates();
            state.candidates.clear();
            state.request = None;
            state.set_continuity(None);
            state.ticket = None;
            state.frames = None;
            state.paused_slot = None;
            state.snapshot.window_id = 0;
            state.snapshot.stream_slot = None;
            state.snapshot.generation = 0;
            state.snapshot.can_restore_original_bounds = false;
            state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
        }
        self.requests.clear();
        self.cancelled_requests.clear();
        self.detached_windows.clear();
        self.requested_icons.clear();
        self.supports_icons = false;
        self.supports_input_epoch = false;
        self.hard_pauses.clear();
        self.pending_activation = None;
        for shell in self.windows.keys().copied().collect::<Vec<_>>() {
            self.publish(shell);
        }
    }
}
