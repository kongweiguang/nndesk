//! 主控端实时会话运行时（`LiveViewerSession`）：驱动 `ViewerSessionOrchestrator` 建链与重连、
//! 托管 `viewer_pumps` 解码与四平面任务、维护光标/末帧/实际分辨率状态并支持有界关闭回收。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, CursorShapeUpdate, DisplayModeDescriptor,
    FileTransferService, InstalledAppDescriptor, ShutdownDeadline, StreamNegotiation,
    SystemControlKind, ViewerConnectRequest, ViewerSessionOrchestrator, ViewerSessionSnapshot,
    ports::{
        media::{DecodedFrame, VirtualDisplaySpec},
        system::ClipboardPort,
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    DeviceId, QuickLaunchApp, SessionGeneration, SessionId, SessionPhase, StreamProfile,
};
use nndesk_media::{AtomicLatestFrameSlot, AudioCapturerFactory, ViewerMediaRunner};
use nndesk_protocol::DatagramPacket;
use nndesk_ui::{MacKeyMapping, SystemControlAck};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::viewer_pumps::start_viewer_pipelines;

/// 单会话待消费 `SystemControlAck` 队列上限，避免极端异常场景下内存无限增长。
const MAX_PENDING_CONTROL_ACKS: usize = 64;

/// 主控端远端静音状态追踪器：记录最近一次经远端权威 `SystemControlAck` 确认的静音态，
/// 以及有序在途请求队列；当某次静音/取消静音请求被远端拒绝或发送失败时，精确恢复到上次已确认态。
#[derive(Debug, Default)]
struct HostMuteTracker {
    confirmed: bool,
    pending: VecDeque<bool>,
}

/// 读取当前生效跨平台 macOS 修饰键映射的回调类型。
pub type MacKeyMappingReader = Arc<dyn Fn() -> MacKeyMapping + Send + Sync>;

/// 主控端活跃会话内部运行任务与解码线程集合。
pub(crate) struct ActiveViewerPipelines {
    pub(crate) cancel: CancellationToken,
    pub(crate) decoder_runner: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(crate) tasks: Vec<JoinHandle<()>>,
}

impl ActiveViewerPipelines {
    /// 按共享截止时间停止全部接收任务与解码 OS 线程。
    async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        let runner = self
            .decoder_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}

/// 单个主控端远程桌面窗口绑定的实时会话运行时。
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
    pub(crate) clipboard_sync: AtomicBool,
    pub(crate) host_muted: AtomicBool,
    host_mute_tracker: Mutex<HostMuteTracker>,
    pub(crate) mic_passthrough: AtomicBool,
    mic_requested: AtomicBool,
    mic_task: Mutex<Option<JoinHandle<()>>>,
    mic_cancel: Mutex<Option<CancellationToken>>,
    pub(crate) lock_on_disconnect: Arc<AtomicBool>,
    pub(crate) uac_warning: AtomicBool,
    pub(crate) actual_width: AtomicU32,
    pub(crate) actual_height: AtomicU32,
    pub(crate) remote_failure: Mutex<Option<(SessionGeneration, String)>>,
    pub(crate) latest_cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    pending_cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    system_control_acks: Mutex<VecDeque<SystemControlAck>>,
    synced_negotiated_profile: Mutex<Option<StreamNegotiation>>,
    display_modes: Mutex<HashMap<u16, Vec<DisplayModeDescriptor>>>,
    installed_apps: Mutex<Vec<InstalledAppDescriptor>>,
    installed_apps_waiters: Mutex<Vec<oneshot::Sender<Vec<InstalledAppDescriptor>>>>,
    launch_app_on_connect: Mutex<Option<QuickLaunchApp>>,
    preferred_display_id: Mutex<Option<u16>>,
    fallback_auth_method: Mutex<Option<AuthMethod>>,
    local_display_spec: Mutex<Option<VirtualDisplaySpec>>,
    mac_key_mapping_reader: Mutex<Option<MacKeyMappingReader>>,
    pub(crate) latest_slot: Mutex<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
    ui_wakeup: Arc<Notify>,
    last_rendered_image: Mutex<Option<Arc<gpui_pre::RenderImage>>>,
    last_rendered_frame: Mutex<Option<DecodedFrame>>,
    lifecycle_lock: AsyncMutex<()>,
    active_pipelines: AsyncMutex<Option<ActiveViewerPipelines>>,
}

/// 创建 `LiveViewerSession` 所需的结构化初始化参数，避免过多位置参数造成调用歧义。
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
            clipboard_sync: AtomicBool::new(clipboard_sync),
            host_muted: AtomicBool::new(false),
            host_mute_tracker: Mutex::new(HostMuteTracker::default()),
            mic_passthrough: AtomicBool::new(false),
            mic_requested: AtomicBool::new(false),
            mic_task: Mutex::new(None),
            mic_cancel: Mutex::new(None),
            lock_on_disconnect: Arc::new(AtomicBool::new(false)),
            uac_warning: AtomicBool::new(false),
            actual_width: AtomicU32::new(0),
            actual_height: AtomicU32::new(0),
            remote_failure: Mutex::new(None),
            latest_cursor_shape: Mutex::new(None),
            pending_cursor_shape: Mutex::new(None),
            system_control_acks: Mutex::new(VecDeque::new()),
            synced_negotiated_profile: Mutex::new(None),
            display_modes: Mutex::new(HashMap::new()),
            installed_apps: Mutex::new(Vec::new()),
            installed_apps_waiters: Mutex::new(Vec::new()),
            launch_app_on_connect: Mutex::new(None),
            preferred_display_id: Mutex::new(None),
            fallback_auth_method: Mutex::new(None),
            local_display_spec: Mutex::new(None),
            mac_key_mapping_reader: Mutex::new(None),
            latest_slot: Mutex::new(Arc::new(AtomicLatestFrameSlot::new())),
            ui_wakeup: Arc::new(Notify::new()),
            last_rendered_image: Mutex::new(None),
            last_rendered_frame: Mutex::new(None),
            lifecycle_lock: AsyncMutex::new(()),
            active_pipelines: AsyncMutex::new(None),
        }))
    }

    /// 读取当前会话的硬件解码器偏好（支持运行期通过控制中心热切换）。
    pub fn prefer_hardware_decoder(&self) -> bool {
        self.prefer_hardware_decoder.load(Ordering::Relaxed)
    }

    /// 更新当前会话的硬件解码器偏好，供后续热协商或重建解码器立即生效。
    pub fn set_prefer_hardware_decoder(&self, enabled: bool) {
        self.prefer_hardware_decoder
            .store(enabled, Ordering::Relaxed);
    }

    /// 配置“断开会话后自动锁屏”原子开关，使原生关闭按钮 `×` 与菜单退出行为完全一致。
    pub fn set_lock_on_disconnect(&self, enabled: bool) {
        self.lock_on_disconnect.store(enabled, Ordering::Release);
    }

    /// 读取当前“断开会话后自动锁屏”开关状态。
    pub fn lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.load(Ordering::Acquire)
    }

    /// 原子消费一次“断开会话后自动锁屏”标志，防止主动退出与窗口销毁双路径重复下发锁屏指令。
    pub fn take_lock_on_disconnect(&self) -> bool {
        self.lock_on_disconnect.swap(false, Ordering::AcqRel)
    }

    /// 设置控制端远端音频播放音量（安全夹紧至 `0.0..=1.0` 并原子更新供音频泵实时读取）。
    pub fn set_audio_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.audio_volume
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// 读取当前控制端远端音频播放音量（`0.0..=1.0`）。
    pub fn audio_volume(&self) -> f32 {
        f32::from_bits(self.audio_volume.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// 记录用户是否已请求开启本地麦克风透传，供收到 `SystemControlAck::MicPassthrough` 时决定启停采集流。
    pub(crate) fn set_mic_requested(&self, requested: bool) {
        self.mic_requested.store(requested, Ordering::Release);
    }

    /// 查询当前是否处于期待开启本地麦克风透传的状态。
    pub(crate) fn is_mic_requested(&self) -> bool {
        self.mic_requested.load(Ordering::Acquire)
    }

    /// 在被控端确认开启麦克风透传后启动本机麦克风采集与 Plane 1 `MicAudio` 推送任务；
    /// 若本机麦克风打开失败，则主动通知被控端关闭并向 UI 推送可读失败回执，绝不伪造开启态。
    pub(crate) async fn confirm_and_start_mic_capture(self: &Arc<Self>, detail: Option<String>) {
        self.stop_mic_capture_stream();
        let Some(transport) = self.active_transport() else {
            self.mic_requested.store(false, Ordering::Release);
            self.push_system_control_ack(SystemControlAck {
                action: SystemControlKind::MicPassthrough,
                accepted: false,
                detail: Some("当前会话未连接，无法开启麦克风透传".to_owned()),
            });
            return;
        };

        let open_res =
            tokio::task::spawn_blocking(AudioCapturerFactory::create_microphone_input).await;
        let mut capturer = match open_res {
            Ok(Ok(cap)) => cap,
            Ok(Err(err)) => {
                self.mic_requested.store(false, Ordering::Release);
                self.mic_passthrough.store(false, Ordering::Relaxed);
                self.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::MicPassthrough,
                    accepted: false,
                    detail: Some(format!("打开本机麦克风失败：{err}")),
                });
                let _ = transport
                    .send_control(&ControlMessage::SetMicPassthrough { enabled: false })
                    .await;
                return;
            }
            Err(err) => {
                self.mic_requested.store(false, Ordering::Release);
                self.mic_passthrough.store(false, Ordering::Relaxed);
                self.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::MicPassthrough,
                    accepted: false,
                    detail: Some(format!("初始化本机麦克风线程异常：{err}")),
                });
                let _ = transport
                    .send_control(&ControlMessage::SetMicPassthrough { enabled: false })
                    .await;
                return;
            }
        };
        // 若在阻塞打开麦克风期间用户已关闭开关或会话已断开，立刻释放采集器避免启动僵尸音频流。
        if !self.is_mic_requested() || self.active_transport().is_none() {
            drop(capturer);
            self.mic_passthrough.store(false, Ordering::Relaxed);
            return;
        }

        let cancel = CancellationToken::new();
        let (frame_tx, mut frame_rx) = mpsc::channel(8);
        let cap_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            while !cap_cancel.is_cancelled() {
                match capturer.capture_next(20) {
                    Ok(Some(frame)) => {
                        if let Err(mpsc::error::TrySendError::Closed(_)) = frame_tx.try_send(frame)
                        {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!("本机麦克风采集循环异常终止：{err}");
                        break;
                    }
                }
            }
        });

        let send_cancel = cancel.clone();
        let session_weak = Arc::downgrade(self);
        let send_task = self.runtime.spawn(async move {
            let mut failure_detail: Option<String> = None;
            loop {
                let frame = tokio::select! {
                    _ = send_cancel.cancelled() => break,
                    maybe = frame_rx.recv() => match maybe {
                        Some(frame) => frame,
                        None => {
                            if !send_cancel.is_cancelled() {
                                failure_detail = Some("本机麦克风采集流意外中断".to_owned());
                            }
                            break;
                        }
                    }
                };
                if let Err(err) = transport
                    .send_datagram(&DatagramPacket::MicAudio {
                        seq: frame.seq,
                        timestamp_us: frame.timestamp_us,
                        channels: frame.channels,
                        frame_ms: frame.frame_ms,
                        payload: frame.payload,
                    })
                    .await
                {
                    warn!("发送麦克风 Datagram 失败，停止麦克风透传：{err}");
                    send_cancel.cancel();
                    failure_detail = Some(format!("麦克风音频发送中断：{err}"));
                    break;
                }
            }
            send_cancel.cancel();
            if let Some(session) = session_weak.upgrade() {
                session.mic_passthrough.store(false, Ordering::Relaxed);
                if let Some(detail) = failure_detail {
                    session.mic_requested.store(false, Ordering::Release);
                    session.push_system_control_ack(SystemControlAck {
                        action: SystemControlKind::MicPassthrough,
                        accepted: false,
                        detail: Some(detail),
                    });
                }
            }
        });

        *self.mic_cancel.lock().unwrap_or_else(|p| p.into_inner()) = Some(cancel);
        *self.mic_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(send_task);
        self.mic_passthrough.store(true, Ordering::Relaxed);
        self.push_system_control_ack(SystemControlAck {
            action: SystemControlKind::MicPassthrough,
            accepted: true,
            detail,
        });
    }

    /// 立即停止并回收本机麦克风采集与发送任务，确保关闭开关或断开会话时零后台音频占用。
    pub fn stop_mic_capture_stream(&self) {
        if let Some(cancel) = self
            .mic_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            cancel.cancel();
        }
        if let Some(handle) = self
            .mic_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            handle.abort();
        }
        self.mic_passthrough.store(false, Ordering::Relaxed);
    }

    /// 用被控端真实返回的 `StreamNegotiation` 同步本地 `profile` 参数，确保 4:4:4/HDR/编码器/帧率降级后 UI 如实展示。
    pub fn sync_profile_from_negotiated(&self, negotiated: &StreamNegotiation) {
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

    /// 写入被控端返回的指定显示器可选分辨率档位缓存。
    pub fn update_display_modes(&self, display_id: u16, modes: Vec<DisplayModeDescriptor>) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, modes);
    }

    /// 读取已缓存的指定远端显示器可选分辨率与刷新率列表。
    pub fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()
            .unwrap_or_default()
    }

    /// 更新被控端返回的已安装桌面应用缓存，并唤醒所有正在等待的异步查询调用方。
    pub fn update_installed_apps(&self, apps: Vec<InstalledAppDescriptor>) {
        *self
            .installed_apps
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = apps.clone();
        let waiters: Vec<_> = self
            .installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for tx in waiters {
            let _ = tx.send(apps.clone());
        }
    }

    /// 读取最近一次缓存的远端已安装桌面应用列表。
    pub fn cached_installed_apps(&self) -> Vec<InstalledAppDescriptor> {
        self.installed_apps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 注册一次等待下一条 `ControlMessage::InstalledAppsList` 到达的单次通知接收端。
    pub fn register_installed_apps_waiter(&self) -> oneshot::Receiver<Vec<InstalledAppDescriptor>> {
        let (tx, rx) = oneshot::channel();
        self.installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(tx);
        rx
    }

    /// 配置会话鉴权并进入推流后自动向被控端派发的快速启动应用（消费一次后自动清空）。
    pub fn set_launch_app_on_connect(&self, app: Option<QuickLaunchApp>) {
        *self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = app;
    }

    /// 配置建链成功后自动切换的目标远端显示器 ID（对应 `SessionLaunchRequest.preferred_display_id`）。
    pub fn set_preferred_display_id(&self, display_id: Option<u16>) {
        *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_id;
    }

    /// 配置 6 位纯数字凭据在首选鉴权方式被拒绝时的备选鉴权方式（例如回退 `UnattendedPassword`）。
    pub fn set_fallback_auth_method(&self, method: Option<AuthMethod>) {
        *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = method;
    }

    /// 注入本机主屏物理分辨率与刷新率，供超级屏「匹配本机分辨率」真实读取。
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

    /// 记录远端下发的光标形状增量并标记待推送给 GPUI 0ms 硬件光标叠加层，同时立即唤醒渲染泵。
    pub fn record_cursor_shape(&self, shape: CursorShapeUpdate) {
        *self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape.clone());
        *self
            .pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape);
        self.ui_wakeup.notify_one();
    }

    /// 消费一次尚未推入 GPUI 渲染层的最新光标形状更新（避免每 16ms 重复上传 GPU 纹理）。
    pub fn take_pending_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 将被控端返回的真实 `SystemControlAck` 写入有界 FIFO 队列，并立即唤醒渲染泵更新状态。
    pub fn push_system_control_ack(&self, ack: SystemControlAck) {
        let mut guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.len() >= MAX_PENDING_CONTROL_ACKS {
            guard.pop_front();
        }
        guard.push_back(ack);
        drop(guard);
        self.ui_wakeup.notify_one();
    }

    /// 原子排空自上次轮询以来收到的全部 `SystemControlAck` 回执。
    pub fn drain_system_control_acks(&self) -> Vec<SystemControlAck> {
        let mut guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.drain(..).collect()
    }

    /// 检查当前是否存在尚未被 UI 消费的 `SystemControlAck` 回执（供 16ms 窗口泵及时唤醒刷新）。
    pub fn has_pending_system_control_acks(&self) -> bool {
        !self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }

    /// 返回当前会话稳定领域主键，供组合根注册表精确索引与摘除。
    pub fn session_id(&self) -> SessionId {
        self.orchestrator.snapshot().session_id
    }

    /// 返回关联的设备簿主键（若通过设备簿发起）。
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// 返回关联的应用层文件传输服务句柄。
    pub fn file_transfer(&self) -> &Arc<FileTransferService> {
        &self.file_transfer
    }

    /// 返回当前是否已由主控端本地静音远端音频播放。
    pub fn is_host_muted(&self) -> bool {
        self.host_muted.load(Ordering::Relaxed)
    }

    /// 登记一次新的远端静音/取消静音在途请求，并同步乐观更新本地展示态，待权威回执到达后定稿或回滚。
    pub(crate) fn begin_host_mute_request(&self, muted: bool) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.pending.push_back(muted);
        self.host_muted.store(muted, Ordering::Relaxed);
    }

    /// 应用远端 `MuteHostAudio` 权威回执：接受时推进已确认状态，拒绝时按上次已确认状态回滚（避免取消静音失败被误写为 `false`）。
    pub fn apply_host_mute_ack(&self, accepted: bool) -> bool {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let requested = tracker.pending.pop_front();
        if accepted {
            tracker.confirmed =
                requested.unwrap_or_else(|| self.host_muted.load(Ordering::Relaxed));
        }
        let effective = tracker.pending.back().copied().unwrap_or(tracker.confirmed);
        self.host_muted.store(effective, Ordering::Relaxed);
        effective
    }

    /// 建链/重连或断开时重置远端静音状态与在途请求队列，避免跨代次会话残留旧状态。
    pub(crate) fn reset_host_mute_state(&self) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.confirmed = false;
        tracker.pending.clear();
        self.host_muted.store(false, Ordering::Relaxed);
    }

    /// 返回被控端是否触发 UAC / 安全桌面访问拒绝提示（供会话窗顶部告警条消费）。
    pub fn uac_warning(&self) -> bool {
        self.uac_warning.load(Ordering::Relaxed)
    }

    /// 读取远端最近下发的光标形状增量快照（供画布或诊断查询）。
    pub fn latest_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 返回当前只读会话快照；若存在已协商降级参数则同步覆盖展示档位，若远端异常关闭则投影为 `Failed`。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let mut snap = self.orchestrator.snapshot();
        if snap.negotiated.is_some()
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

    /// 判断当前会话是否仍持有运行中的 `ViewerMediaRunner` 解码线程，供资源回收测试核验。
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

    /// 绑定新的解码输出最新帧槽，并将事件唤醒回调接入 `ui_wakeup`，实现解码落槽瞬间零轮询触发 GPUI 渲染。
    pub(crate) fn bind_latest_slot(&self, slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>) {
        let wakeup = Arc::clone(&self.ui_wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup.notify_one();
        })));
        *self.latest_slot.lock().unwrap_or_else(|p| p.into_inner()) = slot;
        self.ui_wakeup.notify_one();
    }

    /// 返回事件驱动 UI 渲染泵等待句柄（新帧落槽、光标变更或控制回执到达时即时唤醒）。
    pub fn ui_wakeup(&self) -> Arc<Notify> {
        Arc::clone(&self.ui_wakeup)
    }

    /// 零拷贝拉取最新一帧已解码 BGRA 画面供 GPUI 渲染所有权接管（不做每帧 33 MiB 整帧 clone）。
    pub fn take_latest_decoded_frame_for_render(&self) -> Option<DecodedFrame> {
        let slot = self
            .latest_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let frame = slot.take_latest()?;
        if frame.width > 0 && frame.height > 0 {
            self.actual_width.store(frame.width, Ordering::Relaxed);
            self.actual_height.store(frame.height, Ordering::Relaxed);
        }
        Some(frame)
    }

    /// 记录最近一次由画布零拷贝构造的 `Arc<RenderImage>` 句柄（仅 8 字节原子引用计数，按需截屏时才读像素）。
    pub fn record_rendered_image(&self, image: Arc<gpui_pre::RenderImage>) {
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(image);
    }

    /// 非阻塞拉取最新一帧已解码 BGRA 画面并缓存末帧副本（供无窗口测试或旧调用路径使用）。
    pub fn take_latest_decoded_frame(&self) -> Option<DecodedFrame> {
        let frame = self.take_latest_decoded_frame_for_render()?;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(frame.clone());
        Some(frame)
    }

    /// 返回最近一帧画面快照（用于控制中心“截屏”功能导出真实 PNG）：
    /// 优先从画布共享的 `Arc<RenderImage>` 按需读取像素，避免渲染热路径每帧整帧克隆。
    pub fn last_frame_snapshot(&self) -> Option<DecodedFrame> {
        let rendered_image = self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(image) = rendered_image
            && let Some(bytes) = image.as_bytes(0)
        {
            let sz = image.size(0);
            let width = u32::try_from(sz.width.0).unwrap_or(0);
            let height = u32::try_from(sz.height.0).unwrap_or(0);
            if width > 0 && height > 0 {
                return Some(DecodedFrame {
                    frame_seq: 0,
                    capture_timestamp_us: 0,
                    decode_time_us: 0,
                    width,
                    height,
                    stride: width.saturating_mul(4),
                    pixel_format: nndesk_application::ports::media::PixelFormat::Bgra8,
                    data: bytes.to_vec(),
                });
            }
        }
        self.last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 执行真实 Iroh QUIC 建链、鉴权（含 6 位数字无人值守密码自动协商回退）、流协商、目标屏切换并启动解码与接收泵。
    ///
    /// 设计约束：受 `lifecycle_lock` 严格串行化，防止并发 connect/reconnect/disconnect 交错泄漏解码线程。
    pub async fn connect_and_start(
        self: &Arc<Self>,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        let snapshot = self
            .connect_or_reconnect_with_fallback(false, "", deadline)
            .await?;
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        self.start_media_and_rx_loops(&snapshot).await?;
        let final_snapshot = self.apply_preferred_display_if_needed(snapshot).await;
        self.dispatch_pending_launch_app().await;
        Ok(final_snapshot)
    }

    /// 断开旧管线后以新代次重新建链并恢复解码与遥测采样，同时清空跨代次显示器模式与系统控制回执缓存。
    pub async fn reconnect_and_restart(
        self: &Arc<Self>,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        self.stop_active_pipelines(deadline).await;
        self.clear_generation_caches();
        let snapshot = self
            .connect_or_reconnect_with_fallback(true, reason, deadline)
            .await?;
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        self.start_media_and_rx_loops(&snapshot).await?;
        Ok(self.apply_preferred_display_if_needed(snapshot).await)
    }

    /// 清空旧代次残留的显示器分辨率档位缓存与未消费 `SystemControlAck` 队列，避免重连后串入过期数据。
    pub fn clear_generation_caches(&self) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// 若本次会话携带“建链后立即启动的快速启动应用”，则在进入推流态后立即经 Plane 0 派发 `LaunchRemoteApp`。
    async fn dispatch_pending_launch_app(&self) {
        let app = self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let Some(app) = app else {
            return;
        };
        let Some(transport) = self.active_transport() else {
            return;
        };
        if let Err(err) = transport
            .send_control(&ControlMessage::LaunchRemoteApp {
                name: app.name,
                executable_path: app.executable_path,
                args: app.args,
            })
            .await
        {
            warn!("建链后派发快速启动应用指令失败：{err}");
        }
    }

    /// 执行建链或重连：当 6 位纯数字凭据按 `TemporaryPin` 鉴权被拒且配置了备选方式时，
    /// 自动回退为 `UnattendedPassword` 重试一次，并在成功后记忆生效方式供后续重连复用。
    async fn connect_or_reconnect_with_fallback(
        &self,
        is_reconnect: bool,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let fallback_method = *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let first = if is_reconnect {
            self.orchestrator
                .reconnect(reason, req.clone(), deadline)
                .await
        } else {
            self.orchestrator.connect(req.clone(), deadline).await
        };

        match first {
            Ok(snapshot) => Ok(snapshot),
            Err(AppError::AuthFailed(first_err)) => {
                let Some(alt_method) = fallback_method.filter(|m| *m != req.auth_method) else {
                    return Err(AppError::AuthFailed(first_err));
                };
                if deadline.is_expired() {
                    return Err(AppError::AuthFailed(first_err));
                }
                let mut retry_req = req;
                retry_req.auth_method = alt_method;
                match self.orchestrator.connect(retry_req, deadline).await {
                    Ok(snapshot) => {
                        self.request
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .auth_method = alt_method;
                        *self
                            .fallback_auth_method
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = None;
                        Ok(snapshot)
                    }
                    Err(AppError::AuthFailed(second_err))
                        if second_err.contains("未启用所选鉴权方式") =>
                    {
                        Err(AppError::AuthFailed(first_err))
                    }
                    Err(err) => Err(err),
                }
            }
            Err(other) => Err(other),
        }
    }

    /// 若启动请求指定了 `preferred_display_id` 且与初始协商显示器不同，立即下发切屏指令并刷新快照。
    async fn apply_preferred_display_if_needed(
        &self,
        snapshot: ViewerSessionSnapshot,
    ) -> ViewerSessionSnapshot {
        let preferred = *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(target_id) = preferred else {
            return snapshot;
        };
        let needs_switch = snapshot.active_display_id != Some(target_id)
            && (snapshot.displays.is_empty()
                || snapshot.displays.iter().any(|d| d.id == target_id));
        if !needs_switch {
            return snapshot;
        }
        match self.orchestrator.switch_display(target_id).await {
            Ok(()) => self.orchestrator.snapshot(),
            Err(err) => {
                warn!(
                    preferred_display_id = target_id,
                    "建链后切换预设目标显示器失败：{err}"
                );
                snapshot
            }
        }
    }

    /// 按统一绝对截止时间停止解码线程、收发循环、释放末帧缓冲并优雅关闭底层 Iroh 传输连接。
    pub async fn disconnect_and_stop(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.clear_remote_failure();
        self.stop_active_pipelines(deadline).await;
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.orchestrator.disconnect(reason, deadline).await
    }

    /// 清除历史远端异常断开错误与 UAC 安全桌面告警标记。
    fn clear_remote_failure(&self) {
        *self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.uac_warning.store(false, Ordering::Relaxed);
    }

    /// 启动并注册当前活跃解码线程与异步接收泵。
    async fn start_media_and_rx_loops(
        self: &Arc<Self>,
        snapshot: &ViewerSessionSnapshot,
    ) -> Result<(), AppError> {
        self.stop_active_pipelines(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;
        let pipelines = start_viewer_pipelines(self, snapshot).await?;
        let mut guard = self.active_pipelines.lock().await;
        *guard = Some(pipelines);
        Ok(())
    }

    /// 停止并回收当前活跃解码线程、麦克风采集任务与异步接收泵。
    async fn stop_active_pipelines(&self, deadline: ShutdownDeadline) {
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        let active = self.active_pipelines.lock().await.take();
        if let Some(pipelines) = active {
            pipelines.shutdown(deadline).await;
        }
    }

    /// 更新缓存的 `StreamProfile`、音频热开关与剪贴板同步开关（用户主动切档时清空旧协商覆写等待新回包）。
    pub fn remember_profile(&self, profile: StreamProfile) {
        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.audio_enabled.store(
            profile.audio_enabled && self.enable_audio_playback,
            Ordering::Relaxed,
        );
        self.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        let mut guard = self.request.lock().unwrap_or_else(|p| p.into_inner());
        guard.profile = profile;
    }

    /// 读取当前活跃传输连接，供命令桥接执行扩展控制或 Plane 3 批量上传。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.orchestrator.active_transport()
    }
}
