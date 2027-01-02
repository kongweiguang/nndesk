//! 编码帧与无损静帧的统一打标、光标边界原子发布、通道投递与尺寸形状跟踪辅助函数。
//!
//! @author kongweiguang

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crossbeam_channel::{Sender, TrySendError};
use nndesk_application::ports::media::{EncodedFrame, EncodedPacketMeta, EncoderConfig};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

use super::counters::SharedHostCounters;
use crate::pipeline::cursor_mailbox::CursorModeControl;

/// 编码产物投递输入上下文（消除 CPU 与 VRAM 管线重复打标逻辑）。
pub(crate) struct PacketDispatchInput<'a> {
    pub(crate) codec: VideoCodecKind,
    pub(crate) display_id: u16,
    pub(crate) capture_timestamp_us: u64,
    pub(crate) meta: EncodedPacketMeta,
    pub(crate) is_keepalive: bool,
    pub(crate) payload: Vec<u8>,
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) cursor_mode: Option<&'a CursorModeControl>,
    pub(crate) encoded_tx: &'a Sender<EncodedFrame>,
    pub(crate) counters: &'a SharedHostCounters,
}

/// 编码产物投递结果。
pub(crate) enum PacketDispatchOutcome {
    Sent,
    StaleEpochNeedsIdr,
    ChannelFullNeedsIdr,
    Disconnected,
}

/// 统一构建 28 字节 `VideoFrameHeader`、更新计数器并投递输出队列。
pub(crate) fn dispatch_encoded_packet(
    frame_seq: &mut u64,
    pending_idr_reencode: &mut bool,
    non_kf_attempts: &mut u8,
    input: PacketDispatchInput<'_>,
) -> PacketDispatchOutcome {
    let _epoch_guard = input
        .cursor_mode
        .and_then(|control| control.lock_epoch(input.cursor_capture_epoch));
    if input.cursor_mode.is_some() && _epoch_guard.is_none() {
        return PacketDispatchOutcome::StaleEpochNeedsIdr;
    }

    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if input.meta.is_keyframe {
        flags = flags.with(FrameFlags::KEY_FRAME);
        input.counters.keyframes.fetch_add(1, Ordering::Relaxed);
    } else if input.is_keepalive {
        flags = flags.with(FrameFlags::STILL_KEEPALIVE);
        input
            .counters
            .keepalive_frames
            .fetch_add(1, Ordering::Relaxed);
    }
    if input.meta.is_hdr10 {
        flags = flags.with(FrameFlags::HDR10);
    }
    if input.meta.is_chroma_444 {
        flags = flags.with(FrameFlags::CHROMA_444);
    }
    let encoded_frame_seq = *frame_seq;
    let header = VideoFrameHeader::new(
        encoded_frame_seq,
        input.capture_timestamp_us,
        input.display_id,
        WireVideoCodec::from_domain(input.codec),
        flags,
        input.payload.len() as u32,
    )
    .with_encode_time_us(input.meta.encode_time_us);

    *frame_seq = frame_seq.saturating_add(1);
    input
        .counters
        .next_frame_seq
        .store(*frame_seq, Ordering::Release);
    input
        .counters
        .last_encode_time_us
        .store(input.meta.encode_time_us, Ordering::Relaxed);
    input
        .counters
        .encoded_frames
        .fetch_add(1, Ordering::Relaxed);

    let queue_has_capacity = input
        .encoded_tx
        .capacity()
        .is_none_or(|capacity| input.encoded_tx.len() < capacity);
    if queue_has_capacity && let Some(control) = input.cursor_mode {
        control
            .boundary()
            .publish_encoded(input.cursor_capture_epoch, encoded_frame_seq);
    }

    match input.encoded_tx.try_send(EncodedFrame {
        header,
        payload: input.payload,
    }) {
        Ok(()) => {
            if input.meta.is_keyframe {
                *pending_idr_reencode = false;
                *non_kf_attempts = 0;
            } else if *pending_idr_reencode {
                *non_kf_attempts = non_kf_attempts.saturating_add(1);
                if *non_kf_attempts >= 3 {
                    *pending_idr_reencode = false;
                    *non_kf_attempts = 0;
                }
            }
            PacketDispatchOutcome::Sent
        }
        Err(TrySendError::Full(_)) => {
            input
                .counters
                .dropped_encoded_packets
                .fetch_add(1, Ordering::Relaxed);
            *pending_idr_reencode = true;
            *non_kf_attempts = 0;
            PacketDispatchOutcome::ChannelFullNeedsIdr
        }
        Err(TrySendError::Disconnected(_)) => PacketDispatchOutcome::Disconnected,
    }
}

/// 无损静帧投递输入上下文。
pub(crate) struct LosslessStillDispatchInput<'a> {
    pub(crate) codec: VideoCodecKind,
    pub(crate) display_id: u16,
    pub(crate) capture_timestamp_us: u64,
    pub(crate) payload: Vec<u8>,
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) cursor_mode: Option<&'a CursorModeControl>,
    pub(crate) encoded_tx: &'a Sender<EncodedFrame>,
    pub(crate) counters: &'a SharedHostCounters,
}

/// 投递非参考无损静帧补帧（`FrameFlags::LOSSLESS_STILL`，不推进 `frame_seq`）。
pub(crate) fn dispatch_lossless_still_packet(
    input: LosslessStillDispatchInput<'_>,
) -> PacketDispatchOutcome {
    let _epoch_guard = input
        .cursor_mode
        .and_then(|control| control.lock_epoch(input.cursor_capture_epoch));
    if input.cursor_mode.is_some() && _epoch_guard.is_none() {
        return PacketDispatchOutcome::StaleEpochNeedsIdr;
    }
    let still_seq = input.counters.next_frame_seq.load(Ordering::Acquire).max(1);
    let flags = FrameFlags::empty()
        .with(FrameFlags::END_OF_ACCESS_UNIT)
        .with(FrameFlags::LOSSLESS_STILL);
    let header = VideoFrameHeader::new(
        still_seq,
        input.capture_timestamp_us,
        input.display_id,
        WireVideoCodec::from_domain(input.codec),
        flags,
        input.payload.len() as u32,
    );
    match input.encoded_tx.try_send(EncodedFrame {
        header,
        payload: input.payload,
    }) {
        Ok(()) => PacketDispatchOutcome::Sent,
        Err(TrySendError::Full(_)) => PacketDispatchOutcome::ChannelFullNeedsIdr,
        Err(TrySendError::Disconnected(_)) => PacketDispatchOutcome::Disconnected,
    }
}

/// 编码管线结构签名（分辨率/色度/位深）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderPipelineShape {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chroma: nndesk_domain::ChromaSubsampling,
    pub(crate) color_depth: nndesk_domain::ColorDepth,
}

impl EncoderPipelineShape {
    /// 从编码器配置提取结构签名。
    pub(crate) fn from_config(cfg: &EncoderConfig) -> Self {
        Self {
            width: cfg.width,
            height: cfg.height,
            chroma: cfg.chroma,
            color_depth: cfg.color_depth,
        }
    }
}

/// 对齐实测采集帧尺寸并检测流中分辨率跳变，同步更新 `last_pipeline_shape`。
pub(crate) fn track_captured_dimensions(
    captured_dimensions: &mut Option<(u32, u32)>,
    last_pipeline_shape: &mut Option<EncoderPipelineShape>,
    raw_width: u32,
    raw_height: u32,
) -> bool {
    let aligned = ((raw_width & !1).max(2), (raw_height & !1).max(2));
    let mid_stream_changed = captured_dimensions.is_some_and(|prev| prev != aligned);
    *captured_dimensions = Some(aligned);
    if let Some(shape) = last_pipeline_shape {
        shape.width = aligned.0;
        shape.height = aligned.1;
    }
    mid_stream_changed
}

/// 用当前活跃采集尺寸覆写外部 `Reconfigure` 的协商宽高，防止 ABR 把新分辨率打回旧值。
pub(crate) fn pin_reconfigure_to_captured_dimensions(
    cfg: &mut EncoderConfig,
    captured_dimensions: Option<(u32, u32)>,
) {
    if let Some((cap_w, cap_h)) = captured_dimensions {
        cfg.width = cap_w;
        cfg.height = cap_h;
    }
}

/// 按目标帧间隔分片睡眠限速，以 4ms 短片循环响应 `stop_flag` 与控制指令。
pub(crate) fn sleep_for_frame_pacing<C>(
    tick_start: Instant,
    frame_interval: Duration,
    stop_flag: &AtomicBool,
    cmd_rx: &crossbeam_channel::Receiver<C>,
) {
    while !stop_flag.load(Ordering::Acquire) && cmd_rx.is_empty() {
        let elapsed = tick_start.elapsed();
        if elapsed >= frame_interval {
            break;
        }
        std::thread::sleep((frame_interval - elapsed).min(Duration::from_millis(4)));
    }
}

/// 根据目标帧率计算期望帧间隔（限制在 1..=240 Hz）。
pub(crate) fn target_frame_interval(target_fps: u16) -> Duration {
    Duration::from_micros(1_000_000 / u64::from(target_fps.clamp(1, 240)))
}
