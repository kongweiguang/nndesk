//! 无头被控端单会话 Plane 0 控制上下文、参数包与子任务 RAII 守卫（`session_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_media::HostMediaRunner;
use nndesk_net::{AbrController, IrohPeerTransport};
use nndesk_platform::SystemClipboardPort;
use nndesk_proto::{AccessMode, PrivacyScreenMode, SessionId, VideoCodecKind};
use nndesk_session_core::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, InputUipiBlockTracker,
    ports::{
        media::{AudioPlayer, EncoderConfig, InputInjector},
        system::HostPowerControlPort,
    },
    tools::VirtualClipboardShelf,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{guard_ops::SessionControlState, proactive_push};
use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    session_control_os::new_async_op_lock,
    session_pumps::{SessionPumpDeps, subordinate::SubordinateDisplayMap},
    session_vclip_bridge::HostVirtualClipboardMount,
};

/// 被控端在注入键盘输入前等待刚提交的剪贴板写入落盘的有界预算，避免 `Ctrl+V` 抢在异步写盘前执行。
pub(super) const HOST_CLIPBOARD_BEFORE_INPUT_WAIT: Duration = Duration::from_millis(300);

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) app: Option<crate::session_pumps::app::AppPump>,
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) webrtc_slot: WebRtcSessionSlot,
    pub(crate) webrtc_ctrl_rx: mpsc::Receiver<ControlMessage>,
    pub(crate) file_guard: Arc<nndesk_platform::HostFileAccessGuard>,
    pub(crate) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(crate) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(crate) ext_replied: AtomicBool,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub(crate) clipboard_outbound: nndesk_platform::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::session_pumps::clip_bulk::ClipGate>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) voice_intercom_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) active_hw_encode: Arc<AtomicBool>,
    pub(crate) active_capture_backend: Arc<Mutex<&'static str>>,
    pub(crate) capture_backend: &'static str,
    pub(crate) video_caps_notify: Option<Arc<Notify>>,
    pub(crate) video_caps_force_publish: Option<Arc<AtomicBool>>,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) reclaim_notify: CancellationToken,
    pub(crate) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(crate) runner_op_lock: Arc<AsyncMutex<()>>,
    pub(crate) input_uipi_blocked: Arc<InputUipiBlockTracker>,
    /// 启动时主屏媒体运行器的可恢复编码故障监听接收端（由控制任务立即接管）。
    pub(crate) primary_recovery_rx: Option<nndesk_media::HostEncoderRecoveryReceiver>,
}

/// 供非阻塞 Plane 0 循环与独立有界后台任务共享的控制上下文。
pub(crate) struct ControlContext {
    pub(crate) app: Option<crate::session_pumps::app::AppPump>,
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) webrtc_slot: WebRtcSessionSlot,
    pub(crate) file_guard: Arc<nndesk_platform::HostFileAccessGuard>,
    pub(crate) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(crate) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(crate) ext_replied: AtomicBool,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub(crate) clipboard_outbound: nndesk_platform::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::session_pumps::clip_bulk::ClipGate>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) voice_intercom_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) active_hw_encode: Arc<AtomicBool>,
    /// 当前主屏运行器启动/重建时实际获得的门控硬编准入值（用于护盾恢复后从软编自动切回硬编，P3-4）。
    pub(crate) active_runner_hw_allowed: Arc<AtomicBool>,
    pub(crate) active_capture_backend: Arc<Mutex<&'static str>>,
    pub(crate) capture_backend: &'static str,
    pub(crate) video_caps_notify: Option<Arc<Notify>>,
    pub(crate) video_caps_force_publish: Option<Arc<AtomicBool>>,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) reclaim_notify: CancellationToken,
    pub(crate) display_op_lock: AsyncMutex<()>,
    /// 会话级虚拟屏阻塞驱动操作在途守卫：超时返回后阻止新请求继续向驱动堆积阻塞线程。
    pub(crate) virtual_display_op_in_flight: Arc<AtomicBool>,
    pub(crate) runner_op_lock: Arc<AsyncMutex<()>>,
    /// 每会话发射互斥锁：串行化正常 Tracked ACK 发送与主动安全状态推送的采样/入队。
    pub(crate) security_ack_tx_lock: Arc<AsyncMutex<()>>,
    /// 会话级主动安全状态推送邮箱；正常 ACK 成功清理陈旧脏标记后由此发布。
    pub(crate) proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox,
    /// 主屏运行器单调代次，防止旧运行器故障降级新运行器。
    pub(crate) primary_runner_generation: Arc<std::sync::atomic::AtomicU64>,
    /// 恢复候选耗尽后可观测终态。
    pub(crate) primary_recovery_exhausted: Arc<AtomicBool>,
    pub(crate) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(crate) input_uipi_blocked: Arc<InputUipiBlockTracker>,
    /// 主屏运行器致命退出监听任务守卫（P3-6）。
    pub(crate) fatal_watcher: Mutex<Option<AbortOnDrop>>,
    /// 主屏运行器编码器恢复监听任务守卫（P3-6）。
    pub(crate) recovery_watcher: Mutex<Option<AbortOnDrop>>,
}

impl From<ControlRxArgs> for ControlContext {
    fn from(args: ControlRxArgs) -> Self {
        let initial_hw_allowed = args.deps.prefer_hardware_encoder;
        let primary_runner_generation = args.subordinate_runners.primary_runner_generation_handle();
        if !args
            .control_state
            .prefer_hardware_codec
            .load(Ordering::SeqCst)
        {
            let _ = args
                .orchestrator
                .set_session_hardware_codec(args.session_id, false);
        }
        Self {
            deps: args.deps,
            peer: args.peer,
            webrtc_slot: args.webrtc_slot,
            file_guard: args.file_guard,
            virtual_clip_shelf: args.virtual_clip_shelf,
            vclip_mount: args.vclip_mount,
            ext_replied: args.ext_replied,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            clipboard_sync_enabled: args.clipboard_sync_enabled,
            clipboard_outbound: args.clipboard_outbound,
            clip_gate: args.clip_gate,
            audio_enabled: args.audio_enabled,
            selected_output_device: args.selected_output_device,
            selected_input_device: args.selected_input_device,
            audio_notify: args.audio_notify,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            voice_intercom_enabled: args.voice_intercom_enabled,
            mic_player: args.mic_player,
            control_state: args.control_state,
            system_control: args.system_control,
            media_runner: args.media_runner,
            subordinate_runners: args.subordinate_runners,
            runner_bridge_cancel: args.runner_bridge_cancel,
            injector: args.injector,
            abr: args.abr,
            active_enc_cfg: args.active_enc_cfg,
            active_codec: args.active_codec,
            active_hw_encode: args.active_hw_encode,
            active_runner_hw_allowed: Arc::new(AtomicBool::new(initial_hw_allowed)),
            active_capture_backend: args.active_capture_backend,
            capture_backend: args.capture_backend,
            video_caps_notify: args.video_caps_notify,
            video_caps_force_publish: args.video_caps_force_publish,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            video_free: args.video_free,
            app: args.app,
            cancel: args.cancel,
            reclaim_notify: args.reclaim_notify,
            display_op_lock: new_async_op_lock(),
            virtual_display_op_in_flight: Arc::new(AtomicBool::new(false)),
            runner_op_lock: args.runner_op_lock,
            security_ack_tx_lock: Arc::new(AsyncMutex::new(())),
            proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox::default(),
            primary_runner_generation,
            primary_recovery_exhausted: Arc::new(AtomicBool::new(false)),
            voice_op_lock: args.voice_op_lock,
            input_uipi_blocked: args.input_uipi_blocked,
            fatal_watcher: Mutex::new(None),
            recovery_watcher: Mutex::new(None),
        }
    }
}

impl ControlContext {
    /// 请求当前桌面视频会话的串行能力发布任务重通告 `PeerCapabilitiesExt`。
    ///
    /// 返回 `true` 表示已投递至串行发布器；返回 `false` 表示当前会话无发布器（免视频或独立应用）。
    pub(crate) fn request_video_capabilities_publish(&self, force: bool) -> bool {
        let (Some(notify), Some(force_publish)) = (
            self.video_caps_notify.as_ref(),
            self.video_caps_force_publish.as_ref(),
        ) else {
            return false;
        };
        if force {
            force_publish.store(true, Ordering::Release);
        }
        notify.notify_one();
        true
    }
}

/// 统一隐私同步与捕获策略重试工作线程；与桌面端共用同一循环和诚实回滚语义。
pub(super) fn spawn_cursor_privacy_watch(ctx: Arc<ControlContext>) -> JoinHandle<()> {
    let cursor = ctx.subordinate_runners.cursor_registry();
    let map = ctx.subordinate_runners.clone();
    let system_control = Arc::clone(&ctx.system_control);
    let cancel = ctx.cancel.clone();
    tokio::spawn(
        crate::session_pumps::session_cursor::run_capture_reconciliation_worker(
            cursor,
            move || system_control.effective_privacy_mode() != PrivacyScreenMode::Off,
            move || map.reconcile_all_cursor_captures(),
            cancel,
            Duration::from_millis(100),
        ),
    )
}

/// 仅按键按下与文本注入需要与剪贴板同步保序；按键释放不等待，避免修饰键迟释卡键。
pub(super) fn is_keyboard_injection_message(msg: &ControlMessage) -> bool {
    matches!(
        msg,
        ControlMessage::InputReliable(
            nndesk_proto::ReliableInputEvent::Key {
                state: nndesk_proto::KeyState::Pressed,
                ..
            } | nndesk_proto::ReliableInputEvent::UnicodeText { .. }
        ) | ControlMessage::AppWindowInput {
            event: nndesk_proto::AppWindowInputEvent::Key {
                state: nndesk_proto::KeyState::Pressed,
                ..
            } | nndesk_proto::AppWindowInputEvent::Text { .. },
            ..
        } | ControlMessage::AppWindowInputEpoch {
            event: nndesk_proto::AppWindowInputEvent::Key {
                state: nndesk_proto::KeyState::Pressed,
                ..
            } | nndesk_proto::AppWindowInputEvent::Text { .. },
            ..
        }
    )
}

/// 后台子任务 RAII 守卫：外层控制任务正常退出或被 `abort()` 时均确定性中止子任务，避免孤儿任务泄漏。
pub struct AbortOnDrop(pub JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 剪贴板异步写盘任务 RAII 守卫：退出、替换写手或外层任务被 `abort()` 时同步取消令牌并中止工作任务。
pub struct ClipWriterTaskGuard {
    pub handle: JoinHandle<()>,
    pub token: CancellationToken,
}

impl Drop for ClipWriterTaskGuard {
    fn drop(&mut self) {
        self.token.cancel();
        self.handle.abort();
    }
}
