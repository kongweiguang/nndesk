//! 主控端解码管线无锁统计计数器、指令队列追平合并与跨编解码器切换恢复状态（拆离自 `viewer_runner.rs` / `viewer_codec_switch.rs`）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    time::Instant,
};

use nndesk_application::ports::media::EncodedFrame;
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{FrameFlags, compute_frame_delay_ms};

/// 主控端解码管线运行统计快照（含单帧编码+解码微秒耗时，供 HUD 计算 `ms frm.`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub decoder_rebuilds: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_encode_time_us: u32,
    pub last_decode_time_us: u32,
    /// 最近一次成功解码时实际解码器的编码标准。
    pub active_codec: Option<VideoCodecKind>,
    /// 当前实际解码器是否运行在硬件加速路径。
    pub decoder_hardware: bool,
    /// 最近一帧成功解码确认的色度抽样。
    pub active_chroma: Option<ChromaSubsampling>,
    /// 最近一帧成功解码确认的色深（HDR10 为 Bit10）。
    pub active_color_depth: Option<ColorDepth>,
    /// 当前已安装解码线程的实际编码标准（可能早于首帧成功解码更新）。
    pub decoder_codec: Option<VideoCodecKind>,
    /// 当前运行器启动/重建时安装的硬件解码偏好。
    pub prefer_hardware: bool,
}

impl ViewerMediaStats {
    /// 计算最近一帧端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn frame_delay_ms(&self) -> f32 {
        compute_frame_delay_ms(self.last_encode_time_us, self.last_decode_time_us)
    }
}

/// 跨线程无锁解码统计计数器集合。
pub(crate) struct SharedViewerCounters {
    pub(crate) decoded_frames: AtomicU64,
    pub(crate) decode_errors: AtomicU64,
    pub(crate) decoder_rebuilds: AtomicU64,
    pub(crate) dropped_input_packets: AtomicU64,
    pub(crate) overwritten_decoded_frames: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) last_decode_time_us: AtomicU32,
    pub(crate) active_codec: AtomicU32,
    pub(crate) installed_codec: AtomicU32,
    pub(crate) decoder_hardware: AtomicBool,
    pub(crate) active_chroma: AtomicU32,
    pub(crate) active_hdr10: AtomicBool,
    pub(crate) prefer_hardware: AtomicBool,
}

impl SharedViewerCounters {
    /// 创建零初值的无锁主控端解码统计计数器集合。
    pub(crate) fn new(prefer_hardware: bool) -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            decoder_rebuilds: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            last_decode_time_us: AtomicU32::new(0),
            active_codec: AtomicU32::new(0),
            installed_codec: AtomicU32::new(0),
            decoder_hardware: AtomicBool::new(false),
            active_chroma: AtomicU32::new(0),
            active_hdr10: AtomicBool::new(false),
            prefer_hardware: AtomicBool::new(prefer_hardware),
        }
    }

    fn codec_to_u32(codec: VideoCodecKind) -> u32 {
        match codec {
            VideoCodecKind::H264 => 1,
            VideoCodecKind::Hevc => 2,
            VideoCodecKind::Av1 => 3,
        }
    }

    fn u32_to_codec(value: u32) -> Option<VideoCodecKind> {
        match value {
            1 => Some(VideoCodecKind::H264),
            2 => Some(VideoCodecKind::Hevc),
            3 => Some(VideoCodecKind::Av1),
            _ => None,
        }
    }

    /// 记录一帧实际解码成功后的编码器与帧头色彩真值。
    pub(crate) fn record_decoded_format(
        &self,
        codec: VideoCodecKind,
        decoder_hardware: bool,
        is_chroma_444: bool,
        is_hdr10: bool,
    ) {
        self.active_codec
            .store(Self::codec_to_u32(codec), Ordering::Release);
        self.decoder_hardware
            .store(decoder_hardware, Ordering::Release);
        self.active_chroma
            .store(if is_chroma_444 { 2 } else { 1 }, Ordering::Release);
        self.active_hdr10.store(is_hdr10, Ordering::Release);
    }

    /// 记录当前已安装到解码线程的编码器类型。
    pub(crate) fn record_installed_codec(&self, codec: Option<VideoCodecKind>) {
        self.installed_codec
            .store(codec.map_or(0, Self::codec_to_u32), Ordering::Release);
    }

    /// 采样一份当前时刻的无锁主控端统计快照。
    pub(crate) fn snapshot(&self) -> ViewerMediaStats {
        let active_codec = Self::u32_to_codec(self.active_codec.load(Ordering::Acquire));
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            decoder_rebuilds: self.decoder_rebuilds.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
            active_codec,
            decoder_codec: Self::u32_to_codec(self.installed_codec.load(Ordering::Acquire)),
            decoder_hardware: self.decoder_hardware.load(Ordering::Acquire),
            prefer_hardware: self.prefer_hardware.load(Ordering::Acquire),
            active_chroma: match self.active_chroma.load(Ordering::Acquire) {
                1 => Some(ChromaSubsampling::Yuv420),
                2 => Some(ChromaSubsampling::Yuv444),
                _ => None,
            },
            active_color_depth: active_codec.map(|_| {
                if self.active_hdr10.load(Ordering::Acquire) {
                    ColorDepth::Bit10
                } else {
                    ColorDepth::Bit8
                }
            }),
        }
    }
}

pub(crate) enum ViewerCommand {
    Packet(EncodedFrame),
    Flush,
    Stop,
}

/// 跨线程无锁暴露当前跨编解码器切换失败恢复态（`0 = 正常`，`1..=3 = 被阻断的目标编码`）。
pub(crate) struct SharedCodecSwitchState {
    blocked_codec: AtomicU8,
    switch_failures: AtomicU64,
}

impl SharedCodecSwitchState {
    pub(crate) fn new() -> Self {
        Self {
            blocked_codec: AtomicU8::new(0),
            switch_failures: AtomicU64::new(0),
        }
    }

    pub(crate) fn set_blocked(&self, codec: Option<VideoCodecKind>) {
        let code = match codec {
            None => 0,
            Some(VideoCodecKind::H264) => 1,
            Some(VideoCodecKind::Hevc) => 2,
            Some(VideoCodecKind::Av1) => 3,
        };
        self.blocked_codec.store(code, Ordering::Release);
    }

    pub(crate) fn record_failure(&self, codec: VideoCodecKind) {
        self.switch_failures.fetch_add(1, Ordering::Relaxed);
        self.set_blocked(Some(codec));
    }

    pub(crate) fn blocked_codec(&self) -> Option<VideoCodecKind> {
        match self.blocked_codec.load(Ordering::Acquire) {
            1 => Some(VideoCodecKind::H264),
            2 => Some(VideoCodecKind::Hevc),
            3 => Some(VideoCodecKind::Av1),
            _ => None,
        }
    }

    pub(crate) fn failure_count(&self) -> u64 {
        self.switch_failures.load(Ordering::Relaxed)
    }
}

/// 跨编解码器一致性检查结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodecSwitchOutcome {
    Ready { switched: bool },
    BlockedForeignPacket,
}

/// 解码线程本地跨协议切换退避追踪器。
#[derive(Default)]
pub(crate) struct CodecSwitchTracker {
    pub(crate) failed_target: Option<VideoCodecKind>,
    pub(crate) last_attempt_at: Option<Instant>,
}

impl CodecSwitchTracker {
    pub(crate) fn reset(&mut self, shared: &SharedCodecSwitchState) {
        self.failed_target = None;
        self.last_attempt_at = None;
        shared.set_blocked(None);
    }
}

/// 合并当前解码线程待处理指令队列，在严格不破坏 P 帧参考链的前提下实现 0ms 追平。
pub(crate) fn coalesce_pending_viewer_commands(pending: &mut VecDeque<ViewerCommand>) {
    if pending.len() <= 1 {
        return;
    }
    if pending.iter().any(|cmd| matches!(cmd, ViewerCommand::Stop)) {
        pending.clear();
        pending.push_back(ViewerCommand::Stop);
        return;
    }
    let start_offset = if let Some(last_flush) = pending
        .iter()
        .rposition(|cmd| matches!(cmd, ViewerCommand::Flush))
    {
        if last_flush > 0 {
            pending.drain(..last_flush);
        }
        1usize
    } else {
        0usize
    };
    if let Some(last_idr) = pending
        .iter()
        .enumerate()
        .skip(start_offset)
        .rev()
        .find_map(|(idx, cmd)| match cmd {
            ViewerCommand::Packet(pkt) if (pkt.header.flags & FrameFlags::KEY_FRAME) != 0 => {
                Some(idx)
            }
            _ => None,
        })
        && last_idr > start_offset
    {
        pending.drain(start_offset..last_idr);
    }
}
