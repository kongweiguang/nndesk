//! 被控端实时宿主运行服务（`HostRuntimeService`）：接受入站 Iroh 连接、驱动 `HostSessionOrchestrator`
//! 握手鉴权、委派单会话媒体与四平面任务泵、在存在活跃远控连接期间自动开启 `SleepInhibitPort` 防休眠，
//! 并在单会话断开/顶替或整机退出时按统一 `ShutdownDeadline` 自动回收。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    PersistentTerminalPort, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, EncoderConfig, H264ProfileHint, InputInjector, ScreenCapturer},
        system::{ClipboardPort, HostPowerControlPort, SleepInhibitPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{SessionId, VideoCodecKind};
use nndesk_infrastructure::create_host_power_control;
use nndesk_media::{
    CaptureFactory, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    InputInjectorFactory, has_audio_playback_endpoint, probe_virtual_mic_render_device,
};
use nndesk_transport::{IrohPeerTransport, IrohTransportEndpoint};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    host_bulk::DownloadDirResolver,
    host_pumps::{RunningHostSession, spawn_session_pumps},
    shared_peer::{SharedPeerTransport, format_media_start_failure},
};

const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 允许测试注入自定义屏幕采集器工厂，生产环境默认使用真实 DXGI 屏幕采集。
pub type CapturerBuilder =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;
/// 允许测试注入观测型输入注入器以避免污染开发者桌面真实键鼠，生产默认使用 `InputInjectorFactory`。
pub type InjectorBuilder =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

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
        let dir_for_resolver = download_dir.clone();
        Self {
            endpoint,
            orchestrator,
            file_transfer,
            clipboard,
            system_control: create_host_power_control(),
            audio_endpoint: None,
            terminal_port: None,
            sleep_inhibitor: None,
            displays,
            download_dir,
            download_dir_resolver: Arc::new(move || dir_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(windows),
            enable_audio_capture: true,
            use_paired_capture_and_input: true,
            capturer_builder: Arc::new(|display_id, pool| {
                CaptureFactory::create(Some(display_id), pool).map(|(_, cap)| cap)
            }),
            injector_builder: Arc::new(InputInjectorFactory::create),
        }
    }
}

/// 在后台阻塞线程拉起被控端采集与编码运行器（可选同步配对构造 Linux Wayland Portal 联合输入注入器）。
pub(crate) async fn start_host_media_runner_with_optional_injector(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<(HostMediaRunner, Option<Box<dyn InputInjector>>), AppError> {
    let prefer_hw = deps.prefer_hardware_encoder;
    #[cfg(windows)]
    let prefer_vram = deps.prefer_vram_zero_copy;
    let use_paired = pair_injector && deps.use_paired_capture_and_input;
    let capturer_builder = Arc::clone(&deps.capturer_builder);
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        if prefer_vram && prefer_hw {
            if nndesk_media::is_native_nvenc_dll_available() {
                match nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_profile_hint,
                ) {
                    Ok(native_encoder) => {
                        match HostMediaRunner::spawn_native_nvenc_zero_copy(
                            native_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "被控端已启用原生 NVIDIA NVENC 显存零拷贝采集硬编管线"
                                );
                                return Ok((runner, None));
                            }
                            Err(err) => {
                                warn!(
                                    "原生 NVENC 显存零拷贝管线启动失败，透明回退 MF 硬件 MFT 零拷贝路径：{err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "原生 NVENC 编码器初始化失败，透明回退 MF 硬件 MFT 零拷贝路径：{err}"
                        );
                    }
                }
            }

            match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                codec,
                enc_cfg.clone(),
                h264_profile_hint,
            ) {
                Ok(hw_encoder) => {
                    match HostMediaRunner::spawn_vram_zero_copy(
                        hw_encoder,
                        media_config.clone(),
                        pool.clone(),
                    ) {
                        Ok(runner) => {
                            info!(
                                ?codec,
                                width = enc_cfg.width,
                                height = enc_cfg.height,
                                fps = enc_cfg.target_fps,
                                "被控端已启用 Windows MF 硬件 MFT 显存零拷贝采集硬编管线"
                            );
                            return Ok((runner, None));
                        }
                        Err(err) => {
                            warn!(
                                "MF 硬件 MFT 零拷贝管线启动失败，透明回退标准采集编码路径：{err}"
                            );
                        }
                    }
                }
                Err(err) => {
                    warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂路径：{err}");
                }
            }
        }

        let (capturer, paired_injector) = if use_paired {
            let paired = CaptureFactory::create_host_capture_and_input(
                Some(media_config.initial_display_id),
                pool.clone(),
            )?;
            (paired.capturer, Some(paired.injector))
        } else {
            let cap = (capturer_builder)(media_config.initial_display_id, pool.clone())?;
            (cap, None)
        };
        let (_, mut encoder) = EncoderFactory::create(codec, enc_cfg, prefer_hw)?;
        encoder.set_h264_profile_hint(h264_profile_hint);
        let runner = HostMediaRunner::spawn(capturer, encoder, media_config, Some(pool))?;
        Ok((runner, paired_injector))
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动被控端媒体管线任务异常终止：{err}")))?
}

/// 仅启动采集与编码运行器（用于热切编码标准或启动从属副屏编码器时不重复重建输入注入器）。
pub(crate) async fn start_host_media_runner(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
    let (runner, _) = start_host_media_runner_with_optional_injector(
        deps,
        codec,
        enc_cfg,
        h264_profile_hint,
        media_config,
        pool,
        false,
    )
    .await?;
    Ok(runner)
}

/// 后台运行中的被控端监听与多会话媒体服务。
pub struct HostRuntimeService {
    deps: HostRuntimeDeps,
    cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
}

impl HostRuntimeService {
    /// 在指定 Tokio 运行时上启动 Iroh 入站监听循环，探测真实音频/虚拟麦能力并自动接管与回收每个通过鉴权的远控会话。
    pub fn start(runtime: &tokio::runtime::Handle, deps: HostRuntimeDeps) -> Arc<Self> {
        if deps.enable_audio_capture || deps.audio_endpoint.is_some() {
            let mut caps = deps.orchestrator.platform_capabilities();
            caps.supports_mic_passthrough =
                probe_virtual_mic_render_device().is_some() || has_audio_playback_endpoint();
            deps.orchestrator.set_platform_capabilities(caps);
        }

        let cancel = CancellationToken::new();
        let active_sessions = Arc::new(AsyncMutex::new(HashMap::new()));
        let service = Arc::new(Self {
            deps,
            cancel,
            accept_task: AsyncMutex::new(None),
            active_sessions,
        });

        let svc_for_loop = Arc::clone(&service);
        let handle = runtime.spawn(async move {
            svc_for_loop.run_accept_loop().await;
        });
        if let Ok(mut guard) = service.accept_task.try_lock() {
            *guard = Some(handle);
        }
        service
    }

    /// 返回当前仍持有活跃媒体管线与后台泵的入站会话数量。
    pub async fn active_session_count(&self) -> usize {
        self.active_sessions.lock().await.len()
    }

    /// 依据当前活跃远控连接数自动开启或释放 `SleepInhibitPort`（防系统休眠与屏幕息屏）。
    fn sync_sleep_inhibition(&self, active_count: usize) {
        let Some(ref inhibitor) = self.deps.sleep_inhibitor else {
            return;
        };
        let want_inhibit = active_count > 0;
        if inhibitor.is_inhibited() == want_inhibit {
            return;
        }
        let reason = if want_inhibit {
            "nnDesk 活跃远控连接期间保持系统唤醒与屏幕点亮"
        } else {
            "nnDesk 全部远控会话已结束，恢复系统正常休眠策略"
        };
        if let Err(err) = inhibitor.set_inhibited(want_inhibit, reason) {
            warn!(want_inhibit, "同步被控端防休眠抑制状态失败：{err}");
        }
    }

    /// 持续接受 Iroh 入站 `nndesk/1` 连接，并在独立任务内执行鉴权与会话媒体泵。
    async fn run_accept_loop(self: Arc<Self>) {
        loop {
            let peer = tokio::select! {
                _ = self.cancel.cancelled() => break,
                accepted = self.deps.endpoint.accept_peer() => match accepted {
                    Ok(peer) => Arc::new(peer),
                    Err(err) => {
                        if self.cancel.is_cancelled() || self.deps.endpoint.is_closed() {
                            break;
                        }
                        warn!("被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let svc = Arc::clone(&self);
            tokio::spawn(async move {
                svc.handle_accepted_peer(peer).await;
            });
        }
    }

    /// 对单条已建立的 Iroh 连接执行应用层握手、鉴权、协商，并在成功后拉起受管媒体与四平面任务。
    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        self.reap_stale_sessions().await;

        let handshake_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let record = match self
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

        self.reap_stale_sessions().await;

        info!(
            session_id = %record.session_id,
            peer = %record.peer_endpoint.short_label(),
            video_free = record.peer_capabilities.supported_codecs.is_empty(),
            codec = ?record.negotiated.selected_codec,
            "被控端入站会话握手完成，启动受管管线"
        );

        match spawn_session_pumps(&self.deps, &self.cancel, record.clone(), Arc::clone(&peer)).await
        {
            Ok(running) => {
                let sid = running.session_id();
                let session_cancel = running.cancel_token();
                let (previous, count) = {
                    let mut guard = self.active_sessions.lock().await;
                    let prev = guard.insert(sid, running);
                    (prev, guard.len())
                };
                self.sync_sleep_inhibition(count);
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let svc_reap = Arc::clone(&self);
                tokio::spawn(async move {
                    session_cancel.cancelled().await;
                    svc_reap.reclaim_session(sid).await;
                });
            }
            Err(err) => {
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

    /// 摘除并有界关闭单个已退出入站会话的 `HostMediaRunner` 与全部后台任务（并发幂等）。
    async fn reclaim_session(&self, session_id: SessionId) {
        let (removed, count) = {
            let mut guard = self.active_sessions.lock().await;
            let r = guard.remove(&session_id);
            (r, guard.len())
        };
        self.sync_sleep_inhibition(count);
        if let Some(session) = removed {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
            debug!(%session_id, "已自动回收退出或被顶替的被控端会话资源");
        }
    }

    /// 清理已不在编排器活跃表或已触发取消令牌的历史会话句柄。
    async fn reap_stale_sessions(&self) {
        let orchestrator_ids: HashSet<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|rec| rec.session_id)
            .collect();
        let (stale, count): (Vec<RunningHostSession>, usize) = {
            let mut guard = self.active_sessions.lock().await;
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !orchestrator_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            let drained = stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect();
            (drained, guard.len())
        };
        self.sync_sleep_inhibition(count);
        for session in stale {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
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
        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }
        if let Some(ref audio_ep) = self.deps.audio_endpoint {
            let _ = audio_ep.restore_original_default_mic();
        }
        self.deps.orchestrator.shutdown_all(deadline).await
    }
}
