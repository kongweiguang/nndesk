//! 桌面内嵌被控端 Plane 0 控制任务参数与共享上下文（拆离自 `host_control.rs`）。
//
//! @author kongweiguang

use super::*;

/// Plane 0 控制流接收泵构造参数。
pub(crate) struct ControlRxArgs {
    pub app: Option<crate::host_pumps::app::AppPump>,
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub webrtc_ctrl_rx: mpsc::Receiver<ControlMessage>,
    pub drop_target_resolver: Option<DropTargetDirResolver>,
    pub file_guard: Arc<nndesk_platform::HostFileAccessGuard>,
    pub local_clip_shelf: Arc<VirtualClipboardShelf>,
    pub vclip_mount: Arc<crate::virtual_clip_bridge::DesktopVirtualClipboardMount>,
    pub ext_replied: AtomicBool,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_clipboard: Option<Arc<nndesk_platform::SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub encoded_rx_slot: Arc<Mutex<(Receiver<EncodedFrame>, u64)>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub active_hw_encode: Arc<AtomicBool>,
    /// 当前主屏运行器启动/重建时实际获得的门控硬编准入值（用于区分“启动期无硬编”与“已尝试硬编”）。
    pub active_runner_hw_allowed: Arc<AtomicBool>,
    pub active_capture_backend: Arc<Mutex<&'static str>>,
    pub capture_backend: &'static str,
    pub video_caps_notify: Option<Arc<Notify>>,
    pub video_caps_force_publish: Option<Arc<AtomicBool>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub selected_output_device: Arc<Mutex<Option<String>>>,
    pub selected_input_device: Arc<Mutex<Option<String>>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub audio_rebind_notify: Arc<Notify>,
    pub clipboard_sync: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端写入本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_platform::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::host_pumps::clip_bulk::ClipGate>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub voice_intercom_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub video_free: bool,
    pub cancel_ctrl: CancellationToken,
    pub reclaim_notify: CancellationToken,
    pub voice_op_lock: Arc<AsyncMutex<()>>,
    pub runner_op_lock: Arc<AsyncMutex<()>>,
    pub input_uipi_blocked: Arc<InputUipiBlockTracker>,
    pub elevation_in_progress: Arc<AtomicBool>,
    pub window_cmd_tx: Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>,
    pub service_adopt_patch_builder: Option<crate::host_service::ServiceAdoptPatchBuilder>,
    /// 启动时主屏媒体运行器的可恢复编码故障监听接收端（由控制任务立即接管）。
    pub primary_recovery_rx: Option<nndesk_media::HostEncoderRecoveryReceiver>,
}

/// 供非阻塞 Plane 0 循环与独立有界 OS/媒体后台任务共享的控制上下文。
pub(crate) struct ControlRxContext {
    pub app: Option<crate::host_pumps::app::AppPump>,
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub drop_target_resolver: Option<DropTargetDirResolver>,
    pub file_guard: Arc<nndesk_platform::HostFileAccessGuard>,
    pub local_clip_shelf: Arc<VirtualClipboardShelf>,
    pub vclip_mount: Arc<crate::virtual_clip_bridge::DesktopVirtualClipboardMount>,
    pub ext_replied: AtomicBool,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_clipboard: Option<Arc<nndesk_platform::SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub encoded_rx_slot: Arc<Mutex<(Receiver<EncodedFrame>, u64)>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub active_hw_encode: Arc<AtomicBool>,
    /// 当前主屏运行器启动/重建时实际获得的门控硬编准入值，仅在替代运行器成功挂载后更新。
    pub(crate) active_runner_hw_allowed: Arc<AtomicBool>,
    pub(crate) active_capture_backend: Arc<Mutex<&'static str>>,
    pub capture_backend: &'static str,
    pub(crate) video_caps_notify: Option<Arc<Notify>>,
    pub(crate) video_caps_force_publish: Option<Arc<AtomicBool>>,
    pub prefer_hardware_codec: Arc<AtomicBool>,
    pub saved_hw_format: Mutex<Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub selected_output_device: Arc<Mutex<Option<String>>>,
    pub selected_input_device: Arc<Mutex<Option<String>>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub audio_rebind_notify: Arc<Notify>,
    pub clipboard_sync: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端写入本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_platform::ClipboardOutboundGuard,
    pub(crate) clip_gate: Arc<crate::host_pumps::clip_bulk::ClipGate>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub voice_intercom_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub video_free: bool,
    pub cancel_ctrl: CancellationToken,
    pub reclaim_notify: CancellationToken,
    pub display_op_lock: AsyncMutex<()>,
    /// 会话级虚拟屏阻塞驱动操作在途守卫：超时返回后阻止新请求继续向驱动堆积阻塞线程。
    pub(crate) virtual_display_op_in_flight: Arc<AtomicBool>,
    pub runner_op_lock: Arc<AsyncMutex<()>>,
    /// 每会话发射互斥锁：串行化正常 Tracked ACK 发送与主动安全状态推送的采样/入队。
    pub(crate) security_ack_tx_lock: Arc<AsyncMutex<()>>,
    /// 会话级主动安全状态推送邮箱；正常 ACK 成功清理陈旧脏标记后由此发布。
    pub(crate) proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox,
    /// 主屏运行器单调代次，防止旧运行器故障降级新运行器。
    pub primary_runner_generation: Arc<std::sync::atomic::AtomicU64>,
    /// 恢复候选耗尽后可观测终态。
    pub primary_recovery_exhausted: Arc<AtomicBool>,
    pub voice_op_lock: Arc<AsyncMutex<()>>,
    pub input_uipi_blocked: Arc<InputUipiBlockTracker>,
    pub elevation_in_progress: Arc<AtomicBool>,
    pub window_cmd_tx: Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>,
    pub service_adopt_patch_builder: Option<crate::host_service::ServiceAdoptPatchBuilder>,
    /// 主屏运行器致命退出监听任务守卫（P3-6）。
    pub(crate) fatal_watcher: Mutex<Option<nndesk_host_runtime::session_control::AbortOnDrop>>,
    /// 主屏运行器编码器恢复监听任务守卫（P3-6）。
    pub(crate) recovery_watcher: Mutex<Option<nndesk_host_runtime::session_control::AbortOnDrop>>,
}

impl From<ControlRxArgs> for ControlRxContext {
    fn from(args: ControlRxArgs) -> Self {
        let prefer_hw = args.deps.prefer_hardware_encoder;
        let primary_runner_generation = args.subordinate_runners.primary_runner_generation_handle();
        if !prefer_hw {
            let _ = args
                .orchestrator
                .set_session_hardware_codec(args.session_id, false);
        }
        Self {
            deps: args.deps,
            peer_ctrl: args.peer_ctrl,
            webrtc_slot: args.webrtc_slot,
            drop_target_resolver: args.drop_target_resolver,
            file_guard: args.file_guard,
            local_clip_shelf: args.local_clip_shelf,
            vclip_mount: args.vclip_mount,
            ext_replied: args.ext_replied,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            system_clipboard: args.system_clipboard,
            system_control: args.system_control,
            power_guard: args.power_guard,
            runner_for_ctrl: args.runner_for_ctrl,
            subordinate_runners: args.subordinate_runners,
            encoded_rx_slot: args.encoded_rx_slot,
            injector_for_ctrl: args.injector_for_ctrl,
            abr_for_ctrl: args.abr_for_ctrl,
            relay_cap_policy_provider: args.relay_cap_policy_provider,
            cfg_for_ctrl: args.cfg_for_ctrl,
            active_codec: args.active_codec,
            active_hw_encode: args.active_hw_encode,
            active_runner_hw_allowed: args.active_runner_hw_allowed,
            active_capture_backend: args.active_capture_backend,
            capture_backend: args.capture_backend,
            video_caps_notify: args.video_caps_notify,
            video_caps_force_publish: args.video_caps_force_publish,
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hw)),
            saved_hw_format: Mutex::new(None),
            audio_enabled: args.audio_enabled,
            selected_output_device: args.selected_output_device,
            selected_input_device: args.selected_input_device,
            preferred_virtual_mic: args.preferred_virtual_mic,
            audio_rebind_notify: args.audio_rebind_notify,
            clipboard_sync: args.clipboard_sync,
            clipboard_outbound: args.clipboard_outbound,
            clip_gate: args.clip_gate,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            voice_intercom_enabled: args.voice_intercom_enabled,
            mic_player: args.mic_player,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            video_free: args.video_free,
            app: args.app,
            cancel_ctrl: args.cancel_ctrl,
            reclaim_notify: args.reclaim_notify,
            display_op_lock: AsyncMutex::new(()),
            virtual_display_op_in_flight: Arc::new(AtomicBool::new(false)),
            runner_op_lock: args.runner_op_lock,
            security_ack_tx_lock: Arc::new(AsyncMutex::new(())),
            proactive_push_mailbox: proactive_push::ProactiveSecurityMailbox::default(),
            primary_runner_generation,
            primary_recovery_exhausted: Arc::new(AtomicBool::new(false)),
            voice_op_lock: args.voice_op_lock,
            input_uipi_blocked: args.input_uipi_blocked,
            elevation_in_progress: args.elevation_in_progress,
            window_cmd_tx: args.window_cmd_tx,
            service_adopt_patch_builder: args.service_adopt_patch_builder,
            fatal_watcher: Mutex::new(None),
            recovery_watcher: Mutex::new(None),
        }
    }
}

impl ControlRxContext {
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

/// 统一隐私同步与捕获策略重试工作线程；启动首拍读取权威系统态，瞬时失败按有界退避自愈。
pub(super) fn spawn_cursor_privacy_watch(ctx: Arc<ControlRxContext>) -> JoinHandle<()> {
    let cursor = ctx.subordinate_runners.cursor_registry();
    let map = ctx.subordinate_runners.clone();
    let system_control = Arc::clone(&ctx.system_control);
    let cancel = ctx.cancel_ctrl.clone();
    tokio::spawn(
        crate::host_pumps::host_cursor::run_capture_reconciliation_worker(
            cursor,
            move || system_control.effective_privacy_mode() != PrivacyScreenMode::Off,
            move || map.reconcile_all_cursor_captures(),
            cancel,
            Duration::from_millis(100),
        ),
    )
}

/// 被控端在注入键盘输入前等待刚提交的剪贴板写入落盘的有界预算，避免 `Ctrl+V` 抢在异步写盘前执行。
pub(super) const HOST_CLIPBOARD_BEFORE_INPUT_WAIT: Duration = Duration::from_millis(300);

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
