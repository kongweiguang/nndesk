//! 被控端单会话四平面异步泵（视频发送、光标增量、控制指令、Datagram 输入、
//! Plane 3 批量流、双向剪贴板轮询、协商态 ABR 与可热开关系统音频采集）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord, ShutdownDeadline,
    ports::{
        media::{AudioFrame, AudioPlayer, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_media::{
    AudioCapturerFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    STREAM_AUDIO_SAMPLE_RATE, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{
    AbrConfig, AbrController, AbrSample, IrohPeerTransport, initial_bitrate_for_path,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    host_bulk::{BulkRxConfig, spawn_bulk_rx_task},
    host_control::{
        ControlRxArgs, HostPowerSessionGuard, build_clamped_stream_profile,
        restore_power_guard_bounded, spawn_control_rx_task,
    },
    host_service::{HostRuntimeDeps, start_host_media_runner_with_optional_injector},
    shared_peer::now_unix_us,
};

/// 单个正在推流的入站会话后台运行句柄，保证断开、顶替或整机退出时彻底回收媒体线程、任务与系统安全守卫。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    power_guard: HostPowerSessionGuard,
    mic_passthrough_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回该后台媒体会话对应的领域 `SessionId`。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 克隆该会话专属取消令牌，供宿主服务监听退出并自动回收资源。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 判断该会话是否已进入退出/取消状态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 在给定截止时间内停止该会话的专用媒体线程、关闭反向麦克风、兜底释放修饰键并有界回收全部任务。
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
            restore_power_guard_bounded(self.power_guard.clone()).await;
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

/// 为通过鉴权的单个入站会话拉起采集编码线程、Plane 0/1/2/3 异步泵、双向剪贴板泵与协商态 ABR 任务。
pub async fn spawn_session_pumps(
    deps: &HostRuntimeDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
    let clamped_profile = build_clamped_stream_profile(&record.initial_profile, &record.negotiated);
    let initial_stats = peer.stats();
    let path_initial_kbps = initial_bitrate_for_path(
        &clamped_profile,
        initial_stats.path_kind,
        initial_stats.rtt_ms,
    );
    let mut abr_cfg = AbrConfig::from_profile(&clamped_profile);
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
    let h264_profile_hint = resolve_h264_profile_hint(&record.peer_capabilities);
    let media_config = HostMediaConfig {
        initial_display_id: record.negotiated.display_id,
        target_fps: record.negotiated.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
    };
    let (runner, paired_injector) = start_host_media_runner_with_optional_injector(
        deps,
        record.negotiated.selected_codec,
        enc_cfg.clone(),
        h264_profile_hint,
        media_config,
        pool,
        true,
    )
    .await?;
    runner.request_idr();
    let encoded_rx_slot = Arc::new(Mutex::new(runner.encoded_receiver().clone()));
    let cursor_rx_slot = Arc::new(Mutex::new(runner.cursor_receiver().clone()));
    let media_runner = Arc::new(Mutex::new(Some(runner)));

    let injector_box = match paired_injector {
        Some(paired) => paired,
        None => (deps.injector_builder)(deps.displays.clone())?,
    };
    let injector = Arc::new(Mutex::new(injector_box));
    let abr = Arc::new(Mutex::new(AbrController::new(abr_cfg)));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));
    let audio_enabled = Arc::new(AtomicBool::new(
        record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let clipboard_sync = Arc::new(AtomicBool::new(record.initial_profile.clipboard_sync));
    let power_guard = HostPowerSessionGuard::new(Arc::clone(&deps.system_control));
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let mut tasks = Vec::new();

    // 1. Plane 2 视频帧发送泵（支持热切编码器后无缝切换 `encoded_rx_slot`）。
    let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(4);
    let video_bridge_cancel = session_cancel.clone();
    let encoded_slot_bridge = Arc::clone(&encoded_rx_slot);
    tasks.push(tokio::task::spawn_blocking(move || {
        while !video_bridge_cancel.is_cancelled() {
            let rx = encoded_slot_bridge
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(frame) => {
                    if video_tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }));
    let peer_video = Arc::clone(&peer);
    let cancel_video = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_video.cancelled() => break,
                maybe_frame = video_rx.recv() => match maybe_frame {
                    Some(frame) => {
                        if let Err(err) = peer_video.send_video_frame(&frame.header, &frame.payload).await {
                            debug!("被控端发送视频帧结束：{err}");
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }));

    // 2. 光标形状增量同步泵（Plane 0 可靠流）。
    let peer_cursor = Arc::clone(&peer);
    let cancel_cursor = session_cancel.clone();
    let cursor_slot_tx = Arc::clone(&cursor_rx_slot);
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = cancel_cursor.cancelled() => break,
                _ = interval.tick() => {
                    let rx = cursor_slot_tx
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    while let Ok(cursor) = rx.try_recv() {
                        if let Some(shape) = cursor.shape_update
                            && peer_cursor.send_control(&ControlMessage::CursorShape(shape)).await.is_err()
                        {
                            return;
                        }
                    }
                }
            }
        }
    }));

    // 3. Plane 0 非阻塞控制消息接收与热重配执行泵。
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        deps: deps.clone(),
        peer_ctrl: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        system_control: Arc::clone(&deps.system_control),
        power_guard: power_guard.clone(),
        runner_for_ctrl: Arc::clone(&media_runner),
        encoded_rx_slot,
        cursor_rx_slot,
        injector_for_ctrl: Arc::clone(&injector),
        abr_for_ctrl: Arc::clone(&abr),
        cfg_for_ctrl: Arc::clone(&active_enc_cfg),
        active_codec,
        audio_enabled: Arc::clone(&audio_enabled),
        clipboard_sync: Arc::clone(&clipboard_sync),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        mic_player: Arc::clone(&mic_player),
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel_ctrl: session_cancel.clone(),
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + 反向麦克风透传 + RTT Pong）。
    let peer_dgram = Arc::clone(&peer);
    let injector_dgram = Arc::clone(&injector);
    let mic_enabled_dgram = Arc::clone(&mic_passthrough_enabled);
    let mic_player_dgram = Arc::clone(&mic_player);
    let cancel_dgram = session_cancel.clone();
    let granted_mode = record.granted_mode;
    tasks.push(tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel_dgram.cancelled() => break,
                received = peer_dgram.recv_datagram() => match received {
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
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if granted_mode == AccessMode::FullControl
                    && mic_enabled_dgram.load(Ordering::Relaxed) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = mic_player_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let _ = peer_dgram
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
    }));

    // 5. Plane 3 批量子流接收泵（强制校验 ViewOnly 门控、安全文件名落盘与真实 TCP 端口映射）。
    tasks.push(spawn_bulk_rx_task(BulkRxConfig {
        peer: Arc::clone(&peer),
        file_transfer: Arc::clone(&deps.file_transfer),
        download_dir_resolver: Arc::clone(&deps.download_dir_resolver),
        allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
        granted_mode: record.granted_mode,
        cancel: session_cancel.clone(),
    }));

    // 6. 250ms ABR 自适应码率调节循环（以真实协商 `StreamProfile` 初始化）。
    let peer_abr = Arc::clone(&peer);
    let runner_abr = Arc::clone(&media_runner);
    let cfg_abr = Arc::clone(&active_enc_cfg);
    let cancel_abr = session_cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let stats = peer_abr.stats();
                    let qm = peer_abr.video_queue_metrics();
                    let dropped = qm
                        .dropped_backlog_frames
                        .saturating_add(qm.dropped_expired_frames)
                        .saturating_add(qm.reset_in_flight_streams);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe(&AbrSample {
                            stats,
                            dropped_video_frames: dropped,
                            sampled_at: Instant::now(),
                        })
                    };
                    let maybe_new_cfg = {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        // 按当前码率自适应防抖死区：低码率中继 250kbps 即可平滑收敛，高码率局域网避免高频微调。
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
                    if (maybe_new_cfg.is_some() || trigger_idr)
                        && let Some(runner) = runner_abr
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        if let Some(new_cfg) = maybe_new_cfg {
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
    }));

    // 7. 250ms 被控端剪贴板变化轮询发送泵（受 `clipboard_sync` 开关与 `blake3` 防回环保护）。
    if let Some(clipboard) = deps.clipboard.clone()
        && record.granted_mode == AccessMode::FullControl
    {
        let peer_clip = Arc::clone(&peer);
        let cancel_clip = session_cancel.clone();
        let clip_enabled = Arc::clone(&clipboard_sync);
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            let mut last_sent_digest: Option<blake3::Hash> = None;
            loop {
                tokio::select! {
                    _ = cancel_clip.cancelled() => break,
                    _ = interval.tick() => {
                        if !clip_enabled.load(Ordering::Relaxed) {
                            continue;
                        }
                        match clipboard.read().await {
                            Ok(Some(payload)) => {
                                let digest = nndesk_infrastructure::canonical_clipboard_digest(&payload)
                                    .ok();
                                if digest.is_some() && digest == last_sent_digest {
                                    continue;
                                }
                                if peer_clip
                                    .send_control(&ControlMessage::ClipboardUpdate(payload))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                last_sent_digest = digest;
                            }
                            Ok(None) => {
                                last_sent_digest = None;
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }));
    }

    // 8. 可热开关系统音频环回采集发送泵（保留阻塞采集句柄并在退出时有界等待回收）。
    if deps.enable_audio_capture {
        tasks.push(spawn_audio_tx_task(
            Arc::clone(&peer),
            audio_enabled,
            session_cancel.clone(),
        ));
    }

    Ok(RunningHostSession {
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        cancel: session_cancel,
        media_runner,
        injector,
        power_guard,
        mic_passthrough_enabled,
        mic_player,
        tasks,
    })
}

/// 生成支持会话中热启停的系统音频环回采集与 Plane 1 Datagram 发送任务（通过跨平台工厂路由并杜绝无端点 2s 死循环）。
fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    audio_enabled: Arc<AtomicBool>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过音频发送泵");
            return;
        }
        let mut idle_tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = idle_tick.tick() => continue,
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::Relaxed) {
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
            loop {
                if !audio_enabled.load(Ordering::Relaxed) {
                    break;
                }
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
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
                                audio_stop.cancel();
                                drop(rx);
                                let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
                                return;
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
        }
    })
}
