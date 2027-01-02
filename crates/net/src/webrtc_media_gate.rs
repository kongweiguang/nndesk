//! `webrtc-host` 视频分片丢包按屏锁死 P 帧自愈门禁与真实 ICE 候选对 RTT/吞吐统计聚合器。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use nndesk_proto::TransportPathKind;
use nndesk_proto::{
    DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader,
    WEBRTC_CHUNK_HEADER_SIZE, WebRtcChannelKind, WebRtcChunkHeader, WebRtcReassembler,
};
use nndesk_session_core::ports::transport::{IncomingVideoFrame, PeerConnectionStats};
use str0m::stats::PeerStats;

use crate::{
    stats::{
        classify_ip_path_kind, duration_to_ceil_millis_u32, duration_to_millis_f32,
        format_display_ip, smooth_rtt_jitter_ms,
    },
    video_idr_demand::IDR_CALLBACK_THROTTLE,
};

const IDR_REMINDER_INTERVAL: Duration = Duration::from_millis(350);

/// 发送侧按 `display_id` 独立维护的丢片/拥塞 P 帧锁死与节流催促状态表。
#[derive(Default)]
pub(crate) struct DisplayPframeLockTable {
    pending_displays: std::collections::BTreeSet<u16>,
    locked_since: HashMap<u16, Instant>,
    last_idr_fire: HashMap<u16, Instant>,
}

impl DisplayPframeLockTable {
    /// 记录协商期间由中继承载的屏幕，切换时必须为这些参考链补发关键帧。
    pub(crate) fn record_relay_display(&mut self, display_id: u16) {
        self.pending_displays.insert(display_id);
    }

    /// 切换前锁住增量帧，直至新路径写出关键帧；尚未收到视频时先请求主屏。
    pub(crate) fn begin_upgrade(&mut self) -> Vec<u16> {
        if self.pending_displays.is_empty() {
            self.pending_displays.insert(0);
        }
        let displays = std::mem::take(&mut self.pending_displays);
        let now = Instant::now();
        for &display in &displays {
            self.lock_and_should_request_idr(display, now);
        }
        displays.into_iter().collect()
    }

    pub(crate) fn is_locked(&self, display_id: u16) -> bool {
        self.locked_since.contains_key(&display_id)
    }

    pub(crate) fn unlock(&mut self, display_id: u16) {
        self.locked_since.remove(&display_id);
    }

    /// 锁死指定屏幕的 P 帧发送，并按 150ms 节流判定是否应立即请求新 IDR。
    pub(crate) fn lock_and_should_request_idr(&mut self, display_id: u16, now: Instant) -> bool {
        self.locked_since.entry(display_id).or_insert(now);
        let should_fire = self
            .last_idr_fire
            .get(&display_id)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= IDR_CALLBACK_THROTTLE);
        if should_fire {
            self.last_idr_fire.insert(display_id, now);
        }
        should_fire
    }

    /// 在屏幕已处于锁死丢 P 帧期间检查是否到达 350ms 周期催促时刻。
    pub(crate) fn should_remind_locked_idr(&mut self, display_id: u16, now: Instant) -> bool {
        if !self.is_locked(display_id) {
            return false;
        }
        let due = self
            .last_idr_fire
            .get(&display_id)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= IDR_REMINDER_INTERVAL);
        if due {
            self.last_idr_fire.insert(display_id, now);
        }
        due
    }
}

/// 接收侧 `nndesk-media` 15KiB 分片重组与丢片锁死 P 帧至 IDR 自愈状态机（纯内存确定性可测）。
#[derive(Default)]
pub struct WebRtcVideoRxGate {
    reassembler: WebRtcReassembler,
    msg_display_hint: HashMap<u32, u16>,
    locked_displays: HashMap<u16, Instant>,
    last_seq_by_display: HashMap<u16, u64>,
    last_active_display: Option<u16>,
}

/// 接收侧喂入单个 `nndesk-media` 分片后的处理结果。
#[derive(Debug, Eq, PartialEq)]
pub enum VideoChunkFeedOutcome {
    /// 分片尚在等待同帧其余分片，或已被 P 帧锁死门禁静默拦截。
    BufferedOrLocked { request_idr_for: Option<u16> },
    /// 完整重组并通过参考链完整性校验的视频帧（附带可选的另一屏幕缺片补救 IDR 请求）。
    Frame {
        frame: IncomingVideoFrame,
        request_idr_for: Option<u16>,
    },
    /// 完整重组的音频/Datagram 包。
    Datagram(DatagramPacket),
}

impl WebRtcVideoRxGate {
    /// 创建空的接收侧媒体分片重组与参考链自愈门禁。
    pub fn new() -> Self {
        Self::default()
    }

    /// 查询指定屏幕当前是否因丢片处于“锁死 P 帧等待 IDR”状态。
    pub fn is_display_locked(&self, display_id: u16) -> bool {
        self.locked_displays.contains_key(&display_id)
    }

    /// 显式将指定屏幕置入等待全新 IDR 的 P 帧锁死状态（如下游消费通道瞬时满载丢帧时保证参考链不花屏）。
    pub fn lock_display(&mut self, display_id: u16) {
        self.locked_displays.insert(display_id, Instant::now());
    }

    /// 喂入一条 `nndesk-media` 原始分片：自动识别首片 `display_id`、检测 `WebRtcReassembler` 丢片与序号缺口。
    pub fn feed_chunk(&mut self, chunk: &[u8]) -> Result<VideoChunkFeedOutcome, String> {
        let header = WebRtcChunkHeader::decode(chunk).map_err(|e| e.to_string())?;
        if header.kind == WebRtcChannelKind::Video
            && header.index == 0
            && chunk.len() >= WEBRTC_CHUNK_HEADER_SIZE + VIDEO_FRAME_HEADER_SIZE
            && let Ok(vh) = VideoFrameHeader::decode(
                &chunk
                    [WEBRTC_CHUNK_HEADER_SIZE..WEBRTC_CHUNK_HEADER_SIZE + VIDEO_FRAME_HEADER_SIZE],
            )
        {
            if self.msg_display_hint.len() >= 128 {
                self.msg_display_hint.clear();
            }
            self.msg_display_hint
                .insert(header.message_id, vh.display_id);
            self.last_active_display = Some(vh.display_id);
        }

        let assembled = self.reassembler.push(chunk).map_err(|e| e.to_string())?;
        let dropped_video = self.reassembler.take_dropped_for(WebRtcChannelKind::Video);
        let mut need_idr: Option<u16> = None;

        if dropped_video > 0 {
            let hinted = self
                .msg_display_hint
                .get(&header.message_id)
                .copied()
                .or(self.last_active_display)
                .unwrap_or(0);
            self.locked_displays.insert(hinted, Instant::now());
            need_idr = Some(hinted);
        }

        let Some((kind, full)) = assembled else {
            return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                request_idr_for: need_idr,
            });
        };

        match kind {
            WebRtcChannelKind::AudioDatagram => {
                let pkt = DatagramPacket::decode(&full).map_err(|e| e.to_string())?;
                Ok(VideoChunkFeedOutcome::Datagram(pkt))
            }
            WebRtcChannelKind::Video => {
                self.msg_display_hint.remove(&header.message_id);
                if full.len() < VIDEO_FRAME_HEADER_SIZE {
                    return Err("重组后的 WebRTC 视频消息不足 28 字节帧头".to_owned());
                }
                let vh = VideoFrameHeader::decode(&full[..VIDEO_FRAME_HEADER_SIZE])
                    .map_err(|e| e.to_string())?;
                let payload = full[VIDEO_FRAME_HEADER_SIZE..].to_vec();
                if payload.len() != vh.payload_len as usize {
                    return Err("重组后的 WebRTC 视频帧载荷长度与帧头不一致".to_owned());
                }
                let display_id = vh.display_id;
                self.last_active_display = Some(display_id);
                let is_kf = (vh.flags & FrameFlags::KEY_FRAME) != 0;

                if is_kf {
                    self.locked_displays.remove(&display_id);
                    if need_idr == Some(display_id) {
                        need_idr = None;
                    }
                    self.last_seq_by_display.insert(display_id, vh.frame_seq);
                    return Ok(VideoChunkFeedOutcome::Frame {
                        frame: IncomingVideoFrame {
                            header: vh,
                            payload,
                        },
                        request_idr_for: need_idr,
                    });
                }

                if self.locked_displays.contains_key(&display_id) {
                    return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                        request_idr_for: need_idr.or(Some(display_id)),
                    });
                }

                if let Some(&prev_seq) = self.last_seq_by_display.get(&display_id) {
                    if vh.frame_seq <= prev_seq {
                        return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                            request_idr_for: need_idr,
                        });
                    }
                    if vh.frame_seq > prev_seq.saturating_add(1) {
                        self.locked_displays.insert(display_id, Instant::now());
                        return Ok(VideoChunkFeedOutcome::BufferedOrLocked {
                            request_idr_for: Some(display_id),
                        });
                    }
                }
                self.last_seq_by_display.insert(display_id, vh.frame_seq);
                Ok(VideoChunkFeedOutcome::Frame {
                    frame: IncomingVideoFrame {
                        header: vh,
                        payload,
                    },
                    request_idr_for: need_idr,
                })
            }
            _ => Err("nndesk-media 收到非媒体类型分片".to_owned()),
        }
    }
}

/// 聚合 `str0m::stats::PeerStats` 真实提名 ICE 候选对 STUN RTT、通道 `Ping`/`Pong` 微秒 RTT 与实时 UDP 字节吞吐。
#[derive(Default)]
pub(crate) struct SharedIceStats {
    pub(crate) stats: PeerConnectionStats,
    pub(crate) jitter_ms: f32,
    last_rtt_ms_f32: f32,
    total_udp_tx_bytes: u64,
    total_udp_rx_bytes: u64,
    last_tx_bytes: u64,
    last_rx_bytes: u64,
    last_at: Option<Instant>,
}

impl SharedIceStats {
    /// 记录底层 ICE UDP 套接字真实发出的加密包字节数（覆盖 DataChannel / SCTP / DTLS 全流量）。
    pub(crate) fn record_udp_tx(&mut self, bytes: usize) {
        self.total_udp_tx_bytes = self.total_udp_tx_bytes.saturating_add(bytes as u64);
    }

    /// 记录底层 ICE UDP 套接字真实收到的加密包字节数并补填远端路径分类。
    pub(crate) fn record_udp_rx(&mut self, bytes: usize, source: SocketAddr) {
        self.total_udp_rx_bytes = self.total_udp_rx_bytes.saturating_add(bytes as u64);
        if self.stats.path_kind == TransportPathKind::Connecting {
            self.stats.path_kind = classify_ip_path_kind(source.ip());
            self.stats.remote_addr = Some(format_display_ip(source.ip()));
        }
    }

    /// 按当前时间窗口刷新上下行码率（kbps），供 `stats_with_jitter()` 按需读取与 `PeerStats` 定时刷新共用。
    pub(crate) fn refresh_bitrates(&mut self, now: Instant) {
        if let Some(prev_at) = self.last_at {
            let dt = now.saturating_duration_since(prev_at).as_secs_f64();
            if dt >= 0.05 {
                let dtx = self.total_udp_tx_bytes.saturating_sub(self.last_tx_bytes);
                let drx = self.total_udp_rx_bytes.saturating_sub(self.last_rx_bytes);
                self.stats.tx_bitrate_kbps = ((dtx as f64 * 8.0 / 1000.0) / dt).round() as u32;
                self.stats.rx_bitrate_kbps = ((drx as f64 * 8.0 / 1000.0) / dt).round() as u32;
                self.last_tx_bytes = self.total_udp_tx_bytes;
                self.last_rx_bytes = self.total_udp_rx_bytes;
                self.last_at = Some(now);
            }
        } else {
            self.last_tx_bytes = self.total_udp_tx_bytes;
            self.last_rx_bytes = self.total_udp_rx_bytes;
            self.last_at = Some(now);
        }
    }

    /// 吸收 `str0m` `Event::PeerStats` 提名 ICE 候选对统计：本机 `<1ms` 环回/局域网 STUN RTT
    /// 在 `responses_received > 0` 时保底映射为 `1ms`，绝不用 `Duration::ZERO` 覆盖已测得的 `Pong` RTT。
    pub(crate) fn observe_peer_stats(
        &mut self,
        ps: &PeerStats,
        fallback_remote: Option<SocketAddr>,
    ) {
        let pair_remote = ps
            .selected_candidate_pair
            .as_ref()
            .map(|p| p.remote.addr)
            .or(fallback_remote);
        if let Some(sa) = pair_remote {
            self.stats.path_kind = classify_ip_path_kind(sa.ip());
            self.stats.remote_addr = Some(format_display_ip(sa.ip()));
        }
        let measured_rtt = ps
            .selected_candidate_pair
            .as_ref()
            .and_then(|p| {
                if p.responses_received > 0 {
                    p.current_round_trip_time
                        .map(|d| d.max(Duration::from_micros(1)))
                } else {
                    p.current_round_trip_time.filter(|d| !d.is_zero())
                }
            })
            .or_else(|| ps.rtt.filter(|d| !d.is_zero()));
        if let Some(rtt) = measured_rtt {
            let rtt_f32 = duration_to_millis_f32(rtt);
            self.jitter_ms = smooth_rtt_jitter_ms(self.jitter_ms, self.last_rtt_ms_f32, rtt_f32);
            self.last_rtt_ms_f32 = rtt_f32;
            self.stats.rtt_ms = duration_to_ceil_millis_u32(rtt).max(1);
        }
        if let Some(loss) = ps.egress_loss_fraction {
            self.stats.packet_loss_pct = (loss * 100.0).clamp(0.0, 100.0);
        }
        self.total_udp_tx_bytes = self.total_udp_tx_bytes.max(ps.peer_bytes_tx);
        self.total_udp_rx_bytes = self.total_udp_rx_bytes.max(ps.peer_bytes_rx);
        self.refresh_bitrates(ps.timestamp);
    }

    /// 吸收 `nndesk-ctrl` DataChannel `Ping`/`Pong` 微秒级往返样本，实时刷新 `stats.rtt_ms` 与平滑抖动。
    pub(crate) fn observe_ping_rtt(&mut self, rtt_us: u64, fallback_remote: Option<SocketAddr>) {
        let rtt = Duration::from_micros(rtt_us.max(1));
        let rtt_f32 = duration_to_millis_f32(rtt);
        self.jitter_ms = smooth_rtt_jitter_ms(self.jitter_ms, self.last_rtt_ms_f32, rtt_f32);
        self.last_rtt_ms_f32 = rtt_f32;
        self.stats.rtt_ms = duration_to_ceil_millis_u32(rtt).max(1);
        if let Some(sa) = fallback_remote {
            self.stats.path_kind = classify_ip_path_kind(sa.ip());
            if self.stats.remote_addr.is_none() {
                self.stats.remote_addr = Some(format_display_ip(sa.ip()));
            }
        }
        self.refresh_bitrates(Instant::now());
    }
}
