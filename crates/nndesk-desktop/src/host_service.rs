//! 被控端实时宿主运行服务（`HostRuntimeService`）：接受入站 Iroh 连接、驱动 `HostSessionOrchestrator`
//! 握手鉴权、委派单会话媒体与四平面任务泵、在存在活跃远控连接期间自动开启 `SleepInhibitPort` 防休眠，
//! 并在单会话断开/顶替或整机退出时按统一 `ShutdownDeadline` 自动回收。
//!
//! @author kongweiguang

#[path = "host_service_accept.rs"]
mod accept;
#[path = "host_service_controllers.rs"]
mod controllers;
#[path = "host_service_disconnect.rs"]
mod disconnect;
#[path = "host_headless_display.rs"]
pub mod headless_display;
#[path = "host_service_media.rs"]
mod media_bootstrap;
#[path = "host_service_media_standard.rs"]
mod media_standard;

pub(crate) use media_bootstrap::{
    build_still_refinement_link_probe, prepare_host_media_encoder,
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

use nndesk_media::{
    CaptureFactory, FrameBufferPool, InputInjectorFactory, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_net::{IrohPeerTransport, IrohTransportEndpoint, VideoDisplayBackpressureHub};
use nndesk_platform::{HostServiceConfigPatch, create_host_power_control};
use nndesk_proto::{EndpointIdentity, SessionId};
use nndesk_session_core::{
    AppError, AudioEndpointPort, FileTransferService, HostSessionOrchestrator,
    PersistentTerminalPort, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, InputInjector, ScreenCapturer},
        system::{ClipboardPort, HostPowerControlPort, SleepInhibitPort},
    },
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    host_bulk::{DownloadDirResolver, DropTargetDirResolver},
    host_pumps::RunningHostSession,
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
    pub(super) viewport_fit: StdMutex<Option<Arc<nndesk_platform::HostViewportFitController>>>,
    pub(super) drop_target_resolver: StdMutex<Option<DropTargetDirResolver>>,
    pub(super) system_clipboard: StdMutex<Option<Arc<nndesk_platform::SystemClipboardPort>>>,
    pub(super) preferred_virtual_mic: Arc<StdRwLock<Option<String>>>,
    /// 运行期共享的自建私有中继码率上限（kbps），供内嵌宿主会话 ABR 每拍热读。
    pub(super) custom_relay_cap_bitrate_kbps: Arc<AtomicU32>,
    pub(super) elevation_in_progress: Arc<AtomicBool>,
    pub(super) window_cmd_tx:
        StdMutex<Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>>,
    pub(super) service_adopt_patch_builder: StdMutex<Option<ServiceAdoptPatchBuilder>>,
    /// 标记 `shutdown()` 是否已执行完收尾恢复；`Drop` 兜底据此避免重复或遗漏紧急资源复原（P3-2）。
    shutdown_completed: AtomicBool,
}

/// 在所有被控端/桌面组合根首次使用系统安全控制前安装共享 `WinSendInputWorker` 执行器。
/// 同一进程内重复调用幂等；若已安装不同执行器则明确提出冲突错误而不静默替换。
#[cfg(windows)]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    let worker = nndesk_media::shared_win_sendinput_worker();
    nndesk_platform::install_global_physical_input_executor(worker).map_err(AppError::from)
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
                nndesk_session_core::ports::storage::DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            )),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
            shutdown_completed: AtomicBool::new(false),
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
                nndesk_session_core::ports::storage::DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            )),
            elevation_in_progress: Arc::new(AtomicBool::new(false)),
            window_cmd_tx: StdMutex::new(None),
            service_adopt_patch_builder: StdMutex::new(None),
            shutdown_completed: AtomicBool::new(false),
        })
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
                continue;
            }
            if tokio::time::timeout(remaining, &mut task).await.is_err() {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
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
                continue;
            }
            if tokio::time::timeout(remaining, &mut task).await.is_err() {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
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
        self.shutdown_completed
            .store(true, std::sync::atomic::Ordering::Release);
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
        self.emergency_restore_on_drop();
    }
}
