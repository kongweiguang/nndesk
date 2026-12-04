//! 主控端实时会话运行时（`LiveViewerSession`）：驱动 `ViewerSessionOrchestrator` 建链与重连、
//! 托管单连接多屏独立解码线程与四平面任务、维护 WebRTC AEC3 参考流及乐观画质防覆盖快照。
//!
//! @author kongweiguang

#[path = "viewer_session_frames.rs"]
mod frames;
#[path = "viewer_session_lifecycle.rs"]
mod lifecycle;
#[path = "viewer_session_mic.rs"]
mod mic;

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, CursorShapeUpdate, DisplayModeDescriptor, FileTransferService,
    InstalledAppDescriptor, StreamNegotiation, ViewerConnectRequest, ViewerSessionOrchestrator,
    ViewerSessionSnapshot,
    ports::{
        media::{DecodedFrame, VirtualDisplaySpec},
        system::ClipboardPort,
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    DeviceId, QuickLaunchApp, SessionGeneration, SessionId, SessionPhase, StreamProfile,
};
use nndesk_media::{AtomicLatestFrameSlot, audio::AudioRenderReferenceTap};
use nndesk_transport::IrohPeerTransport;
use nndesk_ui::{MacKeyMapping, SystemControlAck};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{shared_peer::now_unix_us, viewer_pumps::ViewerAudioCommand};

/// 单会话待消费 `SystemControlAck` 队列上限。
pub(crate) const MAX_PENDING_CONTROL_ACKS: usize = 64;
/// 用户乐观更新 `StreamProfile` 后等待远端权威 `NegotiateStream` 回包的保护窗口（防止 240ms 快照轮询闪回旧值）。
const OPTIMISTIC_PROFILE_GUARD_WINDOW: Duration = Duration::from_millis(1500);

/// 主控端远端静音状态追踪器：在远端拒绝或发送失败时精确回滚至上次权威确认态。
#[derive(Debug, Default)]
pub(crate) struct HostMuteTracker {
    pub(crate) confirmed: bool,
    pub(crate) pending: VecDeque<bool>,
}

/// 读取当前生效跨平台 macOS 修饰键映射的回调类型。
pub type MacKeyMappingReader = Arc<dyn Fn() -> MacKeyMapping + Send + Sync>;

/// 会话传输建链/重连就绪后的通知钩子（用于热替换关联的端口映射隧道底层连接）。
pub type TransportReadyHook =
    Arc<dyn Fn(SessionId, Option<DeviceId>, Arc<dyn PeerTransport>) + Send + Sync>;

pub use lifecycle::ActiveViewerPipelines;
pub(crate) type SharedIrohTransportSlot = Arc<Mutex<Option<Arc<IrohPeerTransport>>>>;

/// 单个主控端远程桌面连接绑定的实时会话运行时（支持单连接多屏独立拆窗共享同一实例）。
pub struct LiveViewerSession {
    pub(crate) device_name: String,
    pub(crate) device_id: Option<DeviceId>,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) orchestrator: Arc<ViewerSessionOrchestrator>,
    pub(crate) request: Mutex<ViewerConnectRequest>,
    pub(crate) file_transfer: Arc<FileTransferService>,
    pub(crate) clipboard: Option<Arc<dyn ClipboardPort>>,
    pub(crate) diagnostics_dir: PathBuf,
    pub(crate) prefer_hardware_decoder: AtomicBool,
    pub(crate) enable_audio_playback: bool,
    pub(crate) audio_enabled: AtomicBool,
    pub(crate) audio_volume: Arc<AtomicU32>,
    pub(crate) aec_reference_tap: Arc<AudioRenderReferenceTap>,
    pub(crate) audio_cmd_tx: Mutex<Option<crossbeam_channel::Sender<ViewerAudioCommand>>>,
    pub(crate) selected_local_output_device: Mutex<Option<String>>,
    pub(crate) selected_local_input_device: Mutex<Option<String>>,
    pub(crate) clipboard_sync: AtomicBool,
    pub(crate) host_muted: AtomicBool,
    pub(crate) host_mute_tracker: Mutex<HostMuteTracker>,
    pub(crate) mic_passthrough: AtomicBool,
    pub(crate) mic_requested: AtomicBool,
    pub(crate) mic_device_cmd_tx: Mutex<Option<crossbeam_channel::Sender<Option<String>>>>,
    pub(crate) mic_task: Mutex<Option<JoinHandle<()>>>,
    pub(crate) mic_cancel: Mutex<Option<CancellationToken>>,
    pub(crate) lock_on_disconnect: Arc<AtomicBool>,
    pub(crate) force_relay: AtomicBool,
    pub(crate) uac_warning: AtomicBool,
    pub(crate) actual_width: AtomicU32,
    pub(crate) actual_height: AtomicU32,
    pub(crate) last_interaction_us: AtomicU64,
    pub(crate) remote_failure: Mutex<Option<(SessionGeneration, String)>>,
    pub(crate) latest_cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    pub(crate) pending_cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    pub(crate) system_control_acks: Mutex<VecDeque<SystemControlAck>>,
    pub(crate) synced_negotiated_profile: Mutex<Option<StreamNegotiation>>,
    pub(crate) optimistic_profile: Mutex<Option<(Instant, StreamProfile)>>,
    pub(crate) display_modes: Mutex<HashMap<u16, Vec<DisplayModeDescriptor>>>,
    pub(crate) installed_apps: Mutex<Vec<InstalledAppDescriptor>>,
    pub(crate) installed_apps_waiters: Mutex<Vec<oneshot::Sender<Vec<InstalledAppDescriptor>>>>,
    pub(crate) launch_app_on_connect: Mutex<Option<QuickLaunchApp>>,
    pub(crate) preferred_display_id: Mutex<Option<u16>>,
    pub(crate) fallback_auth_method: Mutex<Option<AuthMethod>>,
    pub(crate) local_display_spec: Mutex<Option<VirtualDisplaySpec>>,
    pub(crate) mac_key_mapping_reader: Mutex<Option<MacKeyMappingReader>>,
    pub(crate) iroh_transport_slot: Mutex<Option<SharedIrohTransportSlot>>,
    pub(crate) on_transport_ready: Mutex<Option<TransportReadyHook>>,
    pub(crate) latest_slot: Mutex<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
    pub(crate) ui_wakeup: Arc<Notify>,
    pub(crate) per_display_slots: Mutex<HashMap<u16, Arc<AtomicLatestFrameSlot<DecodedFrame>>>>,
    pub(crate) per_display_wakeups: Mutex<HashMap<u16, Arc<Notify>>>,
    pub(crate) per_display_rendered_images: Mutex<HashMap<u16, Arc<gpui_pre::RenderImage>>>,
    pub(crate) detached_displays: Mutex<BTreeSet<u16>>,
    pub(crate) last_rendered_image: Mutex<Option<Arc<gpui_pre::RenderImage>>>,
    pub(crate) last_rendered_frame: Mutex<Option<DecodedFrame>>,
    pub(crate) lifecycle_lock: AsyncMutex<()>,
    pub(crate) active_pipelines: AsyncMutex<Option<ActiveViewerPipelines>>,
}

/// 创建 `LiveViewerSession` 所需的结构化初始化参数。
pub struct ViewerSessionInit {
    pub device_name: String,
    pub runtime: tokio::runtime::Handle,
    pub endpoint: Arc<dyn TransportEndpoint>,
    pub request: ViewerConnectRequest,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub diagnostics_dir: PathBuf,
    pub prefer_hardware_decoder: bool,
    pub enable_audio_playback: bool,
}

impl LiveViewerSession {
    /// 创建处于 `Idle` 态的主控端实时会话实例，后续通过 `connect_and_start` 启动真实 Iroh 建链与解码。
    pub fn create(init: ViewerSessionInit) -> Result<Arc<Self>, AppError> {
        let device_id = init.request.device_id;
        let audio_enabled = init.request.profile.audio_enabled && init.enable_audio_playback;
        let clipboard_sync = init.request.profile.clipboard_sync;
        let orchestrator = Arc::new(ViewerSessionOrchestrator::new(
            init.endpoint,
            init.request.target.endpoint_id.clone(),
            init.request.device_id,
            init.request.access_mode,
            init.request.profile.clone(),
        )?);
        Ok(Arc::new(Self {
            device_name: init.device_name,
            device_id,
            runtime: init.runtime,
            orchestrator,
            request: Mutex::new(init.request),
            file_transfer: init.file_transfer,
            clipboard: init.clipboard,
            diagnostics_dir: init.diagnostics_dir,
            prefer_hardware_decoder: AtomicBool::new(init.prefer_hardware_decoder),
            enable_audio_playback: init.enable_audio_playback,
            audio_enabled: AtomicBool::new(audio_enabled),
            audio_volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            aec_reference_tap: Arc::new(AudioRenderReferenceTap::new()),
            audio_cmd_tx: Mutex::new(None),
            selected_local_output_device: Mutex::new(None),
            selected_local_input_device: Mutex::new(None),
            clipboard_sync: AtomicBool::new(clipboard_sync),
            host_muted: AtomicBool::new(false),
            host_mute_tracker: Mutex::new(HostMuteTracker::default()),
            mic_passthrough: AtomicBool::new(false),
            mic_requested: AtomicBool::new(false),
            mic_device_cmd_tx: Mutex::new(None),
            mic_task: Mutex::new(None),
            mic_cancel: Mutex::new(None),
            lock_on_disconnect: Arc::new(AtomicBool::new(false)),
            force_relay: AtomicBool::new(false),
            uac_warning: AtomicBool::new(false),
            actual_width: AtomicU32::new(0),
            actual_height: AtomicU32::new(0),
            last_interaction_us: AtomicU64::new(0),
            remote_failure: Mutex::new(None),
            latest_cursor_shape: Mutex::new(None),
            pending_cursor_shape: Mutex::new(None),
            system_control_acks: Mutex::new(VecDeque::new()),
            synced_negotiated_profile: Mutex::new(None),
            optimistic_profile: Mutex::new(None),
            display_modes: Mutex::new(HashMap::new()),
            installed_apps: Mutex::new(Vec::new()),
            installed_apps_waiters: Mutex::new(Vec::new()),
            launch_app_on_connect: Mutex::new(None),
            preferred_display_id: Mutex::new(None),
            fallback_auth_method: Mutex::new(None),
            local_display_spec: Mutex::new(None),
            mac_key_mapping_reader: Mutex::new(None),
            iroh_transport_slot: Mutex::new(None),
            on_transport_ready: Mutex::new(None),
            latest_slot: Mutex::new(Arc::new(AtomicLatestFrameSlot::new())),
            ui_wakeup: Arc::new(Notify::new()),
            per_display_slots: Mutex::new(HashMap::new()),
            per_display_wakeups: Mutex::new(HashMap::new()),
            per_display_rendered_images: Mutex::new(HashMap::new()),
            detached_displays: Mutex::new(BTreeSet::new()),
            last_rendered_image: Mutex::new(None),
            last_rendered_frame: Mutex::new(None),
            lifecycle_lock: AsyncMutex::new(()),
            active_pipelines: AsyncMutex::new(None),
        }))
    }

    /// 注入具象 `IrohPeerTransport` 捕获槽，以便接收泵直接订阅 `StreamReset` 事件。
    pub fn set_iroh_transport_slot(&self, slot: Arc<Mutex<Option<Arc<IrohPeerTransport>>>>) {
        *self
            .iroh_transport_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(slot);
    }

    /// 读取最近一次建链捕获的具象 `Arc<IrohPeerTransport>`（测试替身端点下返回 `None`）。
    pub(crate) fn current_iroh_transport(&self) -> Option<Arc<IrohPeerTransport>> {
        self.iroh_transport_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    /// 注册会话传输连接就绪/重连钩子。
    pub fn set_on_transport_ready(&self, hook: TransportReadyHook) {
        *self
            .on_transport_ready
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 返回会话稳定领域主键。
    pub fn session_id(&self) -> SessionId {
        self.orchestrator.snapshot().session_id
    }

    /// 返回关联的设备簿主键（一次性远程协助时为 `None`）。
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// 返回用于绑定文件传输、端口映射与终端工具窗口的唯一隔离 `DeviceId`：
    /// 若为一次性远程协助（`device_id == None`），确定性映射为 `DeviceId(session_id.0)`，彻底根除串台到 `devices.first()` 的缺陷。
    pub fn effective_device_id(&self) -> DeviceId {
        self.device_id
            .unwrap_or_else(|| DeviceId(self.session_id().0))
    }

    /// 记录一次用户键鼠输入时间戳（供 `800ms` 交互无帧看门狗自动发 `RequestIdr` 使用）。
    pub fn record_user_interaction(&self) {
        self.last_interaction_us
            .store(now_unix_us(), Ordering::Release);
    }

    /// 读取最近一次用户交互的微秒时间戳。
    pub fn last_interaction_us(&self) -> u64 {
        self.last_interaction_us.load(Ordering::Acquire)
    }

    /// 读取当前会话的硬件解码器偏好。
    pub fn prefer_hardware_decoder(&self) -> bool {
        self.prefer_hardware_decoder.load(Ordering::Relaxed)
    }

    /// 更新当前会话的硬件解码器偏好。
    pub fn set_prefer_hardware_decoder(&self, enabled: bool) {
        self.prefer_hardware_decoder
            .store(enabled, Ordering::Relaxed);
    }

    /// 读取当前会话是否开启强制安全中转（Relay）。
    pub fn is_force_relay_enabled(&self) -> bool {
        self.force_relay.load(Ordering::Acquire)
    }

    /// 配置“断开会话后自动锁屏”原子开关。
    pub fn set_lock_on_disconnect(&self, enabled: bool) {
        self.lock_on_disconnect.store(enabled, Ordering::Release);
    }

    /// 读取“断开会话后自动锁屏”状态。
    pub fn lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.load(Ordering::Acquire)
    }

    /// 原子消费一次“断开会话后自动锁屏”标志。
    pub fn take_lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.swap(false, Ordering::AcqRel)
    }

    /// 设置控制端远端音频播放音量（夹紧至 `0.0..=1.0`）。
    pub fn set_audio_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.audio_volume
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// 读取控制端远端音频播放音量。
    pub fn audio_volume(&self) -> f32 {
        f32::from_bits(self.audio_volume.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// 用被控端权威返回的 `StreamNegotiation` 同步本地 `profile` 并解除乐观保护锁。
    pub fn sync_profile_from_negotiated(&self, negotiated: &StreamNegotiation) {
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(negotiated.clone());
        let mut req = self.request.lock().unwrap_or_else(|p| p.into_inner());
        req.profile.preferred_codec = negotiated.selected_codec;
        req.profile.chroma = negotiated.chroma;
        req.profile.color_depth = negotiated.color_depth;
        req.profile.target_fps = negotiated.target_fps;
        req.profile.audio_enabled = negotiated.audio_enabled;
    }

    /// 配置建链成功后自动派发的快速启动应用。
    pub fn set_launch_app_on_connect(&self, app: Option<QuickLaunchApp>) {
        *self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = app;
    }

    /// 配置建链成功后自动切换的预设目标显示器 ID。
    pub fn set_preferred_display_id(&self, display_id: Option<u16>) {
        *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_id;
    }

    /// 配置 6 位纯数字凭据的备选鉴权方式。
    pub fn set_fallback_auth_method(&self, method: Option<AuthMethod>) {
        *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = method;
    }

    /// 注入本机主屏物理分辨率与刷新率。
    pub fn set_local_display_spec(&self, spec: Option<VirtualDisplaySpec>) {
        *self
            .local_display_spec
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = spec;
    }

    /// 读取本机主屏物理分辨率与刷新率快照。
    pub fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        *self
            .local_display_spec
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 注入实时读取跨平台 macOS 修饰键映射偏好的回调。
    pub fn set_mac_key_mapping_reader(&self, reader: MacKeyMappingReader) {
        *self
            .mac_key_mapping_reader
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(reader);
    }

    /// 读取当前生效的跨平台 macOS 修饰键映射偏好。
    pub fn mac_key_mapping(&self) -> MacKeyMapping {
        self.mac_key_mapping_reader
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|reader| reader())
            .unwrap_or_default()
    }

    /// 返回关联的应用层文件传输服务句柄。
    pub fn file_transfer(&self) -> &Arc<FileTransferService> {
        &self.file_transfer
    }

    /// 返回当前是否已将远端物理扬声器静音。
    pub fn is_host_muted(&self) -> bool {
        self.host_muted.load(Ordering::Relaxed)
    }

    /// 返回被控端是否触发 UAC / 安全桌面访问拒绝提示。
    pub fn uac_warning(&self) -> bool {
        self.uac_warning.load(Ordering::Relaxed)
    }

    /// 读取远端最近下发的光标形状增量快照。
    pub fn latest_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 返回当前只读会话快照：优先保护在途乐观 `UpdateProfile` 不被 240ms 轮询闪回覆盖，收到 `NegotiateStream` 后平滑对齐权威参数。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let mut snap = self.orchestrator.snapshot();
        let optimistic = self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .filter(|(ts, _)| ts.elapsed() < OPTIMISTIC_PROFILE_GUARD_WINDOW);
        if let Some((_, opt_profile)) = optimistic {
            snap.profile = opt_profile;
        } else if snap.negotiated.is_some()
            && let Some(neg) = self
                .synced_negotiated_profile
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            snap.profile.preferred_codec = neg.selected_codec;
            snap.profile.chroma = neg.chroma;
            snap.profile.color_depth = neg.color_depth;
            snap.profile.target_fps = neg.target_fps;
            snap.profile.audio_enabled = neg.audio_enabled;
        }
        if snap.phase == SessionPhase::Closed
            && let Some((failed_gen, reason)) = self
                .remote_failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            && *failed_gen == snap.generation
        {
            snap.phase = SessionPhase::Failed;
            snap.last_error = Some(reason.clone());
        }
        snap
    }

    /// 判断当前会话是否仍持有运行中的主解码线程。
    pub async fn is_decoder_running(&self) -> bool {
        let guard = self.active_pipelines.lock().await;
        guard.as_ref().is_some_and(|pipelines| {
            pipelines
                .decoder_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        })
    }

    /// 记录用户主动发起的乐观 `StreamProfile` 更新，防止异步发送与远端回包窗口期内被 240ms 快照轮询覆盖。
    pub fn remember_profile(&self, profile: StreamProfile) {
        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), profile.clone()));
        self.audio_enabled.store(
            profile.audio_enabled && self.enable_audio_playback,
            Ordering::Relaxed,
        );
        self.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile = profile;
    }

    /// 当异步 `update_profile_hot` 下发失败时立即撤销乐观保护锁。
    pub fn clear_optimistic_profile(&self) {
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 读取当前活跃传输连接引用。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
