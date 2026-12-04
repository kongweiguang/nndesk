//! 被控端单会话四平面异步泵（主屏/从属副屏视频发送、光标增量、控制指令、Datagram 输入、
//! Plane 3 批量流、双向剪贴板轮询、静止感知 ABR、免视频轻量 Plane 0+3 模式与可热切音频采集）。
//!
//! @author kongweiguang

#[path = "host_pumps_subordinate.rs"]
pub(crate) mod subordinate;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::bounded;
use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, HostSessionRecord, ShutdownDeadline,
    ports::{
        media::{AudioFrame, AudioPlayer, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_media::{
    AudioCapturerFactory, DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig,
    HostMediaRunner, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use subordinate::{NoopInputInjector, SubordinateDisplayMap};

use crate::{
    host_bulk::{BulkRxConfig, spawn_bulk_rx_task},
    host_control::{
        ControlRxArgs, HostPowerSessionGuard, build_clamped_stream_profile,
        restore_power_guard_bounded, spawn_control_rx_task,
    },
    host_service::{HostRuntimeDeps, start_host_media_runner_with_optional_injector},
};

/// 单个入站会话后台运行句柄，保证断开、顶替或整机退出时彻底回收主/副屏媒体线程、默认麦克风与系统安全守卫。
pub struct RunningHostSession {
    session_id: SessionId,
    granted_mode: AccessMode,
    cancel: CancellationToken,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    subordinate_runners: SubordinateDisplayMap,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    power_guard: HostPowerSessionGuard,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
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

    /// 在给定截止时间内停止该会话的主/从属媒体线程、还原默认麦克风、释放修饰键并有界回收全部任务。
    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        let was_mic_active = self.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
        *self
            .mic_player
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if was_mic_active && let Some(ref ep) = self.audio_endpoint {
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
            restore_power_guard_bounded(self.power_guard.clone()).await;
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

/// 为通过鉴权的单个入站会话拉起受管任务（自动识别免视频流轻量 Plane 0+3 会话与全量多屏桌面会话）。
pub async fn spawn_session_pumps(
    deps: &HostRuntimeDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    let session_cancel = parent_cancel.child_token();
    let video_free = record.peer_capabilities.supported_codecs.is_empty();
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

    let (media_runner, encoded_rx_slot, cursor_rx_slot, injector) = if video_free {
        let (_etx, erx) = bounded(1);
        let (_ctx, crx) = bounded(1);
        (
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(erx)),
            Arc::new(Mutex::new(crx)),
            Arc::new(Mutex::new(
                Box::new(NoopInputInjector) as Box<dyn InputInjector>
            )),
        )
    } else {
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let h264_profile_hint = resolve_h264_profile_hint(&record.peer_capabilities);
        let media_config = HostMediaConfig {
            initial_display_id: record.negotiated.display_id,
            target_fps: record.negotiated.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            ..HostMediaConfig::default()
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
        let erx = Arc::new(Mutex::new(runner.encoded_receiver().clone()));
        let crx = Arc::new(Mutex::new(runner.cursor_receiver().clone()));
        let inj_box = match paired_injector {
            Some(paired) => paired,
            None => (deps.injector_builder)(deps.displays.clone())?,
        };
        (
            Arc::new(Mutex::new(Some(runner))),
            erx,
            crx,
            Arc::new(Mutex::new(inj_box)),
        )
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

    let abr = Arc::new(Mutex::new(AbrController::new(abr_cfg)));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_rebind_notify = Arc::new(Notify::new());
    let clipboard_sync = Arc::new(AtomicBool::new(
        !video_free && record.initial_profile.clipboard_sync,
    ));
    let power_guard = HostPowerSessionGuard::new(Arc::clone(&deps.system_control));
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let mut tasks = Vec::new();

    if !video_free {
        // 1. Plane 2 主屏视频帧发送泵。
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
        let seq_video = subordinate_runners.clone();
        let cancel_video = session_cancel.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_video.cancelled() => break,
                    maybe_frame = video_rx.recv() => match maybe_frame {
                        Some(frame) => {
                            if let Err(err) = seq_video.send_sequenced_video_frame(&peer_video, frame.header, &frame.payload).await {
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
    }

    // 3. Plane 0 非阻塞控制消息接收与热重配执行泵。
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        deps: deps.clone(),
        peer_ctrl: Arc::clone(&peer),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        system_control: Arc::clone(&deps.system_control),
        power_guard: power_guard.clone(),
        runner_for_ctrl: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        encoded_rx_slot,
        cursor_rx_slot,
        injector_for_ctrl: Arc::clone(&injector),
        abr_for_ctrl: Arc::clone(&abr),
        cfg_for_ctrl: Arc::clone(&active_enc_cfg),
        active_codec,
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        audio_rebind_notify: Arc::clone(&audio_rebind_notify),
        clipboard_sync: Arc::clone(&clipboard_sync),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        mic_player: Arc::clone(&mic_player),
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel_ctrl: session_cancel.clone(),
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + 反向麦克风透传 + 携带编码耗时的 RTT Pong）。
    tasks.push(subordinate::spawn_datagram_rx_task(
        Arc::clone(&peer),
        Arc::clone(&injector),
        Arc::clone(&media_runner),
        Arc::clone(&mic_passthrough_enabled),
        Arc::clone(&mic_player),
        record.granted_mode,
        session_cancel.clone(),
    ));

    // 5. Plane 3 批量子流接收泵（强制校验 ViewOnly 门控、安全文件名落盘、端口映射与持久化远程终端）。
    tasks.push(spawn_bulk_rx_task(BulkRxConfig {
        peer: Arc::clone(&peer),
        file_transfer: Arc::clone(&deps.file_transfer),
        download_dir_resolver: Arc::clone(&deps.download_dir_resolver),
        allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
        terminal_port: deps.terminal_port.clone(),
        granted_mode: record.granted_mode,
        cancel: session_cancel.clone(),
    }));

    if !video_free {
        // 6. 250ms 静止感知 ABR 自适应码率调节循环。
        tasks.push(subordinate::spawn_abr_loop_task(
            Arc::clone(&peer),
            Arc::clone(&media_runner),
            abr,
            Arc::clone(&active_enc_cfg),
            session_cancel.clone(),
        ));

        // 7. 250ms 被控端剪贴板变化轮询发送泵。
        if let Some(clipboard) = deps.clipboard.clone()
            && record.granted_mode == AccessMode::FullControl
        {
            tasks.push(subordinate::spawn_clipboard_tx_task(
                clipboard,
                Arc::clone(&peer),
                clipboard_sync,
                session_cancel.clone(),
            ));
        }

        // 8. 可热开关与热切设备的系统音频环回采集发送泵。
        if deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                audio_enabled,
                selected_output_device,
                audio_rebind_notify,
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
        power_guard,
        audio_endpoint: deps.audio_endpoint.clone(),
        mic_passthrough_enabled,
        mic_player,
        tasks,
    })
}

fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    rebind_notify: Arc<Notify>,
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
                    _ = rebind_notify.notified() => continue,
                    _ = idle_tick.tick() => continue,
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            if let Some(ref dev) = *selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner())
            {
                let _ = capturer.select_device(Some(dev.as_str()));
            }
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioFrame>(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::Relaxed) {
                    match capturer.capture_next(20) {
                        Ok(Some(f)) => {
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
            let mut fatal_send = false;
            while audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = rebind_notify.notified() => break,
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
                                fatal_send = true;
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
            if fatal_send {
                return;
            }
        }
    })
}
