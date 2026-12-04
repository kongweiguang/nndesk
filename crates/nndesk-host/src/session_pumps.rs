//! 无头被控端单会话四平面任务泵总装入口。
//!
//! @author kongweiguang

#[path = "session_pumps_media.rs"]
mod media;
#[path = "session_pumps_subordinate.rs"]
pub(crate) mod subordinate;

use media::{spawn_abr_task, spawn_audio_tx_task};
pub(crate) use media::{spawn_runner_bridges, start_host_media_runner};
pub(crate) use subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest};

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, FileTransferService, HostSessionOrchestrator,
    HostSessionRecord, ShutdownDeadline, StreamNegotiation,
    ports::{
        media::{AudioPlayer, DisplayInfo, EncoderConfig, InputInjector, ScreenCapturer},
        system::HostPowerControlPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::{FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use subordinate::{NoopInputInjector, SubordinateDisplayMap, spawn_datagram_rx_task};

use crate::{
    bulk_handler::{BulkRxDeps, spawn_bulk_rx_task},
    session_control::{
        ControlRxArgs, SessionControlState, enforce_software_codec_clamp,
        restore_system_control_bounded, spawn_clipboard_tx_task, spawn_control_rx_task,
    },
    terminal_ipc::RemoteTerminalBackend,
};

/// 允许测试注入观测型屏幕采集器工厂。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub terminal_backend: RemoteTerminalBackend,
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

/// 单个入站会话运行句柄。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    subordinate_runners: SubordinateDisplayMap,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    system_control: Arc<dyn HostPowerControlPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    control_state: Arc<SessionControlState>,
    mic_passthrough_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        let was_mic = self.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
        *self
            .mic_player
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if was_mic && let Some(ref ep) = self.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }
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
        self.subordinate_runners.shutdown_all(deadline).await;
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

/// 根据宿主机基础 `StreamProfile` 与真实协商出的 `StreamNegotiation` 合成会话初始有效配置。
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

/// 使用协商后的真实 `StreamProfile` 与初始码率构造 `AbrController`。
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

/// 为通过鉴权的单条入站连接拉起受管任务（自动识别 `supported_codecs.is_empty()` 免视频轻量会话）。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let video_free = record.peer_capabilities.supported_codecs.is_empty();
    if !video_free && !deps.prefer_hardware_encoder {
        let _ = deps
            .orchestrator
            .set_session_hardware_codec(record.session_id, false);
        let before = (
            record.negotiated.selected_codec,
            record.negotiated.chroma,
            record.negotiated.color_depth,
        );
        enforce_software_codec_clamp(&mut record.negotiated, false);
        if (
            record.negotiated.selected_codec,
            record.negotiated.chroma,
            record.negotiated.color_depth,
        ) != before
        {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(record.negotiated.clone()))
                .await;
        }
    }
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

    let (video_tx, mut video_rx) = mpsc::channel(4);
    let (cursor_tx, mut cursor_rx) = mpsc::channel(16);
    let initial_bridge_cancel = session_cancel.child_token();
    let mut tasks = Vec::new();

    let (media_runner, injector) = if video_free {
        (
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(
                Box::new(NoopInputInjector) as Box<dyn InputInjector>
            )),
        )
    } else {
        let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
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
        let (video_bridge, cursor_bridge) = spawn_runner_bridges(
            &runner,
            video_tx.clone(),
            cursor_tx.clone(),
            initial_bridge_cancel.clone(),
        );
        tasks.push(video_bridge);
        tasks.push(cursor_bridge);
        let inj = Arc::new(Mutex::new((deps.injector_factory)(deps.displays.clone())?));
        (Arc::new(Mutex::new(Some(runner))), inj)
    };

    let subordinate_runners = SubordinateDisplayMap::new();
    if !video_free {
        let primary_idr = Arc::clone(&media_runner);
        let sub_idr = subordinate_runners.clone();
        peer.set_on_idr_needed(Arc::new(move || {
            if let Some(runner) = primary_idr
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
            sub_idr.request_idr_all();
        }));
    }

    let runner_bridge_cancel = Arc::new(Mutex::new(initial_bridge_cancel));
    let abr = Arc::new(Mutex::new(AbrController::new(abr_cfg)));
    let clipboard_sync_enabled = Arc::new(AtomicBool::new(
        !video_free && negotiated_profile.clipboard_sync,
    ));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_notify = Arc::new(Notify::new());
    let control_state = Arc::new(SessionControlState::new(deps.prefer_hardware_encoder));
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));

    if !video_free {
        let peer_video = Arc::clone(&peer);
        let seq_video = subordinate_runners.clone();
        let cancel_video = session_cancel.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_video.cancelled() => break,
                    maybe_frame = video_rx.recv() => match maybe_frame {
                        Some(frame) => {
                            if let Err(err) = seq_video.send_sequenced_video_frame(&peer_video, frame.header, &frame.payload).await {
                                debug!("无头被控端视频发送流结束：{err}");
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }));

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
    }

    tasks.push(spawn_control_rx_task(ControlRxArgs {
        deps: deps.clone(),
        peer: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        audio_notify: Arc::clone(&audio_notify),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        mic_player: Arc::clone(&mic_player),
        control_state: Arc::clone(&control_state),
        system_control: deps.system_control.clone(),
        media_runner: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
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
        video_free,
        cancel: session_cancel.clone(),
    }));

    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(clip) = &deps.clipboard
    {
        tasks.push(spawn_clipboard_tx_task(
            Arc::clone(&peer),
            Arc::clone(clip),
            Arc::clone(&clipboard_sync_enabled),
            session_cancel.clone(),
        ));
    }

    tasks.push(spawn_datagram_rx_task(
        Arc::clone(&peer),
        Arc::clone(&injector),
        Arc::clone(&media_runner),
        Arc::clone(&mic_passthrough_enabled),
        Arc::clone(&mic_player),
        record.granted_mode,
        session_cancel.clone(),
    ));

    tasks.push(spawn_bulk_rx_task(BulkRxDeps {
        peer: Arc::clone(&peer),
        file_transfer: Arc::clone(&deps.file_transfer),
        download_dir: deps.download_dir.clone(),
        terminal_backend: deps.terminal_backend.clone(),
        granted_mode: record.granted_mode,
        allow_file_transfer: deps.allow_file_transfer,
        cancel: session_cancel.clone(),
    }));

    if !video_free {
        tasks.push(spawn_abr_task(
            Arc::clone(&peer),
            Arc::clone(&media_runner),
            Arc::clone(&abr),
            Arc::clone(&active_enc_cfg),
            session_cancel.clone(),
        ));

        if deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                audio_enabled,
                selected_output_device,
                audio_notify,
                session_cancel.clone(),
            ));
        }
    }

    Ok(RunningHostSession {
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        media_runner,
        subordinate_runners,
        injector,
        system_control: Arc::clone(&deps.system_control),
        audio_endpoint: deps.audio_endpoint.clone(),
        control_state,
        mic_passthrough_enabled,
        mic_player,
        tasks,
    })
}
