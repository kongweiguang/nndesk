//! 主控端副屏独立解码器懒启动路由、精确编码耗时提取、`800ms` 交互无帧看门狗与 `500ms` 遥测采样循环子模块。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, IdrReason,
    ports::{media::EncodedFrame, transport::IncomingVideoFrame},
};
use nndesk_domain::{TelemetrySnapshot, VideoCodecKind};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool, ViewerMediaRunner,
};
use nndesk_protocol::{DatagramPacket, FrameFlags};
use nndesk_transport::VideoRecvEvent;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::VIEWER_DECODE_QUEUE_DEPTH;
use crate::{shared_peer::now_unix_us, viewer_session::LiveViewerSession};

/// 主控端参考链断链保护门控输出决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameRecoveryDecision {
    pub submit_to_decoder: bool,
    pub request_idr: bool,
}

/// 主控端 `awaiting_idr` 参考链守卫状态机：遇到序号跳变、流重置或解码丢帧时冻结上一张清晰画面并按 RTT 冷却请求 IDR。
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
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 在单连接多屏复用场景下根据连接级丢包标记与关键帧标志评估解码准入。
    pub fn on_multiplexed_frame(
        &mut self,
        is_keyframe: bool,
        rtt_ms: u64,
        now: Instant,
    ) -> FrameRecoveryDecision {
        if is_keyframe {
            self.awaiting_idr = false;
            return FrameRecoveryDecision {
                submit_to_decoder: true,
                request_idr: false,
            };
        }
        if self.awaiting_idr {
            return FrameRecoveryDecision {
                submit_to_decoder: false,
                request_idr: self.should_send_idr_request(rtt_ms, now),
            };
        }
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    }

    /// 标记连接级视频序号发生跳变，使非关键帧进入等待 IDR 保护态。
    pub fn mark_wire_gap(&mut self) {
        self.awaiting_idr = true;
    }

    /// 当入站视频流遭遇 `StreamReset`、解码出错或输入队列满时切入 `awaiting_idr` 并按冷却门控决定是否索要 IDR。
    pub fn on_submit_dropped(&mut self, rtt_ms: u64, now: Instant) -> bool {
        self.awaiting_idr = true;
        self.should_send_idr_request(rtt_ms, now)
    }

    /// 编解码器热重建后重置参考链状态。
    pub fn reset_awaiting_idr(&mut self) {
        self.last_seq = None;
        self.awaiting_idr = true;
        self.last_idr_req_at = None;
    }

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

/// 用户发生键鼠交互后若连续 `800ms` 无新帧解码落槽，自动触发一次 `RequestIdr` 自愈。
const INTERACTIVE_NO_FRAME_WATCHDOG_US: u64 = 800_000;

/// 统一读取下一条 Plane 2 视频事件（优先走具象 `IrohPeerTransport` 获取 `StreamReset`）。
pub(super) async fn recv_next_video_event(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    iroh_peer: Option<&Arc<nndesk_transport::IrohPeerTransport>>,
) -> Option<VideoRecvEvent> {
    if let Some(peer) = iroh_peer {
        peer.recv_video_event().await.ok().flatten()
    } else {
        transport
            .recv_video_frame()
            .await
            .ok()
            .flatten()
            .map(VideoRecvEvent::Frame)
    }
}

/// 提取视频帧头携带的精确硬件编码微秒耗时（兼容 v2 零值时钟偏差回退估算）。
pub(super) fn update_frame_encode_timing(
    incoming: &IncomingVideoFrame,
    enc_us_slot: &AtomicU32,
    rtt_us_slot: &AtomicU64,
    offset_us_slot: &AtomicI64,
    synced_slot: &AtomicBool,
) {
    if incoming.header.encode_time_us > 0 {
        enc_us_slot.store(incoming.header.encode_time_us, Ordering::Relaxed);
        return;
    }
    if incoming.header.capture_timestamp_us > 0 {
        let rx_now = now_unix_us() as i64;
        let offset = if synced_slot.load(Ordering::Relaxed) {
            offset_us_slot.load(Ordering::Relaxed)
        } else {
            0
        };
        let capture_to_rx = rx_now
            .saturating_add(offset)
            .saturating_sub(incoming.header.capture_timestamp_us as i64);
        if (0..=500_000).contains(&capture_to_rx) {
            let half_rtt = (rtt_us_slot.load(Ordering::Relaxed) / 2) as i64;
            enc_us_slot.store(
                capture_to_rx.saturating_sub(half_rtt).max(0) as u32,
                Ordering::Relaxed,
            );
        }
    }
}

/// 为解码线程挂载即时 `on_idr_needed` 回调，在解码报错瞬间 0ms 异步索要对应屏幕的 IDR 关键帧。
pub(super) fn bind_decoder_idr_callback(
    runner: &ViewerMediaRunner,
    session: &Arc<LiveViewerSession>,
    secondary_display_id: Option<u16>,
) {
    let sess = Arc::clone(session);
    runner.set_on_idr_needed(Arc::new(move || {
        let s = Arc::clone(&sess);
        sess.runtime.spawn(async move {
            match secondary_display_id {
                Some(did) => {
                    let _ = s
                        .orchestrator
                        .request_idr_for_display(did, IdrReason::DecoderReset)
                        .await;
                }
                None => {
                    let _ = s.orchestrator.request_idr(IdrReason::DecoderReset).await;
                }
            }
        });
    }));
}

/// 在阻塞池创建单个 `ViewerMediaRunner` 解码线程。
pub(super) async fn spawn_decoder_runner_blocking(
    codec: VideoCodecKind,
    prefer_hw: bool,
) -> Result<(bool, ViewerMediaRunner), AppError> {
    tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(codec, prefer_hw)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await
    .map_err(|err| AppError::Media(format!("后台初始化视频解码器线程异常：{err}")))?
}

/// 单帧投递至独立副屏从属解码器的参数包。
pub(super) struct SecondaryFrameDispatch {
    pub display_id: u16,
    pub incoming: IncomingVideoFrame,
    pub rtt_ms: u64,
    pub now: Instant,
}

/// 将归属独立副屏 `display_id` 的编码包送入对应的从属解码器（首次收到时懒启动独立解码器）。
pub(super) async fn dispatch_to_secondary_decoder(
    session: &Arc<LiveViewerSession>,
    secondary_decoders: &Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    secondary_gates: &mut HashMap<u16, ViewerFrameRecoveryGate>,
    active_negotiated: &Arc<Mutex<nndesk_application::StreamNegotiation>>,
    dispatch: SecondaryFrameDispatch,
) {
    let SecondaryFrameDispatch {
        display_id,
        incoming,
        rtt_ms,
        now,
    } = dispatch;
    let missing = !secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&display_id);
    if missing {
        let codec = active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .selected_codec;
        let prefer_hw = session.prefer_hardware_decoder();
        if let Ok((_, runner)) = spawn_decoder_runner_blocking(codec, prefer_hw).await {
            bind_decoder_idr_callback(&runner, session, Some(display_id));
            session.bind_display_slot(display_id, runner.latest_frame_slot());
            secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(display_id, runner);
            let mut init_gate = ViewerFrameRecoveryGate::new();
            init_gate.reset_awaiting_idr();
            secondary_gates.insert(display_id, init_gate);
        } else {
            return;
        }
    }

    let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
    let gate = secondary_gates.entry(display_id).or_default();
    let decoder_errored = secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
    let mut req_idr = if decoder_errored && !is_keyframe {
        gate.on_submit_dropped(rtt_ms, now)
    } else {
        false
    };
    let decision = gate.on_multiplexed_frame(is_keyframe, rtt_ms, now);
    req_idr |= decision.request_idr;
    if decision.submit_to_decoder {
        let submitted = secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|runner| {
                runner.try_submit_encoded(EncodedFrame {
                    header: incoming.header,
                    payload: incoming.payload,
                })
            });
        if !submitted {
            req_idr |= gate.on_submit_dropped(rtt_ms, now);
        }
    }
    if req_idr {
        let _ = session
            .orchestrator
            .request_idr_for_display(display_id, IdrReason::PacketLoss)
            .await;
    }
}

pub(super) struct TelemetryTaskArgs {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<nndesk_application::StreamNegotiation>>,
    pub(super) hw_decoder: Arc<AtomicBool>,
    pub(super) rx_bytes_counter: Arc<AtomicU64>,
    pub(super) last_rtt_us: Arc<AtomicU64>,
    pub(super) last_encode_us: Arc<AtomicU32>,
    pub(super) last_decoded_activity_us: Arc<AtomicU64>,
    pub(super) generation: nndesk_domain::SessionGeneration,
    pub(super) cancel: CancellationToken,
}

/// 启动 `200ms` 交互无帧 `800ms` 看门狗检查与 `500ms` 遥测汇总协程。
pub(super) fn spawn_telemetry_and_watchdog_task(
    args: TelemetryTaskArgs,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watchdog_tick = tokio::time::interval(Duration::from_millis(200));
        let mut telemetry_tick = tokio::time::interval(Duration::from_millis(500));
        let mut last_tick = Instant::now();
        let mut last_decoded_frames = 0u64;
        let mut last_decode_errors = 0u64;
        let mut last_dec_err_idr_at: Option<Instant> = None;
        let mut last_handled_interaction_us = 0u64;
        let mut last_watchdog_idr_at: Option<Instant> = None;
        let mut ping_seq = 1u64;

        loop {
            tokio::select! {
                _ = args.cancel.cancelled() => break,
                _ = watchdog_tick.tick() => {
                    let interaction_us = args.session.last_interaction_us();
                    let decoded_us = args.last_decoded_activity_us.load(Ordering::Acquire);
                    let now_us = now_unix_us();
                    if interaction_us > 0
                        && interaction_us > decoded_us
                        && interaction_us > last_handled_interaction_us
                        && now_us.saturating_sub(interaction_us) >= INTERACTIVE_NO_FRAME_WATCHDOG_US
                        && last_watchdog_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_millis(800))
                    {
                        last_handled_interaction_us = interaction_us;
                        last_watchdog_idr_at = Some(Instant::now());
                        let _ = args.session.orchestrator.request_idr(IdrReason::PacketLoss).await;
                    }
                }
                _ = telemetry_tick.tick() => {
                    let _ = args.transport
                        .send_datagram(&DatagramPacket::TelemetryPing {
                            seq: ping_seq,
                            client_ts_us: now_unix_us(),
                        })
                        .await;
                    ping_seq = ping_seq.saturating_add(1);

                    let dt = last_tick.elapsed().as_secs_f32().max(0.05);
                    last_tick = Instant::now();
                    let rx_bytes = args.rx_bytes_counter.swap(0, Ordering::Relaxed);
                    let bitrate_kbps = ((rx_bytes as f64 * 8.0) / (f64::from(dt) * 1000.0)) as u32;
                    let peer_stats = args.transport.stats();
                    let (decoded_total, decode_errors_total, decode_ms) = args.runner_arc
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or((last_decoded_frames, last_decode_errors, 0.0), |runner| {
                            let st = runner.stats();
                            (st.decoded_frames, st.decode_errors, st.last_decode_time_us as f32 / 1000.0)
                        });
                    if decode_errors_total > last_decode_errors {
                        last_decode_errors = decode_errors_total;
                        if last_dec_err_idr_at
                            .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(1))
                        {
                            last_dec_err_idr_at = Some(Instant::now());
                            let _ = args.session.orchestrator.request_idr(IdrReason::DecoderReset).await;
                        }
                    }
                    let delta_frames = decoded_total.saturating_sub(last_decoded_frames);
                    if delta_frames > 0 {
                        args.last_decoded_activity_us.store(now_unix_us(), Ordering::Release);
                    }
                    last_decoded_frames = decoded_total;
                    let fps = delta_frames as f32 / dt;
                    let ping_rtt_ms = (args.last_rtt_us.load(Ordering::Relaxed) / 1000) as u32;
                    let measured_rtt = peer_stats.rtt_ms.max(ping_rtt_ms);
                    let encode_ms = args.last_encode_us.load(Ordering::Relaxed) as f32 / 1000.0;
                    let e2e_est_ms = (measured_rtt as f32 * 0.5 + encode_ms + decode_ms)
                        .ceil()
                        .max(0.0) as u32;
                    let neg_now = args.active_negotiated.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let actual_w = args.session.actual_width.load(Ordering::Relaxed);
                    let actual_h = args.session.actual_height.load(Ordering::Relaxed);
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
                        hw_accelerated: args.hw_decoder.load(Ordering::Relaxed),
                        chroma: Some(neg_now.chroma),
                    };
                    if let Err(err) = args.session.orchestrator.record_telemetry(args.generation, snapshot) {
                        debug!("遥测写入因会话代次变化终止：{err}");
                        break;
                    }
                }
            }
        }
    })
}
