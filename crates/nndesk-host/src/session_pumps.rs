//! 无头被控端单会话四平面任务泵（Windows VRAM 零拷贝编码管线、视频发送、光标同步、控制消息、
//! 双向剪贴板、Datagram 输入、Plane 3 批量通道、ABR 与会话中可热开关的系统音频采集）。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, FileTransferService, HostSessionOrchestrator,
    HostSessionRecord, ShutdownDeadline, StreamNegotiation,
    ports::{
        media::{
            AudioFrame, AudioPlayer, CursorInfo, DisplayInfo, EncodedFrame, EncoderConfig,
            InputInjector, ScreenCapturer,
        },
        system::HostPowerControlPort,
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::{
    AudioCapturerFactory, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    STREAM_AUDIO_SAMPLE_RATE, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{
    AbrConfig, AbrController, AbrSample, IrohPeerTransport, initial_bitrate_for_path,
};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;
#[cfg(windows)]
use tracing::{info, warn};

use crate::{
    bulk_handler::spawn_bulk_rx_task,
    session_control::{
        ControlRxArgs, SessionControlState, restore_system_control_bounded,
        spawn_clipboard_tx_task, spawn_control_rx_task,
    },
    shared_peer::now_unix_us,
};

/// 允许测试注入观测型屏幕采集器工厂，生产环境默认使用真实 `CaptureFactory`。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂以避免污染宿主机真实键鼠，生产默认使用 `InputInjectorFactory`。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub default_profile: StreamProfile,
    pub displays: Vec<DisplayInfo>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub download_dir: PathBuf,
    pub allow_file_transfer: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub capturer_factory: CapturerFactoryFn,
    pub injector_factory: InjectorFactoryFn,
}

/// 单个正在推流的被控端入站会话运行句柄，负责按统一截止时间回收媒体线程、修饰键、系统安全锁与后台协程。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    system_control: Arc<dyn HostPowerControlPort>,
    control_state: Arc<SessionControlState>,
    mic_passthrough_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回该会话的领域 `SessionId`。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 克隆该会话的取消令牌，供外层无头宿主服务监听控制流结束并立即回收资源。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 判断该会话是否已进入退出/取消状态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 按 `ShutdownDeadline` 优雅停止媒体编码线程、停用反向麦克风播放、按脏标记精准恢复系统控制并回收后台协程。
    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        self.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        *self
            .mic_player
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if self.granted_mode == AccessMode::FullControl {
            {
                let mut inj = self
                    .injector
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = inj.release_all_modifiers();
            }
            restore_system_control_bounded(
                self.system_control.clone(),
                Arc::clone(&self.control_state),
            )
            .await;
        }
        let runner = self
            .media_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// 根据宿主机基础 `StreamProfile` 与本次握手真实协商出的 `StreamNegotiation`，合成会话初始有效配置。
/// 保证码率区间完整包络协商初始码率，帧率/编码/色度/音频开关与握手结果严格一致。
pub fn build_negotiated_stream_profile(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> StreamProfile {
    let mut profile = base.clone();
    profile.preferred_codec = negotiated.selected_codec;
    profile.chroma = negotiated.chroma;
    profile.color_depth = negotiated.color_depth;
    profile.target_fps = negotiated.target_fps.clamp(1, 240);
    profile.audio_enabled = negotiated.audio_enabled;
    let init_kbps = negotiated.initial_bitrate_kbps.max(256);
    profile.min_bitrate_kbps = base.min_bitrate_kbps.min(init_kbps).max(256);
    profile.max_bitrate_kbps = base
        .max_bitrate_kbps
        .max(init_kbps)
        .max(profile.min_bitrate_kbps);
    profile
}

/// 使用协商后的真实 `StreamProfile` 与初始码率构造 `AbrController`，取代写死的 `balanced()` 默认值。
pub fn build_negotiated_abr_controller(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> AbrController {
    let negotiated_profile = build_negotiated_stream_profile(base, negotiated);
    let mut cfg = AbrConfig::from_profile(&negotiated_profile);
    cfg.initial_bitrate_kbps = negotiated
        .initial_bitrate_kbps
        .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
    AbrController::new(cfg)
}

/// 在后台阻塞线程拉起无头被控端媒体运行器：
/// Windows 生产路径按 `Native NVENC VRAM 零拷贝 → MF Hardware MFT VRAM 零拷贝 → 标准采集/编码工厂`
/// 三级透明回退，同时按对端能力透传 `H264ProfileHint` 保证跨平台 OpenH264 软解兼容。
pub(crate) async fn start_host_media_runner(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<HostMediaRunner, AppError> {
    let prefer_hw = deps.prefer_hardware_encoder;
    #[cfg(windows)]
    let prefer_vram = deps.prefer_vram_zero_copy;
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);

    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        if prefer_vram && prefer_hw {
            if nndesk_media::is_native_nvenc_dll_available() {
                match nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_hint,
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
                                    ?h264_hint,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "无头被控端已启用原生 NVIDIA NVENC 显存零拷贝编码管线"
                                );
                                return Ok(runner);
                            }
                            Err(err) => {
                                warn!(
                                    "原生 NVENC 显存零拷贝管线启动失败，回退 MF 硬件零拷贝：{err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!("原生 NVENC 初始化失败，回退 MF 硬件零拷贝：{err}");
                    }
                }
            }

            match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                codec,
                enc_cfg.clone(),
                h264_hint,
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
                                ?h264_hint,
                                width = enc_cfg.width,
                                height = enc_cfg.height,
                                fps = enc_cfg.target_fps,
                                "无头被控端已启用 Windows MF 硬件 MFT 显存零拷贝编码管线"
                            );
                            return Ok(runner);
                        }
                        Err(err) => {
                            warn!("MF 硬件 MFT 零拷贝管线启动失败，回退标准采集编码路径：{err}");
                        }
                    }
                }
                Err(err) => {
                    warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂路径：{err}");
                }
            }
        }

        let capturer = (capturer_factory)(media_config.initial_display_id, pool.clone())?;
        let (_, mut encoder) = EncoderFactory::create(codec, enc_cfg, prefer_hw)?;
        encoder.set_h264_profile_hint(h264_hint);
        HostMediaRunner::spawn(capturer, encoder, media_config, Some(pool))
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动无头被控端媒体管线异常：{err}")))?
}

/// 为单个 `HostMediaRunner` 挂载编码帧与光标增量桥接任务，供初始启动与 H.264↔HEVC 热切换无缝复用同一发送管道。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    video_tx: mpsc::Sender<EncodedFrame>,
    cursor_tx: mpsc::Sender<CursorInfo>,
    bridge_cancel: CancellationToken,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let encoded_rx = runner.encoded_receiver().clone();
    let cursor_rx = runner.cursor_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    let video_bridge = tokio::task::spawn_blocking(move || {
        while !video_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if video_tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
                Err(err) if err.is_timeout() => {}
                Err(_) => break,
            }
        }
    });

    let cursor_bridge = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = bridge_cancel.cancelled() => break,
                _ = interval.tick() => {
                    while let Ok(cursor) = cursor_rx.try_recv() {
                        if cursor_tx.send(cursor).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    (video_bridge, cursor_bridge)
}

/// 为通过鉴权的单条入站连接拉起 `HostMediaRunner` 与 Plane 0/1/2/3、双向剪贴板、ABR 及可热开关音频泵。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let negotiated_profile =
        build_negotiated_stream_profile(&deps.default_profile, &record.negotiated);
    let initial_stats = peer.stats();
    let path_initial_kbps = initial_bitrate_for_path(
        &negotiated_profile,
        initial_stats.path_kind,
        initial_stats.rtt_ms,
    );
    let mut abr_cfg = AbrConfig::from_profile(&negotiated_profile);
    let initial_bitrate_kbps = path_initial_kbps
        .min(record.negotiated.initial_bitrate_kbps)
        .clamp(abr_cfg.min_bitrate_kbps, abr_cfg.max_bitrate_kbps);
    abr_cfg.initial_bitrate_kbps = initial_bitrate_kbps;

    let enc_cfg = EncoderConfig {
        width: record.negotiated.width,
        height: record.negotiated.height,
        target_fps: record.negotiated.target_fps,
        bitrate_kbps: initial_bitrate_kbps,
        chroma: record.negotiated.chroma,
        color_depth: record.negotiated.color_depth,
        intra_refresh: true,
    };
    let media_config = HostMediaConfig {
        initial_display_id: record.negotiated.display_id,
        target_fps: record.negotiated.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    };
    let runner = start_host_media_runner(
        deps,
        record.negotiated.selected_codec,
        enc_cfg.clone(),
        media_config,
        pool,
        &record.peer_capabilities,
    )
    .await?;
    runner.request_idr();

    let (video_tx, mut video_rx) = mpsc::channel(4);
    let (cursor_tx, mut cursor_rx) = mpsc::channel(16);
    let initial_bridge_cancel = session_cancel.child_token();
    let (video_bridge, cursor_bridge) = spawn_runner_bridges(
        &runner,
        video_tx.clone(),
        cursor_tx.clone(),
        initial_bridge_cancel.clone(),
    );
    let runner_bridge_cancel = Arc::new(Mutex::new(initial_bridge_cancel));
    let media_runner = Arc::new(Mutex::new(Some(runner)));

    let injector = Arc::new(Mutex::new((deps.injector_factory)(deps.displays.clone())?));
    let abr = Arc::new(Mutex::new(AbrController::new(abr_cfg)));
    let clipboard_sync_enabled = Arc::new(AtomicBool::new(negotiated_profile.clipboard_sync));
    let audio_enabled = Arc::new(AtomicBool::new(
        record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let audio_notify = Arc::new(Notify::new());
    let control_state = Arc::new(SessionControlState::new(deps.prefer_hardware_encoder));
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));
    let mut tasks = vec![video_bridge, cursor_bridge];

    // 1. Plane 2 视频发送泵（热切编码器时通过桥接任务无缝喂入同一 `video_rx`）。
    let peer_video = Arc::clone(&peer);
    let cancel_video = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_video.cancelled() => break,
                maybe_frame = video_rx.recv() => match maybe_frame {
                    Some(frame) => {
                        if let Err(err) = peer_video.send_video_frame(&frame.header, &frame.payload).await {
                            debug!("无头被控端视频发送流结束：{err}");
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }));

    // 2. 光标增量形状同步泵（Plane 0 可靠流）。
    let peer_cursor = Arc::clone(&peer);
    let cancel_cursor = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_cursor.cancelled() => break,
                maybe_cursor = cursor_rx.recv() => match maybe_cursor {
                    Some(cursor) => {
                        if let Some(shape) = cursor.shape_update
                            && peer_cursor.send_control(&ControlMessage::CursorShape(shape)).await.is_err()
                        {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }));

    // 3. Plane 0 非阻塞控制消息接收泵（含系统控制异步超时派发、虚拟屏 DXGI 匹配与全量真实 SystemControlAck）。
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        deps: deps.clone(),
        peer: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
        audio_enabled: Arc::clone(&audio_enabled),
        audio_notify: Arc::clone(&audio_notify),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        mic_player: Arc::clone(&mic_player),
        control_state: Arc::clone(&control_state),
        system_control: deps.system_control.clone(),
        media_runner: Arc::clone(&media_runner),
        runner_bridge_cancel,
        video_tx,
        cursor_tx,
        injector: Arc::clone(&injector),
        abr: Arc::clone(&abr),
        active_enc_cfg: Arc::clone(&active_enc_cfg),
        active_codec,
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel.clone(),
    }));

    // 4. 250ms 双向剪贴板防回环发送泵（仅 FullControl 启用，受 `profile.clipboard_sync` 动态控制）。
    if record.granted_mode == AccessMode::FullControl
        && let Some(clip) = &deps.clipboard
    {
        tasks.push(spawn_clipboard_tx_task(
            Arc::clone(&peer),
            Arc::clone(clip),
            Arc::clone(&clipboard_sync_enabled),
            session_cancel.clone(),
        ));
    }

    // 5. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + 反向麦克风透传 + RTT Pong）。
    tasks.push(spawn_datagram_rx_task(
        Arc::clone(&peer),
        Arc::clone(&injector),
        Arc::clone(&mic_passthrough_enabled),
        Arc::clone(&mic_player),
        record.granted_mode,
        session_cancel.clone(),
    ));

    // 6. Plane 3 批量通道接收泵（远端文件浏览器 + 双向 64 KiB 流式文件传输 + 真实 TCP 端口转发）。
    tasks.push(spawn_bulk_rx_task(
        Arc::clone(&peer),
        Arc::clone(&deps.file_transfer),
        deps.download_dir.clone(),
        record.granted_mode,
        deps.allow_file_transfer,
        session_cancel.clone(),
    ));

    // 7. 250ms ABR 自适应码率调节泵。
    tasks.push(spawn_abr_task(
        Arc::clone(&peer),
        Arc::clone(&media_runner),
        Arc::clone(&abr),
        Arc::clone(&active_enc_cfg),
        session_cancel.clone(),
    ));

    // 8. 支持会话中 `UpdateProfile.audio_enabled` 热开关的系统音频环回采集发送泵。
    if deps.enable_audio_capture {
        tasks.push(spawn_audio_tx_task(
            Arc::clone(&peer),
            audio_enabled,
            audio_notify,
            session_cancel.clone(),
        ));
    }

    Ok(RunningHostSession {
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        media_runner,
        injector,
        system_control: Arc::clone(&deps.system_control),
        control_state,
        mic_passthrough_enabled,
        mic_player,
        tasks,
    })
}

/// 生成 Plane 1 Datagram 接收任务，按 `granted_mode` 过滤鼠标输入与反向麦克风音频包并响应 RTT Ping。
fn spawn_datagram_rx_task(
    peer: Arc<IrohPeerTransport>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    mic_passthrough_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel.cancelled() => break,
                received = peer.recv_datagram() => match received {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::MouseMove {
                    display_id,
                    x_norm,
                    y_norm,
                    ..
                } if granted_mode == AccessMode::FullControl => {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if granted_mode == AccessMode::FullControl
                    && mic_passthrough_enabled.load(Ordering::Relaxed) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let _ = peer
                        .send_datagram(&DatagramPacket::TelemetryPong {
                            seq,
                            client_ts_us,
                            host_rx_us: now_unix_us(),
                        })
                        .await;
                }
                _ => {}
            }
        }
    })
}

/// 生成 250ms 周期的 ABR 码率/帧率自适应调节任务。
fn spawn_abr_task(
    peer: Arc<IrohPeerTransport>,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let stats = peer.stats();
                    let qm = peer.video_queue_metrics();
                    let dropped = qm.total_send_drops();
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe(&AbrSample {
                            stats,
                            dropped_video_frames: dropped,
                            sampled_at: Instant::now(),
                        })
                    };
                    let maybe_cfg = {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    if (maybe_cfg.is_some() || trigger_idr)
                        && let Some(runner) = media_runner
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        if let Some(new_cfg) = maybe_cfg {
                            let _ = runner.reconfigure(new_cfg);
                        }
                        if trigger_idr {
                            last_abr_idr_at = Some(Instant::now());
                            runner.request_idr();
                        }
                    }
                }
            }
        }
    })
}

/// 生成支持会话中 `UpdateProfile.audio_enabled` 热启停的系统音频环回采集发送任务：
/// 关闭时零占用挂起等待通知，开启时即时打开环回采集，关闭或退出时有界回收阻塞采集线程。
fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    audio_enabled: Arc<AtomicBool>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过无头宿主音频发送泵");
            return;
        }
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                // 先注册并 enable Notify 等待者再二次检查原子状态，彻底消除通知丢失死等窗口。
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = mpsc::channel(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => {
                            if tx.blocking_send(frame).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });

            let mut transport_closed = false;
            loop {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = notified => {
                        if !audio_enabled.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    maybe = rx.recv() => match maybe {
                        Some(frame) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq: frame.seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            if peer_audio.send_datagram(&pkt).await.is_err() {
                                transport_closed = true;
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            if transport_closed {
                break;
            }
        }
    })
}
