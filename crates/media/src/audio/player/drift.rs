//! 过滤型音频时钟漂移控制器（`PlaybackDriftController`）与播放解码流水线（`PlaybackPipeline`）。
//!
//! @author kongweiguang

use nndesk_session_core::{AppError, ports::media::AudioFrame};

use crate::audio::{
    AdaptiveJitterBuffer, JitterBufferStats, MAX_CATCHUP_DRIFT_PPM, MAX_STEADY_DRIFT_PPM,
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, SpscProducer, StatefulResampler,
    monotonic_now_us, opus_codec::PlayerPacketDecoder,
};

/// 48kHz 到非标准声卡采样率重采样每次拉取的步进帧数（5ms）。
const RESAMPLE_PULL_FRAMES_48K: usize = 240;

/// 过滤型时钟漂移控制器：依据总缓冲占用误差输出平滑 ppm 补偿。
pub struct PlaybackDriftController {
    target_frames: f64,
    filtered_error_frames: f64,
    integral_ppm: f64,
    last_update_us: Option<u64>,
    last_ppm: f64,
}

impl PlaybackDriftController {
    /// 按目标缓冲占用帧数创建漂移控制器。
    pub fn new(target_frames: f64) -> Self {
        Self {
            target_frames: target_frames.max(1.0),
            filtered_error_frames: 0.0,
            integral_ppm: 0.0,
            last_update_us: None,
            last_ppm: 0.0,
        }
    }

    /// 更新目标环形缓冲占用帧数。
    pub fn set_target_frames(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(1.0);
    }

    /// 返回目标环形缓冲占用帧数。
    pub fn target_frames(&self) -> f64 {
        self.target_frames
    }

    /// 返回最近一次输出的漂移补偿值（ppm）。
    pub fn current_ppm(&self) -> f64 {
        self.last_ppm
    }

    /// 输入当前缓冲占用帧数与单调时间戳，返回平滑 ppm 补偿值。
    pub fn update(&mut self, now_us: u64, occupancy_frames: f64) -> f64 {
        let dt_sec = match self.last_update_us {
            Some(prev) => ((now_us.saturating_sub(prev)) as f64 / 1_000_000.0).clamp(0.001, 0.25),
            None => 0.002,
        };
        self.last_update_us = Some(now_us);
        let error_frames = occupancy_frames - self.target_frames;
        let alpha = (dt_sec / 0.05).clamp(0.01, 0.5);
        self.filtered_error_frames += (error_frames - self.filtered_error_frames) * alpha;
        let filtered = self.filtered_error_frames;
        if filtered.abs() > 2.0 {
            self.integral_ppm = (self.integral_ppm + filtered * 0.1 * dt_sec)
                .clamp(-MAX_STEADY_DRIFT_PPM, MAX_STEADY_DRIFT_PPM);
        }
        let raw_ppm = self.integral_ppm + filtered;
        let limit = if filtered.abs() > 120.0 {
            MAX_CATCHUP_DRIFT_PPM
        } else {
            MAX_STEADY_DRIFT_PPM
        };
        let ppm = if raw_ppm.is_finite() {
            raw_ppm.clamp(-limit, limit)
        } else {
            0.0
        };
        self.last_ppm = ppm;
        ppm
    }
}

/// 解码/播放工作线程独占的流水线：自适应抖动缓冲 -> 真 Opus 解码 -> 有状态重采样。
pub struct PlaybackPipeline {
    jitter: AdaptiveJitterBuffer,
    decoder: PlayerPacketDecoder,
    resampler: StatefulResampler,
    dst_rate: u32,
    dst_channels: usize,
    src_rate: u32,
    src_channels: usize,
    pull_48k_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
}

impl PlaybackPipeline {
    /// 构建适配目标输出声卡采样率与声道数的流水线（预分配全部缓冲）。
    pub fn new(dst_rate: u32, dst_channels: usize) -> Result<Self, AppError> {
        let safe_rate = dst_rate.max(8_000);
        let safe_ch = dst_channels.max(1);
        let src_rate = STREAM_AUDIO_SAMPLE_RATE;
        let src_ch = usize::from(STREAM_AUDIO_CHANNELS);
        Ok(Self {
            jitter: AdaptiveJitterBuffer::new(src_rate, src_ch),
            decoder: PlayerPacketDecoder::new_stereo()?,
            resampler: StatefulResampler::new(src_rate, src_ch, safe_rate, safe_ch),
            dst_rate: safe_rate,
            dst_channels: safe_ch,
            src_rate,
            src_channels: src_ch,
            pull_48k_scratch: vec![0.0; RESAMPLE_PULL_FRAMES_48K * src_ch],
            resampled_scratch: Vec::with_capacity(RESAMPLE_PULL_FRAMES_48K * safe_ch * 2),
        })
    }

    /// 推入到达的网络音频包（使用进程单调时钟）。
    pub fn push_frame(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        self.push_frame_at(frame, monotonic_now_us())
    }

    /// 按显式到达时间推入网络音频包。
    pub fn push_frame_at(&mut self, frame: &AudioFrame, now_us: u64) -> Result<(), AppError> {
        self.jitter.push_packet_at(
            frame.seq,
            frame.frame_ms,
            &frame.payload,
            now_us,
            &mut self.decoder,
        )
    }

    /// 按显式 stream generation 推包。
    pub fn push_frame_with_generation_at(
        &mut self,
        frame: &AudioFrame,
        now_us: u64,
        generation: u64,
    ) -> Result<(), AppError> {
        self.jitter.push_packet_with_generation_at(
            frame.seq,
            frame.frame_ms,
            &frame.payload,
            now_us,
            generation,
            &mut self.decoder,
        )
    }

    /// 零拷贝按借用切片直接推入抖动缓冲（供无锁包环消费者调用，避免构造 `AudioFrame`）。
    pub(super) fn push_raw_packet_at(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: Option<u64>,
    ) -> Result<(), AppError> {
        match generation {
            Some(stream_gen) => self.jitter.push_packet_with_generation_at(
                seq,
                frame_ms,
                payload,
                now_us,
                stream_gen,
                &mut self.decoder,
            ),
            None => self
                .jitter
                .push_packet_at(seq, frame_ms, payload, now_us, &mut self.decoder),
        }
    }

    /// 更新抖动缓冲的硬件回调量子余量（48kHz 每声道帧数）。
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.jitter.set_callback_quantum_frames(frames_48k);
    }

    /// 返回抖动缓冲只读引用。
    pub fn jitter(&self) -> &AdaptiveJitterBuffer {
        &self.jitter
    }

    /// 返回当前抖动缓冲统计快照。
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.jitter.stats()
    }

    /// 将解码/重采样后的 PCM 泵入无锁环形缓冲。
    pub fn pump_into_ring(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_inner(ring, now_us, target_ring_frames, drift, 0, None)
    }

    /// 带显式 in-flight 回调帧数的泵送入口。
    pub fn pump_into_ring_with_inflight(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_inner(
            ring,
            now_us,
            target_ring_frames,
            drift,
            callback_inflight_frames,
            None,
        )
    }

    /// 使用硬件 consumed-frame 时钟泵送。
    pub fn pump_into_ring_at_playout(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        playout_now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_inner(
            ring,
            now_us,
            target_ring_frames,
            drift,
            callback_inflight_frames,
            Some(playout_now_us),
        )
    }

    fn pump_into_ring_inner(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
        playout_override: Option<u64>,
    ) -> Result<usize, AppError> {
        let dst_ch = self.dst_channels;
        let base_target_frames = target_ring_frames.max(1);
        let rate_ratio = self.dst_rate as f64 / self.src_rate as f64;
        let initial_occ = self.jitter.total_queued_frames() as f64 * rate_ratio
            + (ring.available_read() / dst_ch).saturating_add(callback_inflight_frames) as f64;
        let combined_target =
            base_target_frames as f64 + self.jitter.target_delay_frames() as f64 * rate_ratio;
        let excess_frames = (initial_occ - combined_target).max(0.0).ceil() as usize;
        let capacity_frames = (ring.stats().capacity() / dst_ch).max(1);
        let target_frames = base_target_frames
            .saturating_add(excess_frames)
            .min(capacity_frames);
        let mut pushed_total = 0usize;
        loop {
            let occ_frames = ring.available_read() / dst_ch;
            if occ_frames >= target_frames {
                break;
            }
            let want_in = ((target_frames - occ_frames)
                .saturating_mul(self.src_rate as usize)
                .div_ceil(self.dst_rate as usize))
            .clamp(1, RESAMPLE_PULL_FRAMES_48K);
            let playout_now_us = playout_override.unwrap_or_else(|| {
                let lag = (ring.available_read() / dst_ch).saturating_add(callback_inflight_frames);
                now_us.saturating_add(
                    (lag as u64).saturating_mul(1_000_000) / u64::from(self.dst_rate),
                )
            });
            let written = self.jitter.pop_available_at(
                &mut self.pull_48k_scratch[..want_in * self.src_channels],
                playout_now_us,
                &mut self.decoder,
            )?;
            if written == 0 {
                break;
            }
            self.resampler.process(
                &self.pull_48k_scratch[..written * self.src_channels],
                &mut self.resampled_scratch,
            );
            if self.resampled_scratch.is_empty() {
                break;
            }
            let pushed = ring.push_slice_frames(&self.resampled_scratch, dst_ch);
            pushed_total += pushed / dst_ch;
            if pushed < self.resampled_scratch.len() {
                break;
            }
        }
        let total_occ = self.jitter.total_queued_frames() as f64 * rate_ratio
            + ((ring.available_read() / dst_ch).saturating_add(callback_inflight_frames)) as f64;
        drift.set_target_frames(
            base_target_frames as f64 + self.jitter.target_delay_frames() as f64 * rate_ratio,
        );
        if !self.jitter.is_in_sustained_underrun() && (self.jitter.is_playing() || total_occ > 0.0)
        {
            let ppm = drift.update(now_us, total_occ);
            self.resampler
                .set_drift_ppm_capped(ppm, MAX_CATCHUP_DRIFT_PPM);
        }
        Ok(pushed_total)
    }
}

/// 计算目标环形缓冲占用帧数：至少 30ms 且覆盖两个最大硬件回调块。
pub(super) fn compute_target_ring_frames(dst_rate: u32, callback_frames_max: usize) -> usize {
    let sr = dst_rate.max(8_000) as usize;
    let cb_frames = callback_frames_max.max(512).min(sr / 4);
    let thirty_ms = (sr * 30) / 1000;
    cb_frames.saturating_mul(2).max(thirty_ms).max(1)
}
