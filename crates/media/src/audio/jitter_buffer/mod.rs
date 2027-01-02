//! 自适应音频抗抖动缓冲（`AdaptiveJitterBuffer`）与 5ms 线性交叉淡入淡出防爆音引擎（Declick）：
//! 固定 64 槽位 O(1) 序号环形重排窗口 + 定长循环 `PcmSampleRing` + 模块化 `JitterTimingState`。
//!
//! @author kongweiguang

mod playout;
mod ring;
mod timing;
mod types;

use nndesk_session_core::AppError;

pub use self::types::{
    DECLICK_CROSSFADE_MS, DEFAULT_INITIAL_TARGET_MS, DEFAULT_MAX_BUFFER_MS, DEFAULT_MAX_TARGET_MS,
    DEFAULT_MIN_TARGET_MS, DEFAULT_PREBUFFER_MS, DEFAULT_TRIM_TARGET_MS, JitterBufferStats,
    JitterPacketDecoder, MAX_CONSECUTIVE_PLC,
};
use self::{
    ring::{MAX_REORDER_WINDOW_PACKETS, PcmSampleRing, ReorderPacketRing, RingInsertResult},
    timing::JitterTimingState,
    types::RestartProbe,
};
use super::monotonic_now_us;

const SEQ_RESET_THRESHOLD: i32 = 120;
const RESTART_GAP_US: u64 = 300_000;
const TRIM_HEADROOM_MS: usize = 60;
const TRIM_FLOOR_MS: usize = 120;

/// 零堆分配自适应抗抖动缓冲与 5ms 交叉淡入淡出防爆音器。
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    fade_frames: usize,
    callback_quantum_frames: usize,
    default_frame_samples_per_ch: usize,
    timing: JitterTimingState,
    reorder_ring: ReorderPacketRing,
    pcm_ring: PcmSampleRing,
    generation: Option<u64>,
    expected_seq: Option<i64>,
    restart_probe: Option<RestartProbe>,
    playing: bool,
    in_sustained_underrun: bool,
    consecutive_plc: usize,
    last_output_frame: Vec<f32>,
    underrun_fade_start: Vec<f32>,
    underrun_fade_pos: usize,
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    decode_scratch: Vec<f32>,
    trim_scratch: Vec<f32>,
    legacy_now_us: Option<u64>,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// 创建默认自适应抗抖动缓冲（初始 40ms / 下限 20ms+callback_margin / 上限 150ms / 5ms Declick）。
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::build(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_INITIAL_TARGET_MS,
            DEFAULT_MAX_TARGET_MS,
        )
    }

    /// 按自定义水位毫秒数创建抗抖动缓冲。
    pub fn with_watermarks(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        max_buffer_ms: usize,
        _trim_target_ms: usize,
    ) -> Self {
        let initial_ms = DEFAULT_INITIAL_TARGET_MS.max(prebuffer_ms);
        Self::build(
            sample_rate,
            channels,
            prebuffer_ms,
            initial_ms,
            max_buffer_ms.max(initial_ms),
        )
    }

    /// 内部构造器：一次性预分配全部环形槽位与 scratch。
    fn build(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        initial_ms: usize,
        max_ms: usize,
    ) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        let ch = channels.max(1);
        let fade_frames = ((sr * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let prebuffer_frames = ((sr * prebuffer_ms) / 1000).max(fade_frames);
        let min_target = prebuffer_frames.max((sr * DEFAULT_MIN_TARGET_MS) / 1000);
        let initial_target = ((sr * initial_ms) / 1000).max(min_target);
        let max_target = ((sr * max_ms) / 1000).max(initial_target);
        let default_frame = (sr * 10) / 1000;
        let capacity_frames = max_target + (sr * TRIM_FLOOR_MS) / 1000 + fade_frames * 4;
        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            fade_frames,
            callback_quantum_frames: 0,
            default_frame_samples_per_ch: default_frame,
            timing: JitterTimingState::new(sr as u32, min_target, initial_target, max_target),
            reorder_ring: ReorderPacketRing::new(sr as u32),
            pcm_ring: PcmSampleRing::with_min_capacity(capacity_frames * ch),
            generation: None,
            expected_seq: None,
            restart_probe: None,
            playing: false,
            in_sustained_underrun: false,
            consecutive_plc: 0,
            last_output_frame: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_pos: fade_frames,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            decode_scratch: Vec::with_capacity(default_frame * ch * 2),
            trim_scratch: vec![0.0; fade_frames * ch],
            legacy_now_us: None,
            stats: JitterBufferStats::default(),
        }
    }

    /// 返回累计统计快照。
    pub const fn stats(&self) -> JitterBufferStats {
        self.stats
    }

    /// 返回 5ms Declick 淡入淡出窗口帧数。
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// 返回已解码 PCM 缓冲帧数。
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm_ring.len() / self.channels
    }

    /// 返回重排窗口与已解码 PCM 合计可用帧数。
    pub fn total_queued_frames(&self) -> usize {
        self.buffered_pcm_frames() + self.reorder_ring.total_frames()
    }

    /// 返回当前自适应目标延迟帧数。
    pub const fn target_delay_frames(&self) -> usize {
        self.timing.target_frames
    }

    /// 返回当前自适应目标延迟毫秒数。
    pub fn target_delay_ms(&self) -> f32 {
        (self.timing.target_frames as f64 * 1000.0 / f64::from(self.sample_rate)) as f32
    }

    /// 返回估计到达抖动毫秒数。
    pub fn jitter_ms(&self) -> f32 {
        (self.timing.jitter_us / 1000.0) as f32
    }

    /// 返回硬件回调量子余量帧数。
    pub const fn callback_quantum_frames(&self) -> usize {
        self.callback_quantum_frames
    }

    /// 返回自适应超限裁剪阈值帧数。
    pub fn upper_trim_frames(&self) -> usize {
        let sr = self.sample_rate as usize;
        (self.timing.target_frames + (sr * TRIM_HEADROOM_MS) / 1000)
            .max((sr * TRIM_FLOOR_MS) / 1000)
            .max(self.timing.target_frames + self.fade_frames * 2)
    }

    /// 更新硬件回调量子余量并重算起播时间锚点。
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.callback_quantum_frames = frames_48k;
        let sr = self.sample_rate as usize;
        let t = &mut self.timing;
        t.min_target_frames = self
            .prebuffer_frames
            .max((sr * DEFAULT_MIN_TARGET_MS) / 1000 + frames_48k);
        t.initial_target_frames =
            ((sr * DEFAULT_INITIAL_TARGET_MS) / 1000).max(t.min_target_frames);
        t.max_target_frames = t
            .max_target_frames
            .max(t.initial_target_frames)
            .max(t.min_target_frames);
        t.target_frames = t
            .target_frames
            .clamp(t.min_target_frames, t.max_target_frames);
        t.recompute_anchor_playout();
    }

    /// 返回是否处于播放态。
    pub const fn is_playing(&self) -> bool {
        self.playing
    }

    /// 返回是否处于持续欠载静音等待恢复态。
    pub const fn is_in_sustained_underrun(&self) -> bool {
        self.in_sustained_underrun
    }

    /// 推入一包到达的网络音频帧（使用单调时钟）。
    pub fn push_packet<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, monotonic_now_us(), None, decoder)
    }

    /// 推入一包带显式到达微秒时间戳的网络音频帧。
    pub fn push_packet_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, None, decoder)
    }

    /// 推入带显式 stream generation 的网络音频帧。
    pub fn push_packet_with_generation_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, Some(generation), decoder)
    }

    fn push_packet_internal<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: Option<u64>,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if payload.is_empty() {
            return Ok(());
        }
        self.stats.received_packets += 1;
        if frame_ms == 0
            || frame_ms > 20
            || decoder.validate_packet_duration(payload, frame_ms).is_err()
        {
            self.stats.decode_errors += 1;
            return Ok(());
        }
        if let Some(next_gen) = generation {
            let changed = self.generation != Some(next_gen);
            self.generation = Some(next_gen);
            if changed && self.timing.anchor_raw_seq.is_some() {
                self.begin_stream(seq, now_us, decoder, true);
                return self.enqueue_packet(i64::from(seq), frame_ms, payload, now_us, decoder);
            }
        }
        if self.restart_probe.is_some() {
            let is_cont = self
                .restart_probe
                .as_ref()
                .is_some_and(|p| seq == p.raw_seq.wrapping_add(1));
            if is_cont && self.timing.anchor_raw_seq.is_some() {
                if let Some(probe) = self.restart_probe.take() {
                    if !probe.allow_legacy_confirmation {
                        self.stats.late_dropped_packets += 2;
                        return Ok(());
                    }
                    self.begin_stream(probe.raw_seq, probe.arrival_us, decoder, true);
                    self.enqueue_packet(
                        i64::from(probe.raw_seq),
                        probe.frame_ms,
                        probe.payload(),
                        probe.arrival_us,
                        decoder,
                    )?;
                }
            } else if let Some(prev_raw) = self.timing.anchor_raw_seq {
                let delta = seq.wrapping_sub(prev_raw) as i32;
                if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
                    self.restart_probe = None;
                    self.stats.late_dropped_packets += 1;
                }
            }
        }
        let Some(prev_raw) = self.timing.anchor_raw_seq else {
            self.begin_stream(seq, now_us, decoder, false);
            return self.enqueue_packet(i64::from(seq), frame_ms, payload, now_us, decoder);
        };
        let delta = seq.wrapping_sub(prev_raw) as i32;
        let candidate = self.timing.anchor_unwrapped + i64::from(delta);
        let expected = self.expected_seq.unwrap_or(self.timing.anchor_unwrapped);
        if delta < 0
            && (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta)
            && candidate < expected - MAX_REORDER_WINDOW_PACKETS as i64
        {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            self.restart_probe = Some(RestartProbe::new(seq, frame_ms, payload, now_us, false));
            return Ok(());
        }
        let unwrapped = if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            if delta > 0 {
                self.timing.anchor_raw_seq = Some(seq);
                self.timing.anchor_unwrapped = candidate;
            }
            candidate
        } else if candidate < expected - MAX_REORDER_WINDOW_PACKETS as i64 {
            if now_us.saturating_sub(self.timing.last_packet_arrival_us) >= RESTART_GAP_US {
                if self.restart_probe.take().is_some() {
                    self.stats.late_dropped_packets += 1;
                }
                self.begin_stream(seq, now_us, decoder, true);
                return self.enqueue_packet(i64::from(seq), frame_ms, payload, now_us, decoder);
            }
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            self.restart_probe = Some(RestartProbe::new(seq, frame_ms, payload, now_us, true));
            return Ok(());
        } else {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            if delta > 0 {
                self.timing.anchor_raw_seq = Some(seq);
                self.timing.anchor_unwrapped = candidate;
            }
            candidate
        };
        if let Some(exp) = self.expected_seq
            && unwrapped < exp
        {
            if !self.playing
                && self.buffered_pcm_frames() == 0
                && exp - unwrapped <= MAX_REORDER_WINDOW_PACKETS as i64
            {
                self.expected_seq = Some(unwrapped);
                self.timing.stream_anchor_seq = self.timing.stream_anchor_seq.min(unwrapped);
            } else {
                self.stats.late_dropped_packets += 1;
                self.timing.note_instability(now_us, 5);
                return Ok(());
            }
        }
        if self.in_sustained_underrun {
            if let Some(exp) = self.expected_seq
                && unwrapped > exp
            {
                self.expected_seq = Some(unwrapped);
                self.reorder_ring.retain_ge(unwrapped);
            }
            self.in_sustained_underrun = false;
            self.consecutive_plc = 0;
            self.resume_fade_start
                .copy_from_slice(&self.last_output_frame);
            self.resume_fade_pos = 0;
        } else if !self.playing
            && self.pcm_ring.is_empty()
            && self.reorder_ring.is_empty()
            && let Some(exp) = self.expected_seq
            && unwrapped > exp
        {
            self.expected_seq = Some(unwrapped);
        }
        self.enqueue_packet(unwrapped, frame_ms, payload, now_us, decoder)
    }

    fn enqueue_packet<D: JitterPacketDecoder>(
        &mut self,
        unwrapped: i64,
        frame_ms: u8,
        payload: &[u8],
        arrival_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if frame_ms > 0 {
            self.default_frame_samples_per_ch =
                ((self.sample_rate as usize) * usize::from(frame_ms) / 1000).max(1);
            self.timing.frame_duration_us = u64::from(frame_ms) * 1000;
        }
        self.timing.last_packet_arrival_us = arrival_us;
        self.timing
            .update_jitter_and_target(unwrapped, arrival_us, arrival_us);
        if self.expected_seq.is_some_and(|exp| unwrapped != exp) {
            self.stats.reordered_packets += 1;
        }
        if matches!(
            self.reorder_ring
                .insert(unwrapped, frame_ms, payload, self.expected_seq),
            RingInsertResult::InsertedEvictedFuture | RingInsertResult::DroppedTooFar
        ) {
            self.stats.late_dropped_packets += 1;
        }
        if self.playing || self.total_queued_frames() >= self.timing.target_frames {
            self.drain_in_order(decoder)?;
            self.trim_overrun_with_crossfade();
        }
        Ok(())
    }

    /// 旧版拉取式弹出交错 `f32` 播放样本填充整个 `dst`。
    pub fn pop_samples<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if requested_frames == 0 {
            dst.fill(0.0);
            return Ok(());
        }
        let start_now = self.legacy_now_us.unwrap_or(self.timing.anchor_playout_us);
        let mut produced = 0usize;
        while produced < requested_frames {
            let now_us = start_now.saturating_add(
                (produced as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
            );
            let written = self.pop_available_at(&mut dst[produced * ch..], now_us, decoder)?;
            if written == 0 {
                break;
            }
            produced += written;
        }
        if produced * ch < dst.len() {
            dst[produced * ch..].fill(0.0);
        }
        self.legacy_now_us = Some(start_now.saturating_add(
            (requested_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
        ));
        Ok(())
    }

    /// 从抖动缓冲弹出当前可立即播放的样本（使用单调时钟）。
    pub fn pop_available<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        self.pop_available_at(dst, monotonic_now_us(), decoder)
    }

    /// 重置或初始化流时间轴与全部缓冲状态。
    fn begin_stream<D: JitterPacketDecoder>(
        &mut self,
        raw_seq: u32,
        arrival_us: u64,
        decoder: &mut D,
        is_restart: bool,
    ) {
        if is_restart {
            self.stats.sequence_resets += 1;
            decoder.reset();
            self.last_output_frame.fill(0.0);
        }
        self.expected_seq = Some(self.timing.reset_stream(raw_seq, arrival_us));
        self.reorder_ring.clear();
        self.pcm_ring.clear();
        self.restart_probe = None;
        self.playing = false;
        self.in_sustained_underrun = false;
        self.consecutive_plc = 0;
        self.legacy_now_us = None;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = self.fade_frames;
        self.resume_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.resume_fade_pos = self.fade_frames;
        self.default_frame_samples_per_ch = (self.sample_rate as usize * 10) / 1000;
    }
}
