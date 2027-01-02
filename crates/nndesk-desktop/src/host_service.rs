//! 被控端实时宿主运行服务（`HostRuntimeService`）：接受入站 Iroh 连接、驱动 `HostSessionOrchestrator`
//! 握手鉴权、委派单会话媒体与四平面任务泵、在存在活跃远控连接期间自动开启 `SleepInhibitPort` 防休眠，
//! 并在单会话断开/顶替或整机退出时按统一 `ShutdownDeadline` 自动回收。
//!
//! @author kongweiguang

#[path = "host_service_controllers.rs"]
mod controllers;
#[path = "host_headless_display.rs"]
pub mod headless_display;
#[path = "host_service_media.rs"]
mod media_bootstrap;

pub(crate) use media_bootstrap::{
    StartedHostMedia, build_still_refinement_link_probe, prepare_host_media_encoder,
    spawn_prepared_host_media_runner, start_host_media_runner_with_meta,
};

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU32},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    PersistentTerminalPort, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, InputInjector, ScreenCapturer},
        system::{ClipboardPort, HostPowerControlPort, SleepInhibitPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_infrastructure::{HostServiceConfigPatch, create_host_power_control};
use nndesk_media::{
    CaptureFactory, FrameBufferPool, InputInjectorFactory, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{IrohPeerTransport, IrohTransportEndpoint, VideoDisplayBackpressureHub};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    host_bulk::{DownloadDirResolver, DropTargetDirResolver},
    host_pumps::{RunningHostSession, spawn_session_pumps},
    shared_peer::{SharedPeerTransport, format_media_start_failure},
};

pub(super) const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 当策略允许但被控端未检测到可用 GPU 硬件编码器时返回给远端控制端的诚实拒绝提示。
pub(crate) const NO_HARDWARE_ENCODER_ACK_REASON: &str =
    "被控端未检测到可用 GPU 硬件编码器，当前使用 OpenH264 软件编码";

/// 统一裁决当前会话或热重配的有效硬件编码器偏好。
///
/// 设计原因与约束：
/// - `HostRuntimeDeps::production_with_power_control` 仍保留原始配置偏好 `prefer_hardware_encoder: true`，
///   不在构造期写死 `false`，以免启动期软回退永久锁死后续重测恢复；
/// - 仅当配置偏好开启且策略门控放行时，再进一步校验平台与实时护盾快照是否具备硬件编码器
///   （`Active { hw_encoder: true, .. }`），杜绝 Linux 或仅硬解环境把 OpenH264 误走硬编失败路径并弹出虚假降级提示；
/// - 保留 `has_encoder_override` 通路（仍受 `policy_allowed` 约束），让跨平台合成注入测试可覆盖真实降级与回滚。
pub fn resolve_effective_hardware_encoder_preference(
    configured_prefer_hw: bool,
    policy_allowed: bool,
    platform_supported: bool,
    guard_state: &nndesk_media::HardwareCodecGuardState,
    has_encoder_override: bool,
) -> bool {
    configured_prefer_hw
        && policy_allowed
        && (has_encoder_override
            || (platform_supported
                && matches!(
                    guard_state,
                    nndesk_media::HardwareCodecGuardState::Active {
                        hw_encoder: true,
                        ..
                    }
                )))
}

/// 基于当前进程实时策略与护盾快照解析指定请求值的有效硬编偏好。
///
/// 约束：每次调用都重新采样最新快照而非缓存启动期结果，确保重测恢复为 `Active { hw_encoder: true, .. }`
/// 后新会话与热重配能自动恢复硬编偏好。
pub(crate) fn resolve_runtime_hardware_encoder_preference(
    requested_prefer_hw: bool,
    has_encoder_override: bool,
) -> bool {
    resolve_effective_hardware_encoder_preference(
        requested_prefer_hw,
        nndesk_media::is_hardware_codec_allowed(),
        nndesk_media::platform_supports_hardware_codecs(),
        &nndesk_media::current_guard_state_snapshot(),
        has_encoder_override,
    )
}

/// 将已解析的有效硬编偏好写入运行时依赖副本，并确保带 `encoder_override` 时绝不进入真实 VRAM 零拷贝路径。
#[doc(hidden)]
pub fn deps_with_effective_hardware_encoder(
    deps: &HostRuntimeDeps,
    effective_hw: bool,
) -> HostRuntimeDeps {
    let mut effective_deps = deps.clone();
    effective_deps.prefer_hardware_encoder = effective_hw;
    effective_deps.prefer_vram_zero_copy =
        effective_deps.prefer_vram_zero_copy && effective_hw && deps.encoder_override.is_none();
    effective_deps
}

/// 采样最新护盾快照并构造与有效硬编偏好一致的运行时依赖副本。
pub(crate) fn apply_effective_hardware_encoder_deps(
    deps: &HostRuntimeDeps,
    requested_prefer_hw: bool,
) -> (HostRuntimeDeps, bool) {
    let effective_hw = resolve_runtime_hardware_encoder_preference(
        requested_prefer_hw,
        deps.encoder_override.is_some(),
    );
    (
        deps_with_effective_hardware_encoder(deps, effective_hw),
        effective_hw,
    )
}

/// 允许测试注入自定义屏幕采集器工厂，生产环境默认使用真实 DXGI 屏幕采集。
pub type CapturerBuilder =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;
/// 允许测试注入观测型输入注入器以避免污染开发者桌面真实键鼠，生产默认使用 `InputInjectorFactory`。
pub type InjectorBuilder =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;
/// 入站连接进入 `HostSessionOrchestrator` 鉴权握手前的可选异步预检钩子（如按需刷新同账号免密白名单）。
pub type PreHandshakeHook =
    Arc<dyn Fn(EndpointIdentity) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
/// 远程一键提权移交 `NNDeskHostService` 前采集最新全量宿主配置（含无人值守密钥、账号会话、同账号控制与局域网发现）的异步构造器。
pub type ServiceAdoptPatchBuilder =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = HostServiceConfigPatch> + Send>> + Send + Sync>;

/// 被控端宿主运行服务依赖装配参数。
#[derive(Clone)]
pub struct HostRuntimeDeps {
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub terminal_port: Option<Arc<dyn PersistentTerminalPort>>,
    pub sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    pub displays: Vec<DisplayInfo>,
    pub download_dir: PathBuf,
    pub download_dir_resolver: DownloadDirResolver,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub use_paired_capture_and_input: bool,
    pub capturer_builder: CapturerBuilder,
    pub injector_builder: InjectorBuilder,
    pub on_sessions_changed: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 可选编码器候选构造覆盖（仅测试/诊断注入使用，生产必须为 `None`）。
    pub encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
}

impl HostRuntimeDeps {
    /// 构造默认生产环境被控端依赖（全平台统一工厂：Windows VRAM 零拷贝 / macOS SCK+VT / Linux Wayland Portal 联合会话与 X11）。
    pub fn production(
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        file_transfer: Arc<FileTransferService>,
        clipboard: Option<Arc<dyn ClipboardPort>>,
        displays: Vec<DisplayInfo>,
        download_dir: PathBuf,
    ) -> Self {
        Self::production_with_power_control(
            endpoint,
            orchestrator,
            file_transfer,
            clipboard,
            displays,
            download_dir,
            create_host_power_control(),
        )
    }

    /// 与 `production` 相同，但复用调用方已装配的唯一 `HostPowerControlPort`：
    /// 避免再次构造 `SystemControlAdapter::system()` 把全局 `Ctrl+Alt+P` 紧急退出回调
    /// 改绑到随后被丢弃的临时适配器实例。
    pub fn production_with_power_control(
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        file_transfer: Arc<FileTransferService>,
        clipboard: Option<Arc<dyn ClipboardPort>>,
        displays: Vec<DisplayInfo>,
        download_dir: PathBuf,
        system_control: Arc<dyn HostPowerControlPort>,
    ) -> Self {
        let dir_for_resolver = download_dir.clone();
        Self {
            endpoint,
            orchestrator,
            file_transfer,
            clipboard,
            system_control,
            audio_endpoint: None,
            terminal_port: None,
            sleep_inhibitor: None,
            displays,
            download_dir,
            download_dir_resolver: Arc::new(move || dir_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(any(windows, target_os = "macos")),
            enable_audio_capture: true,
            use_paired_capture_and_input: true,
            capturer_builder: Arc::new(|display_id, pool| {
                CaptureFactory::create(Some(display_id), pool).map(|(_, cap)| cap)
            }),
            injector_builder: Arc::new(InputInjectorFactory::create),
            on_sessions_changed: None,
            encoder_override: None,
        }
    }
}

/// 后台运行中的被控端监听与多会话媒体服务。
pub struct HostRuntimeService {
    pub(super) deps: HostRuntimeDeps,
    video_backpressure_hub: Arc<VideoDisplayBackpressureHub>,
    pub(super) headless_display: headless_display::HeadlessDisplayCoordinator,
    pub(super) cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    pub(super) active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    /// 桌面视频会话媒体拆建互斥门：串行化旧桌面会话回收（含采集线程 join 与 DXGI 释放）
    /// 与新桌面会话建泵插入，不阻塞免视频轻量工具会话。
    pub(super) desktop_media_gate: Arc<AsyncMutex<()>>,
    /// 已通过入站接纳但仍处于握手/媒体首帧验证启动阶段的处理任务。
    /// 停机时必须先等待/中止这些任务，防止它们在被控服务关闭后把会话重新插入活跃表。
    pub(super) accepted_tasks: StdMutex<Vec<JoinHandle<()>>>,
    /// 已派发的会话异步回收任务句柄；停机时与 `accepted_tasks` 一并有界收敛，对齐独立宿主 `headless_host_sessions.rs`。
    pub(super) reclaim_tasks: StdMutex<Vec<JoinHandle<()>>>,
    pub(super) starting_peers: StdMutex<HashMap<SessionId, Arc<IrohPeerTransport>>>,
    pub(super) disconnecting_ids: StdMutex<HashSet<SessionId>>,
    pub(super) pre_handshake_hook: StdMutex<Option<PreHandshakeHook>>,
    pub(super) config_root: StdMutex<Option<PathBuf>>,
    pub(super) viewport_fit:
        StdMutex<Option<Arc<nndesk_infrastructure::HostViewportFitController>>>,
    pub(super) drop_target_resolver: StdMutex<Option<DropTargetDirResolver>>,
    pub(super) system_clipboard: StdMutex<Option<Arc<nndesk_infrastructure::SystemClipboardPort>>>,
    pub(super) preferred_virtual_mic: Arc<StdRwLock<Option<String>>>,
    /// 运行期共享的自建私有中继码率上限（kbps），供内嵌宿主会话 ABR 每拍热读。
    pub(super) custom_relay_cap_bitrate_kbps: Arc<AtomicU32>,
    pub(super) elevation_in_progress: Arc<AtomicBool>,
    pub(super) window_cmd_tx:
        StdMutex<Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>>,
    pub(super) service_adopt_patch_builder: StdMutex<Option<ServiceAdoptPatchBuilder>>,
}

/// 在所有被控端/桌面组合根首次使用系统安全控制前安装共享 `WinSendInputWorker` 执行器。
/// 同一进程内重复调用幂等；若已安装不同执行器则明确提出冲突错误而不静默替换。
#[cfg(windows)]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    let worker = nndesk_media::shared_win_sendinput_worker();
    nndesk_infrastructure::install_global_physical_input_executor(worker).map_err(AppError::from)
}

#[cfg(not(windows))]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    Ok(())
}

impl HostRuntimeService {
    /// 在指定 Tokio 运行时上启动 Iroh 入站监听循环，探测真实音频/虚拟麦能力并自动接管与回收每个通过鉴权的远控会话。
    pub fn start(runtime: &tokio::runtime::Handle, deps: HostRuntimeDeps) -> Arc<Self> {
        if let Err(err) = ensure_physical_input_executor_installed() {
            tracing::warn!("初始化物理输入锁执行器失败：{err}");
        }
        if deps.enable_audio_capture || deps.audio_endpoint.is_some() {
            let mut caps = deps.orchestrator.platform_capabilities();
            caps.supports_mic_passthrough |= has_paired_virtual_mic_endpoint();
            caps.supports_voice_intercom |= has_audio_playback_endpoint();
            deps.orchestrator.set_platform_capabilities(caps);
        }

        let cancel = CancellationToken::new();
        let active_sessions = Arc::new(AsyncMutex::new(HashMap::new()));
        let service = Arc::new(Self {
            deps,
            video_backpressure_hub: VideoDisplayBackpressureHub::new(),
            headless_display: headless_display::HeadlessDisplayCoordinator::new(),
            cancel,
            accept_task: AsyncMutex::new(None),
            active_sessions,
            desktop_media_gate: Arc::new(AsyncMutex::new(())),
            accepted_tasks: StdMutex::new(Vec::new()),
            reclaim_tasks: StdMutex::new(Vec::new()),
            starting_peers: StdMutex::new(HashMap::new()),
            disconnecting_ids: StdMutex::new(HashSet::new()),
            pre_handshake_hook: StdMutex::new(None),
            config_root: StdMutex::new(None),
            viewport_fit: StdMutex::new(None),
            drop_target_resolver: StdMutex::new(None),
            system_clipboard: StdMutex::new(None),
            preferred_virtual_mic: Arc::new(StdRwLock::new(None)),
            custom_relay_cap_bitrate_kbps: Arc::new(AtomicU32::new(
                nndesk_application::ports::storage::DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            )),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
        });

        let svc_weak = Arc::downgrade(&service);
        let endpoint_for_loop = Arc::clone(&service.deps.endpoint);
        let cancel_for_loop = service.cancel.clone();
        let handle = runtime.spawn(async move {
            HostRuntimeService::run_accept_loop(svc_weak, endpoint_for_loop, cancel_for_loop).await;
        });
        if let Ok(mut guard) = service.accept_task.try_lock() {
            *guard = Some(handle);
        }
        service
    }

    /// 构造仅占位、不启动入站监听循环的静默 `HostRuntimeService`（当本机被控职责已委派给 Windows 系统服务时使用，杜绝双监听分裂）。
    pub fn start_inactive(deps: HostRuntimeDeps) -> Arc<Self> {
        if let Err(err) = ensure_physical_input_executor_installed() {
            tracing::warn!("初始化物理输入锁执行器失败：{err}");
        }
        Arc::new(Self {
            deps,
            video_backpressure_hub: VideoDisplayBackpressureHub::new(),
            headless_display: headless_display::HeadlessDisplayCoordinator::new(),
            cancel: CancellationToken::new(),
            accept_task: AsyncMutex::new(None),
            active_sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            desktop_media_gate: Arc::new(AsyncMutex::new(())),
            accepted_tasks: StdMutex::new(Vec::new()),
            reclaim_tasks: StdMutex::new(Vec::new()),
            starting_peers: StdMutex::new(HashMap::new()),
            disconnecting_ids: StdMutex::new(HashSet::new()),
            pre_handshake_hook: StdMutex::new(None),
            config_root: StdMutex::new(None),
            viewport_fit: StdMutex::new(None),
            drop_target_resolver: StdMutex::new(None),
            system_clipboard: StdMutex::new(None),
            preferred_virtual_mic: Arc::new(StdRwLock::new(None)),
            custom_relay_cap_bitrate_kbps: Arc::new(AtomicU32::new(
                nndesk_application::ports::storage::DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            )),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
        })
    }

    /// 持续接受 Iroh 入站 `nndesk/1` 连接；仅持 `Weak<Self>` 避免 `accept_task -> Arc<Self> -> accept_task` 强引用环。
    async fn run_accept_loop(
        weak_self: std::sync::Weak<Self>,
        endpoint: Arc<IrohTransportEndpoint>,
        cancel: CancellationToken,
    ) {
        loop {
            let peer = tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = endpoint.accept_peer() => match accepted {
                    Ok(peer) => Arc::new(peer),
                    Err(err) => {
                        if cancel.is_cancelled() || endpoint.is_closed() {
                            break;
                        }
                        warn!("被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let Some(svc) = weak_self.upgrade() else {
                break;
            };
            let svc_for_task = Arc::clone(&svc);
            let task = tokio::spawn(async move {
                svc_for_task.handle_accepted_peer(peer).await;
            });
            let mut tasks = svc.accepted_tasks.lock().unwrap_or_else(|p| p.into_inner());
            tasks.retain(|handle| !handle.is_finished());
            tasks.push(task);
        }
    }

    /// 对单条已建立的 Iroh 连接执行应用层握手、鉴权、协商，并在成功后拉起受管媒体与四平面任务。
    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        let maybe_hook = self
            .pre_handshake_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = maybe_hook {
            hook(peer.remote_endpoint_id()).await;
        }

        let handshake_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let mut record = match self
            .deps
            .orchestrator
            .handle_incoming_peer(shared, Utc::now(), handshake_deadline)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                debug!("入站连接未通过握手或鉴权：{err}");
                return;
            }
        };
        struct StartingPeerMapGuard<'a> {
            map: &'a StdMutex<HashMap<SessionId, Arc<IrohPeerTransport>>>,
            session_id: SessionId,
            armed: bool,
        }
        impl Drop for StartingPeerMapGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.map
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&self.session_id);
                }
            }
        }
        self.starting_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(record.session_id, Arc::clone(&peer));
        let mut starting_peer_guard = StartingPeerMapGuard {
            map: &self.starting_peers,
            session_id: record.session_id,
            armed: true,
        };

        let is_video_session = record.is_desktop_video_session();
        // 仅桌面视频会话全程持有 desktop_media_gate，确保旧会话 DXGI 句柄完全释放后再启新采集器；
        // 免视频轻量工具连接不触碰此门，绝不被慢速媒体拆建阻塞。
        let _desktop_media_guard = if is_video_session {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&record.session_id);
                    return;
                }
                guard = self.desktop_media_gate.lock() => Some(guard),
            }
        } else {
            None
        };

        if is_video_session {
            self.reap_stale_sessions().await;
        } else if record.owns_interactive_slot() {
            // 交互式单应用接管桌面会话时仅在确有陈旧桌面会话待回收时借用互斥门。
            let has_stale_desktop = {
                let live_ids: HashSet<SessionId> = self
                    .deps
                    .orchestrator
                    .active_sessions()
                    .into_iter()
                    .map(|r| r.session_id)
                    .collect();
                let guard = self.active_sessions.lock().await;
                guard.iter().any(|(sid, sess)| {
                    sess.is_desktop_video_session()
                        && (!live_ids.contains(sid) || sess.is_cancelled())
                })
            };
            if has_stale_desktop {
                let _gate = tokio::select! {
                    _ = self.cancel.cancelled() => {
                        self.starting_peers
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&record.session_id);
                        return;
                    }
                    guard = self.desktop_media_gate.lock() => guard,
                };
                self.reap_stale_sessions().await;
            }
        }

        info!(
            session_id = %record.session_id,
            peer = %record.peer_endpoint.short_label(),
            video_free = !record.owns_interactive_slot(),
            codec = ?record.negotiated.selected_codec,
            "被控端入站会话握手完成，启动受管管线"
        );

        let pump_hooks = self.snapshot_pump_hooks();
        if is_video_session {
            peer.set_video_backpressure_hub(Arc::clone(&self.video_backpressure_hub));
        }
        // 对桌面视频会话，在建立 DXGI 采集前提前启用防休眠并主动发送亮屏唤醒脉冲，
        // 避免显示器处于熄屏低功耗态时首帧 DuplicateOutput 直接返回 0x80070005。
        if is_video_session && self.deps.sleep_inhibitor.is_some() {
            let existing_desktop = self
                .active_sessions
                .lock()
                .await
                .values()
                .filter(|s| !s.is_video_free())
                .count();
            self.sync_sleep_inhibition(existing_desktop.saturating_add(1));
            let _ = tokio::task::spawn_blocking(nndesk_media::wake_windows_display).await;
        }

        // 保留原始 `prefer_hardware_encoder` 与 `prefer_vram_zero_copy` 传入会话控制上下文；
        // 当前实时能力门控在 `spawn_session_pumps` 启动边界与每次热操作中动态裁决，避免首次无硬编永久锁死后续重测恢复。
        let mut session_deps = self.deps.clone();
        let prepare_result = if is_video_session {
            self.prepare_headless_display_after_auth(&mut record, &mut session_deps, peer.as_ref())
                .await
        } else {
            Ok(())
        };
        let started = match prepare_result {
            Ok(()) => {
                spawn_session_pumps(
                    &session_deps,
                    &self.cancel,
                    record.clone(),
                    Arc::clone(&peer),
                    pump_hooks,
                )
                .await
            }
            Err(err) => Err(err),
        };
        match started {
            Ok(running) => {
                let sid = running.session_id();
                let is_video_free = running.is_video_free();
                let reclaim_notify = running.reclaim_token();
                // 写入 active_sessions 前复核 orchestrator 仍保有该会话；若建泵期间已被更新会话顶替，
                // 在仍持 desktop_media_gate 的状态下立即关闭回收，严防僵尸登记与 DXGI 句柄泄漏。
                let orchestrator_sessions = self.deps.orchestrator.active_sessions();
                if !orchestrator_sessions
                    .iter()
                    .any(|rec| rec.session_id == sid)
                {
                    let same_peer_still_active = orchestrator_sessions.iter().any(|rec| {
                        rec.is_desktop_video_session() && rec.peer_endpoint == record.peer_endpoint
                    });
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&sid);
                    if is_video_session {
                        let desktop_count = self
                            .active_sessions
                            .lock()
                            .await
                            .values()
                            .filter(|s| !s.is_video_free())
                            .count();
                        self.sync_sleep_inhibition(desktop_count);
                        self.release_headless_display_for_session(sid);
                    }
                    let deadline = ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT);
                    if same_peer_still_active {
                        running.shutdown_for_reconnect(deadline).await;
                    } else {
                        running.shutdown(deadline).await;
                    }
                    debug!(%sid, "建泵期间会话已被顶替，已直接关闭回收而不写入活跃表");
                    return;
                }
                // 闭合 `spawn_session_pumps` 首次发包与插入活跃表之间的能力更新窗口，仍由同一串行发布任务发送。
                let (previous, desktop_count, catchup_notify) = {
                    let mut guard = self.active_sessions.lock().await;
                    let current_bits = nndesk_protocol::encode_host_video_capability_bits(
                        &self.deps.orchestrator.host_capabilities(),
                    );
                    let notify = running.video_caps_notify_if_stale(current_bits);
                    let prev = guard.insert(sid, running);
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&sid);
                    starting_peer_guard.armed = false;
                    let count = guard.values().filter(|s| !s.is_video_free()).count();
                    (prev, count, notify)
                };
                if let Some(notify) = catchup_notify {
                    notify.notify_one();
                }
                self.sync_sleep_inhibition(desktop_count);
                if !is_video_free {
                    self.notify_sessions_changed();
                }
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let svc_weak = Arc::downgrade(&self);
                let host_cancel = self.cancel.clone();
                let reclaim_task = tokio::spawn(async move {
                    tokio::select! {
                        _ = host_cancel.cancelled() => return,
                        _ = reclaim_notify.cancelled() => {}
                    }
                    if let Some(svc_reap) = svc_weak.upgrade() {
                        svc_reap.reclaim_session(sid).await;
                    }
                });
                let mut reclaim_tasks =
                    self.reclaim_tasks.lock().unwrap_or_else(|p| p.into_inner());
                reclaim_tasks.retain(|handle| !handle.is_finished());
                reclaim_tasks.push(reclaim_task);
            }
            Err(err) => {
                self.starting_peers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&record.session_id);
                self.release_headless_display_for_session(record.session_id);
                if is_video_session {
                    let desktop_count = self
                        .active_sessions
                        .lock()
                        .await
                        .values()
                        .filter(|s| !s.is_video_free())
                        .count();
                    self.sync_sleep_inhibition(desktop_count);
                }
                let readable_reason = format_media_start_failure(&err);
                warn!(session_id = %record.session_id, "启动被控端会话媒体管线失败：{err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.send_control(&ControlMessage::SessionClosing {
                        reason: readable_reason.clone(),
                    }),
                )
                .await;
                let _ = self
                    .deps
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        &readable_reason,
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
            }
        }
    }

    /// 宿主编码能力矩阵变更后通知全部活跃桌面视频会话的串行发布任务重通告 `PeerCapabilitiesExt`。
    ///
    /// 优先无阻塞 `try_lock` 采集唤醒句柄并立即释放会话表锁；
    /// 若锁竞争，则借用传入运行时句柄（或当前 Tokio 运行时）异步采集句柄后再唤醒，绝不在持锁期间等待网络 I/O。
    #[doc(hidden)]
    pub fn broadcast_peer_capabilities_ext(&self, runtime: Option<&tokio::runtime::Handle>) {
        let current_handle = tokio::runtime::Handle::try_current().ok();
        let handle = runtime.or(current_handle.as_ref());
        if let Ok(guard) = self.active_sessions.try_lock() {
            let notifies: Vec<_> = guard
                .values()
                .filter_map(RunningHostSession::video_caps_notify)
                .collect();
            drop(guard);
            for notify in notifies {
                notify.notify_one();
            }
            return;
        }
        if let Some(rt) = handle {
            let sessions = Arc::clone(&self.active_sessions);
            rt.spawn(async move {
                let notifies: Vec<_> = {
                    let guard = sessions.lock().await;
                    guard
                        .values()
                        .filter_map(RunningHostSession::video_caps_notify)
                        .collect()
                };
                for notify in notifies {
                    notify.notify_one();
                }
            });
        }
    }

    /// 摘除并有界关闭单个已退出入站会话的 `HostMediaRunner` 与全部后台任务（并发幂等），返回是否实际移除。
    ///
    /// 锁序约束：`desktop_media_gate -> active_sessions -> starting_peers`；仅桌面视频会话获取互斥门，
    /// 保证释放采集线程（join）完成前新桌面会话无法调用 `DuplicateOutput`，且不阻塞免视频工具连接。
    pub(super) async fn reclaim_session(&self, session_id: SessionId) -> bool {
        let is_desktop_video = {
            let guard = self.active_sessions.lock().await;
            guard
                .get(&session_id)
                .is_some_and(RunningHostSession::is_desktop_video_session)
        };
        let _desktop_media_guard = if is_desktop_video {
            Some(self.desktop_media_gate.lock().await)
        } else {
            None
        };
        let (removed, desktop_count) = {
            let mut guard = self.active_sessions.lock().await;
            self.starting_peers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session_id);
            let r = guard.remove(&session_id);
            let count = guard.values().filter(|s| !s.is_video_free()).count();
            (r, count)
        };
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.sync_sleep_inhibition(desktop_count);
        self.release_headless_display_for_session(session_id);
        if let Some(session) = removed {
            let was_video_free = session.is_video_free();
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
            let _ = self
                .deps
                .orchestrator
                .disconnect_session(
                    session_id,
                    "session exited",
                    ShutdownDeadline::from_timeout(Duration::from_secs(1)),
                )
                .await;
            debug!(%session_id, "已自动回收退出或被顶替的被控端会话资源");
            if !was_video_free {
                self.notify_sessions_changed();
            }
            true
        } else {
            false
        }
    }

    /// 按统一绝对截止时间关闭入站监听、释放防休眠、回收全部会话与虚拟显示器及默认麦克风。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.cancel.cancel();
        if let Some(handle) = self.accept_task.lock().await.take() {
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
        // 先等待已接纳但仍在启动（含首帧验证）的连接任务收束，再摘除活跃会话；
        // 否则服务会带着空活跃表提前返回，启动完成后的 RunningHostSession 与输入释放将被遗留。
        let accepted_tasks: Vec<JoinHandle<()>> = self
            .accepted_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for mut task in accepted_tasks {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                task.abort();
                let _ = task.await;
                continue;
            }
            if tokio::time::timeout(remaining, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        let reclaim_tasks: Vec<JoinHandle<()>> = self
            .reclaim_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for mut task in reclaim_tasks {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                task.abort();
                let _ = task.await;
                continue;
            }
            if tokio::time::timeout(remaining, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        // 按与 reclaim_session / handle_accepted_peer 相同的锁序等待在途桌面媒体回收完成，
        // 避免 shutdown() 在旧会话刚被摘除但 DXGI 采集线程尚未 join 时提前返回。
        let gate_remaining = deadline.remaining();
        let _desktop_media_guard = if gate_remaining.is_zero() {
            None
        } else {
            tokio::time::timeout(gate_remaining, self.desktop_media_gate.lock())
                .await
                .ok()
        };
        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            self.starting_peers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.headless_display.clear_all();
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }
        if let Some(ref audio_ep) = self.deps.audio_endpoint {
            let _ = audio_ep.restore_original_default_mic();
        }
        let orch_res = self.deps.orchestrator.shutdown_all(deadline).await;
        let security_res = self.deps.system_control.reconcile_security_resources();
        orch_res.and(security_res)
    }
}

impl Drop for HostRuntimeService {
    fn drop(&mut self) {
        // 同步非阻塞地取消监听并中止全部后台任务与活跃会话（严禁调用 block_on / block_in_place），
        // 避免未显式调用 shutdown() 时泄漏线程或阻塞 current_thread 运行时析构。
        self.cancel.cancel();
        if let Ok(mut accept_guard) = self.accept_task.try_lock()
            && let Some(handle) = accept_guard.take()
        {
            handle.abort();
        }
        {
            let mut tasks = self
                .accepted_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        {
            let mut reclaim_tasks = self.reclaim_tasks.lock().unwrap_or_else(|p| p.into_inner());
            for handle in reclaim_tasks.drain(..) {
                handle.abort();
            }
        }
        self.starting_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        if let Ok(mut sessions_guard) = self.active_sessions.try_lock() {
            for (_, session) in sessions_guard.drain() {
                session.cancel_and_abort_for_drop();
            }
        }
    }
}
