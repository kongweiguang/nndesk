//! 主控端实时会话四平面后台接收泵（Plane 2 解码与编解码耗时估算、Plane 0 控制/拓扑/光标/热切解码器、
//! Plane 1 音频播放与时钟偏差补偿 RTT、250ms 剪贴板轮询泵与 500ms 实时遥测采样）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, IdrReason, ShutdownDeadline, StreamNegotiation,
    ViewerSessionSnapshot,
    ports::media::{AudioFrame, AudioPlayer, EncodedFrame},
};
use nndesk_domain::{AccessMode, TelemetrySnapshot};
use nndesk_media::{
    CpalAudioPlayer, DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool,
    ViewerMediaRunner,
};
use nndesk_protocol::{DatagramPacket, FrameFlags};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    shared_peer::{is_access_denied_or_uac_reason, now_unix_us},
    viewer_session::{ActiveViewerPipelines, LiveViewerSession},
};

/// 主控端解码输入队列深度：留足 8 帧突发吸收余量，避免 60~144fps 微抖动误丢中间 P 帧破坏参考链。
const VIEWER_DECODE_QUEUE_DEPTH: usize = 8;

/// 主控端参考链断链保护门控输出决策：指导接收泵是否送入解码器以及是否发送 `RequestIdr`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRecoveryDecision {
    pub submit_to_decoder: bool,
    pub request_idr: bool,
}

/// 主控端 `awaiting_idr` 参考链守卫状态机：
/// - 正常连续 P 帧或任意 IDR 立即放行解码；
/// - 发生序号跳变（`seq_gap`）或解码器输入队列满丢帧时进入 `awaiting_idr` 冻结上一张清晰画面，
///   静默丢弃后续残缺 P 帧直至干净 IDR 到达，彻底消除断链灰块涂抹与解码器二次崩溃；
/// - 按 RTT 自适应 250ms~2500ms 冷却请求 IDR，局域网 250ms 极速自愈、高延迟慢中继不发风暴。
#[derive(Debug, Default)]
pub struct ViewerFrameRecoveryGate {
    last_seq: Option<u64>,
    awaiting_idr: bool,
    last_idr_req_at: Option<Instant>,
}

impl ViewerFrameRecoveryGate {
    /// 创建初始就绪态的参考链守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否正在等待干净 IDR 关键帧恢复参考链。
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 评估即将进入解码器的帧（序号、是否关键帧、当前 RTT 毫秒、采样时间）。
    pub fn on_incoming_frame(
        &mut self,
        frame_seq: u64,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        let seq_gap = self
            .last_seq
            .is_some_and(|prev| frame_seq > prev.saturating_add(1));
        self.last_seq = Some(frame_seq);

        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }

        if self.awaiting_idr || seq_gap {
            self.awaiting_idr = true;
            let request_idr = self.should_send_idr_request(rtt_ms, now);
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr,
            };
        }

        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 当解码线程输入队列满导致本帧未能提交时，切入 `awaiting_idr` 并按冷却门控决定是否索要 IDR。
    pub fn on_submit_dropped(&mut self, rtt_ms: u64, now: Instant) -> bool {
        self.awaiting_idr = true;
        self.should_send_idr_request(rtt_ms, now)
    }

    /// 编解码器热重建后重置参考链状态：清空历史帧序并切入 `awaiting_idr`，
    /// 防止旧编码器在途残留的 P 帧喂入全新解码器导致花屏或解码崩溃。
    pub fn reset_awaiting_idr(&mut self) {
        self.last_seq = None;
        self.awaiting_idr = true;
        self.last_idr_req_at = None;
    }

    /// 校验自上次 `RequestIdr` 以来是否已度过 RTT 自适应冷却窗口（`clamp(rtt * 3, 250ms, 2500ms)`）。
    fn should_send_idr_request(&mut self, rtt_ms: u64, now: Instant) -> bool {
        let cooldown = Duration::from_millis((rtt_ms.saturating_mul(3)).clamp(250, 2_500));
        let cooled_down = self
            .last_idr_req_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown);
        if cooled_down {
            self.last_idr_req_at = Some(now);
            true
        } else {
            false
        }
    }
}

/// 启动单条主控端会话的解码线程及 Plane 0/1/2/剪贴板/遥测全部后台异步任务。
pub(crate) async fn start_viewer_pipelines(
    session: &Arc<LiveViewerSession>,
    snapshot: &ViewerSessionSnapshot,
) -> Result<ActiveViewerPipelines, AppError> {
    let transport = session
        .orchestrator
        .active_transport()
        .ok_or_else(|| AppError::InvalidState("会话建链后缺少活跃传输句柄".to_owned()))?;
    let negotiated = snapshot
        .negotiated
        .clone()
        .ok_or_else(|| AppError::InvalidState("会话建链后缺少流协商参数".to_owned()))?;

    let selected_codec = negotiated.selected_codec;
    let prefer_hw_init = session.prefer_hardware_decoder();
    let (is_hw_decoder, runner) = tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(selected_codec, prefer_hw_init)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await
    .map_err(|err| AppError::Media(format!("后台初始化视频解码器线程异常：{err}")))??;
    let hw_decoder = Arc::new(AtomicBool::new(is_hw_decoder));
    let slot = runner.latest_frame_slot();
    session.bind_latest_slot(slot);

    session.audio_enabled.store(
        negotiated.audio_enabled && session.enable_audio_playback,
        Ordering::Relaxed,
    );
    session
        .clipboard_sync
        .store(snapshot.profile.clipboard_sync, Ordering::Relaxed);
    session
        .actual_width
        .store(negotiated.width, Ordering::Relaxed);
    session
        .actual_height
        .store(negotiated.height, Ordering::Relaxed);

    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    let active_negotiated = Arc::new(Mutex::new(negotiated.clone()));
    let reset_recovery_gate = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let generation = snapshot.generation;
    let rx_bytes_counter = Arc::new(AtomicU64::new(0));
    let last_rtt_us = Arc::new(AtomicU64::new(0));
    let clock_offset_us = Arc::new(AtomicI64::new(0));
    let clock_synced = Arc::new(AtomicBool::new(false));
    let last_encode_us = Arc::new(AtomicU32::new(0));
    let mut tasks = Vec::new();

    // 1. Plane 2 视频帧接收循环：送入零缓冲解码器，估算时钟偏差补偿后的编码耗时，丢帧立刻发 PLI/IDR。
    let t_video = Arc::clone(&transport);
    let r_video = Arc::clone(&runner_arc);
    let orch_video = Arc::clone(&session.orchestrator);
    let bytes_video = Arc::clone(&rx_bytes_counter);
    let rtt_video = Arc::clone(&last_rtt_us);
    let offset_video = Arc::clone(&clock_offset_us);
    let synced_video = Arc::clone(&clock_synced);
    let enc_us_video = Arc::clone(&last_encode_us);
    let reset_gate_video = Arc::clone(&reset_recovery_gate);
    let c_video = cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut recovery_gate = ViewerFrameRecoveryGate::new();
        loop {
            let incoming = tokio::select! {
                _ = c_video.cancelled() => break,
                res = t_video.recv_video_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                }
            };
            if reset_gate_video.swap(false, Ordering::AcqRel) {
                recovery_gate.reset_awaiting_idr();
            }
            bytes_video.fetch_add(incoming.payload.len() as u64, Ordering::Relaxed);
            if incoming.header.capture_timestamp_us > 0 {
                let rx_now = now_unix_us() as i64;
                let offset = if synced_video.load(Ordering::Relaxed) {
                    offset_video.load(Ordering::Relaxed)
                } else {
                    0
                };
                let est_host_rx = rx_now.saturating_add(offset);
                let capture_to_rx =
                    est_host_rx.saturating_sub(incoming.header.capture_timestamp_us as i64);
                if (0..=500_000).contains(&capture_to_rx) {
                    let half_rtt = (rtt_video.load(Ordering::Relaxed) / 2) as i64;
                    let enc_est = capture_to_rx.saturating_sub(half_rtt).max(0) as u32;
                    enc_us_video.store(enc_est, Ordering::Relaxed);
                }
            }
            let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
            let rtt_ms = rtt_video.load(Ordering::Relaxed) / 1000;
            let now = Instant::now();
            // 若解码线程刚刚报告解码错误，立即在接收泵侧同步切入 `awaiting_idr`，0ms 截断后续损坏 P 帧。
            let decoder_errored = r_video
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
            let mut request_idr = if decoder_errored && !is_keyframe {
                recovery_gate.on_submit_dropped(rtt_ms, now)
            } else {
                false
            };
            let decision = recovery_gate.on_incoming_frame(
                incoming.header.frame_seq,
                is_keyframe,
                rtt_ms,
                now,
            );
            request_idr |= decision.request_idr;
            if decision.submit_to_decoder {
                let submitted = r_video
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|runner| {
                        runner.try_submit_encoded(EncodedFrame {
                            header: incoming.header,
                            payload: incoming.payload,
                        })
                    });
                if !submitted {
                    request_idr |= recovery_gate.on_submit_dropped(rtt_ms, now);
                }
            }
            if request_idr {
                let _ = orch_video.request_idr(IdrReason::PacketLoss).await;
            }
        }
    }));

    // 2. Plane 0 控制消息接收循环（剪贴板、显示器拓扑、光标形状、热切解码器、Pong RTT、远端关闭）。
    tasks.push(spawn_viewer_control_rx(ViewerControlRxArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        reset_recovery_gate: Arc::clone(&reset_recovery_gate),
        last_rtt_us: Arc::clone(&last_rtt_us),
        clock_offset_us: Arc::clone(&clock_offset_us),
        clock_synced: Arc::clone(&clock_synced),
        generation,
        cancel: cancel.clone(),
    }));

    // 3. Plane 1 Datagram 接收循环（非阻塞投递独立音频播放线程 + 时钟同步 RTT Pong）。
    // 将 CPAL 设备打开与音频播放隔离到独立 OS 线程并施加 2s 失败退避，彻底根除无声卡环境下每秒 200 次阻塞 Tokio 的线程风暴。
    let audio_tx = if session.enable_audio_playback {
        Some(spawn_viewer_audio_worker())
    } else {
        None
    };
    let t_dgram = Arc::clone(&transport);
    let rtt_dgram = Arc::clone(&last_rtt_us);
    let offset_dgram = Arc::clone(&clock_offset_us);
    let synced_dgram = Arc::clone(&clock_synced);
    let c_dgram = cancel.clone();
    let session_dgram = Arc::clone(session);
    tasks.push(tokio::spawn(async move {
        let audio_tx = audio_tx;
        loop {
            let pkt = tokio::select! {
                _ = c_dgram.cancelled() => break,
                res = t_dgram.recv_datagram() => match res {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } => {
                    if !session_dgram.audio_enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Some(tx) = &audio_tx {
                        let _ = tx.try_send((
                            AudioFrame {
                                seq,
                                timestamp_us,
                                sample_rate: nndesk_media::STREAM_AUDIO_SAMPLE_RATE,
                                channels,
                                frame_ms,
                                payload,
                            },
                            session_dgram.audio_volume(),
                        ));
                    }
                }
                DatagramPacket::TelemetryPong {
                    client_ts_us,
                    host_rx_us,
                    ..
                } => {
                    let now_us = now_unix_us();
                    let rtt_us = now_us.saturating_sub(client_ts_us);
                    rtt_dgram.store(rtt_us, Ordering::Relaxed);
                    if host_rx_us > 0 {
                        let midpoint = client_ts_us.saturating_add(rtt_us / 2) as i64;
                        offset_dgram.store(host_rx_us as i64 - midpoint, Ordering::Relaxed);
                        synced_dgram.store(true, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        }
    }));

    // 4. 250ms 主控端剪贴板变化轮询发送泵（仅 FullControl 且开启 clipboard_sync 时生效）。
    if let Some(clipboard) = session.clipboard.clone()
        && snapshot.access_mode == AccessMode::FullControl
    {
        let t_clip = Arc::clone(&transport);
        let c_clip = cancel.clone();
        let sess_clip = Arc::clone(session);
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            let mut last_sent_digest: Option<blake3::Hash> = None;
            loop {
                tokio::select! {
                    _ = c_clip.cancelled() => break,
                    _ = interval.tick() => {
                        if !sess_clip.clipboard_sync.load(Ordering::Relaxed) {
                            continue;
                        }
                        match clipboard.read().await {
                            Ok(Some(payload)) => {
                                let digest = nndesk_infrastructure::canonical_clipboard_digest(&payload)
                                    .ok();
                                if digest.is_some() && digest == last_sent_digest {
                                    continue;
                                }
                                if t_clip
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

    // 5. 每 500ms 采样真实链路 RTT / 码率 / FPS / 实际分辨率 / 编码与解码耗时并写入代次受保护的 TelemetrySnapshot。
    let t_tel = Arc::clone(&transport);
    let r_tel = Arc::clone(&runner_arc);
    let neg_tel = Arc::clone(&active_negotiated);
    let hw_tel = Arc::clone(&hw_decoder);
    let sess_tel = Arc::clone(session);
    let bytes_tel = Arc::clone(&rx_bytes_counter);
    let rtt_tel = Arc::clone(&last_rtt_us);
    let enc_tel = Arc::clone(&last_encode_us);
    let c_tel = cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        let mut last_tick = Instant::now();
        let mut last_decoded_frames = 0u64;
        let mut last_decode_errors = 0u64;
        let mut last_dec_err_idr_at: Option<Instant> = None;
        let mut ping_seq = 1u64;
        loop {
            tokio::select! {
                _ = c_tel.cancelled() => break,
                _ = interval.tick() => {
                    let _ = t_tel
                        .send_datagram(&DatagramPacket::TelemetryPing {
                            seq: ping_seq,
                            client_ts_us: now_unix_us(),
                        })
                        .await;
                    ping_seq = ping_seq.saturating_add(1);

                    let dt = last_tick.elapsed().as_secs_f32().max(0.05);
                    last_tick = Instant::now();
                    let rx_bytes = bytes_tel.swap(0, Ordering::Relaxed);
                    let bitrate_kbps = ((rx_bytes as f64 * 8.0) / (f64::from(dt) * 1000.0)) as u32;
                    let peer_stats = t_tel.stats();
                    let (decoded_total, decode_errors_total, decode_ms) = r_tel
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or((last_decoded_frames, last_decode_errors, 0.0), |runner| {
                            let st = runner.stats();
                            (
                                st.decoded_frames,
                                st.decode_errors,
                                st.last_decode_time_us as f32 / 1000.0,
                            )
                        });
                    if decode_errors_total > last_decode_errors {
                        last_decode_errors = decode_errors_total;
                        let now = Instant::now();
                        if last_dec_err_idr_at
                            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(1))
                        {
                            last_dec_err_idr_at = Some(now);
                            let _ = sess_tel
                                .orchestrator
                                .request_idr(IdrReason::DecoderReset)
                                .await;
                        }
                    }
                    let delta_frames = decoded_total.saturating_sub(last_decoded_frames);
                    last_decoded_frames = decoded_total;
                    let fps = delta_frames as f32 / dt;
                    let ping_rtt_ms = (rtt_tel.load(Ordering::Relaxed) / 1000) as u32;
                    let measured_rtt = peer_stats.rtt_ms.max(ping_rtt_ms);
                    let encode_ms = enc_tel.load(Ordering::Relaxed) as f32 / 1000.0;
                    let e2e_est_ms = (measured_rtt as f32 * 0.5 + encode_ms + decode_ms)
                        .ceil()
                        .max(0.0) as u32;
                    let neg_now = neg_tel.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let actual_w = sess_tel.actual_width.load(Ordering::Relaxed);
                    let actual_h = sess_tel.actual_height.load(Ordering::Relaxed);
                    // 优先展示当前解码帧的真实分辨率，彻底消除 `.max()` 造成的历史高分辨率粘滞。
                    let (width, height) = if actual_w > 0 && actual_h > 0 {
                        (actual_w, actual_h)
                    } else {
                        (neg_now.width, neg_now.height)
                    };
                    let snapshot = TelemetrySnapshot {
                        path_kind: peer_stats.path_kind,
                        rtt_ms: measured_rtt,
                        encode_ms,
                        decode_ms,
                        e2e_est_ms: e2e_est_ms.max(measured_rtt),
                        fps,
                        bitrate_kbps: bitrate_kbps.max(peer_stats.rx_bitrate_kbps),
                        packet_loss_pct: peer_stats.packet_loss_pct,
                        width,
                        height,
                        codec: Some(neg_now.selected_codec),
                        hw_accelerated: hw_tel.load(Ordering::Relaxed),
                        chroma: Some(neg_now.chroma),
                    };
                    if let Err(err) = sess_tel.orchestrator.record_telemetry(generation, snapshot) {
                        debug!("遥测写入因会话代次变化终止：{err}");
                        break;
                    }
                }
            }
        }
    }));

    Ok(ActiveViewerPipelines {
        cancel,
        decoder_runner: runner_arc,
        tasks,
    })
}

struct ViewerControlRxArgs {
    session: Arc<LiveViewerSession>,
    transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    active_negotiated: Arc<Mutex<StreamNegotiation>>,
    hw_decoder: Arc<AtomicBool>,
    reset_recovery_gate: Arc<AtomicBool>,
    last_rtt_us: Arc<AtomicU64>,
    clock_offset_us: Arc<AtomicI64>,
    clock_synced: Arc<AtomicBool>,
    generation: nndesk_domain::SessionGeneration,
    cancel: CancellationToken,
}

/// 生成主控端 Plane 0 控制消息接收任务，完整处理剪贴板、显示器拓扑、光标形状、热切解码器与异常断线收尾。
fn spawn_viewer_control_rx(args: ViewerControlRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut remote_disconnect_reason: Option<String> = None;
        loop {
            let msg = tokio::select! {
                _ = args.cancel.cancelled() => break,
                res = args.transport.recv_control() => match res {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        remote_disconnect_reason = Some("远端主机已关闭控制通道".to_owned());
                        break;
                    }
                    Err(err) => {
                        remote_disconnect_reason = Some(format!("远端控制通道连接中断：{err}"));
                        break;
                    }
                }
            };
            match msg {
                ControlMessage::ClipboardUpdate(payload) => {
                    if args.session.clipboard_sync.load(Ordering::Relaxed)
                        && let Some(clip) = &args.session.clipboard
                    {
                        let _ = clip.write(&payload).await;
                    }
                }
                ControlMessage::HostInfo {
                    host_os,
                    capabilities,
                    ..
                } => {
                    let _ = args.session.orchestrator.update_remote_host_info(
                        args.generation,
                        host_os,
                        capabilities,
                    );
                }
                ControlMessage::DisplayTopology(displays) => {
                    let _ = args
                        .session
                        .orchestrator
                        .update_displays(args.generation, displays);
                }
                ControlMessage::CursorShape(shape) => {
                    args.session.record_cursor_shape(shape);
                }
                ControlMessage::DisplayModesList { display_id, modes } => {
                    args.session.update_display_modes(display_id, modes);
                }
                ControlMessage::InstalledAppsList { apps } => {
                    args.session.update_installed_apps(apps);
                }
                ControlMessage::SystemControlAck {
                    action,
                    accepted,
                    detail,
                } => {
                    if action == nndesk_application::SystemControlKind::MuteHostAudio {
                        args.session.apply_host_mute_ack(accepted);
                    }
                    if action == nndesk_application::SystemControlKind::MicPassthrough {
                        if accepted && args.session.is_mic_requested() {
                            args.session.confirm_and_start_mic_capture(detail).await;
                            continue;
                        }
                        args.session.stop_mic_capture_stream();
                        if !accepted {
                            args.session.set_mic_requested(false);
                        }
                    }
                    if action == nndesk_application::SystemControlKind::HardwareCodec && accepted {
                        let prefer_hw = args.session.prefer_hardware_decoder();
                        if prefer_hw != args.hw_decoder.load(Ordering::Relaxed) {
                            let codec = args
                                .active_negotiated
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .selected_codec;
                            rebuild_viewer_decoder(&args, codec, prefer_hw).await;
                        }
                    }
                    args.session
                        .push_system_control_ack(nndesk_ui::SystemControlAck {
                            action,
                            accepted,
                            detail,
                        });
                }
                ControlMessage::NegotiateStream(next_neg) => {
                    handle_hot_stream_renegotiation(&args, next_neg).await;
                }
                ControlMessage::Pong {
                    client_ts_us,
                    host_rx_us,
                    ..
                } => {
                    let now_us = now_unix_us();
                    let rtt_us = now_us.saturating_sub(client_ts_us);
                    args.last_rtt_us.store(rtt_us, Ordering::Relaxed);
                    if host_rx_us > 0 {
                        let midpoint = client_ts_us.saturating_add(rtt_us / 2) as i64;
                        args.clock_offset_us
                            .store(host_rx_us as i64 - midpoint, Ordering::Relaxed);
                        args.clock_synced.store(true, Ordering::Relaxed);
                    }
                }
                ControlMessage::SessionClosing { reason } => {
                    info!("收到远端会话关闭通知：{reason}");
                    remote_disconnect_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }

        if let Some(reason) = remote_disconnect_reason
            && !args.cancel.is_cancelled()
        {
            args.cancel.cancel();
            args.session.stop_mic_capture_stream();
            let cleanup_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let runner = args
                .runner_arc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(mut runner) = runner {
                let remaining = cleanup_deadline.remaining();
                let stop_task = tokio::task::spawn_blocking(move || {
                    let _ = runner.shutdown(cleanup_deadline);
                });
                if !remaining.is_zero() {
                    let _ = tokio::time::timeout(remaining, stop_task).await;
                }
            }
            if args.session.orchestrator.snapshot().generation == args.generation
                && let Ok(closed_snap) = args
                    .session
                    .orchestrator
                    .disconnect(&reason, cleanup_deadline)
                    .await
            {
                let is_uac = is_access_denied_or_uac_reason(&reason);
                args.session.uac_warning.store(is_uac, Ordering::Relaxed);
                *args
                    .session
                    .remote_failure
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some((closed_snap.generation, reason));
            }
        }
    })
}

/// 处理远端下发的最新 `NegotiateStream`：同步音频开关与快照，若编码标准变化则平滑重建解码线程。
async fn handle_hot_stream_renegotiation(args: &ViewerControlRxArgs, next_neg: StreamNegotiation) {
    let prev_codec = {
        let mut guard = args
            .active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = guard.selected_codec;
        *guard = next_neg.clone();
        prev
    };
    args.session.audio_enabled.store(
        next_neg.audio_enabled && args.session.enable_audio_playback,
        Ordering::Relaxed,
    );
    if next_neg.width > 0 && next_neg.height > 0 {
        args.session
            .actual_width
            .store(next_neg.width, Ordering::Relaxed);
        args.session
            .actual_height
            .store(next_neg.height, Ordering::Relaxed);
    }
    args.session.sync_profile_from_negotiated(&next_neg);
    let _ = args
        .session
        .orchestrator
        .update_negotiated(args.generation, next_neg.clone());

    let prefer_hw = args.session.prefer_hardware_decoder();
    let needs_sw_downgrade = !prefer_hw && args.hw_decoder.load(Ordering::Relaxed);
    if next_neg.selected_codec == prev_codec && !needs_sw_downgrade {
        return;
    }

    rebuild_viewer_decoder(args, next_neg.selected_codec, prefer_hw).await;
    info!(
        from = ?prev_codec,
        to = ?next_neg.selected_codec,
        is_hw = args.hw_decoder.load(Ordering::Relaxed),
        "主控端已随热协商平滑重建解码器"
    );
}

/// 在专用阻塞线程中平滑重建主控端解码运行器（支持双向硬↔软切与编码标准切换），
/// 重建完成后重置参考链守卫并主动向被控端索要 IDR，避免喂入旧编码器残留 P 帧花屏。
async fn rebuild_viewer_decoder(
    args: &ViewerControlRxArgs,
    codec: nndesk_domain::VideoCodecKind,
    prefer_hw: bool,
) {
    let old_runner = args
        .runner_arc
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if args.cancel.is_cancelled() {
        return;
    }

    let rebuilt = tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(codec, prefer_hw)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await;

    match rebuilt {
        Ok(Ok((is_hw, mut new_runner))) => {
            if args.cancel.is_cancelled() {
                let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = new_runner.shutdown(stop_deadline);
                })
                .await;
                return;
            }
            let new_slot = new_runner.latest_frame_slot();
            args.session.bind_latest_slot(new_slot);
            *args.runner_arc.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
            args.hw_decoder.store(is_hw, Ordering::Relaxed);
            args.reset_recovery_gate.store(true, Ordering::Release);
            let _ = args
                .session
                .orchestrator
                .request_idr(IdrReason::DecoderReset)
                .await;
        }
        Ok(Err(err)) => warn!(?codec, "主控端热重建解码器失败：{err}"),
        Err(err) => warn!(?codec, "主控端热重建解码器任务异常：{err}"),
    }
}

/// 启动独立的非 Tokio 有界音频播放线程：懒加载 `CpalAudioPlayer` 并在设备打开失败时应用 2 秒退避，
/// 彻底避免无音频输出设备时每收到一包 5ms Opus 就在异步工作线程同步创建/销毁 OS 线程。
fn spawn_viewer_audio_worker() -> crossbeam_channel::Sender<(AudioFrame, f32)> {
    const AUDIO_REOPEN_BACKOFF: Duration = Duration::from_secs(2);
    let (tx, rx) = crossbeam_channel::bounded::<(AudioFrame, f32)>(16);
    let _ = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            let mut player: Option<CpalAudioPlayer> = None;
            let mut last_open_attempt: Option<Instant> = None;
            while let Ok((frame, volume)) = rx.recv() {
                if player.is_none()
                    && last_open_attempt.is_none_or(|prev| prev.elapsed() >= AUDIO_REOPEN_BACKOFF)
                {
                    last_open_attempt = Some(Instant::now());
                    player = CpalAudioPlayer::new().ok();
                }
                if let Some(p) = player.as_mut() {
                    p.set_volume(volume);
                    if p.play(&frame).is_err() {
                        player = None;
                        last_open_attempt = Some(Instant::now());
                    }
                }
            }
        });
    tx
}
