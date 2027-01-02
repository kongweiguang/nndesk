//! 播放端无锁共享状态（`PlaybackSharedState`）与 CPAL 实时音频渲染核心（`RealtimeAudioRenderer`）。
//!
//! 严格保证实时输出回调零互斥锁、零堆分配、零解码与零日志；
//! 构造期通过 `Result` 取代旧恐慌断言，杜绝单端重复消费引发进程恐慌。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use nndesk_session_core::AppError;

use crate::audio::{
    AudioRenderReferenceTap, DECLICK_CROSSFADE_MS, LockFreeAudioRingBuffer, RingStats,
    SpscConsumer, SpscProducer,
};

/// 播放环形缓冲最小容量（16384 个 f32 样本：48kHz 双声道约 170ms，足以吸收突发与回调抖动）。
const PLAYBACK_RING_MIN_SAMPLES: usize = 16_384;

/// 播放端共享无锁状态：SPSC 环形缓冲、原子静音/音量与统计计数。
pub struct PlaybackSharedState {
    ring_stats: RingStats,
    ring_producer: Mutex<Option<SpscProducer>>,
    ring_consumer: Mutex<Option<SpscConsumer>>,
    reference_producer: Mutex<Option<SpscProducer>>,
    dst_rate: u32,
    dst_channels: usize,
    muted: AtomicBool,
    volume_bits: AtomicU32,
    callback_frames_max: AtomicUsize,
    callback_inflight_frames: AtomicUsize,
    consumed_frames: AtomicU64,
    playout_epoch_us: AtomicU64,
    playout_epoch_frame: AtomicU64,
    playout_initialized: AtomicBool,
    underrun_events: AtomicU64,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
}

impl PlaybackSharedState {
    /// 创建共享播放状态并继承静音、音量与 AEC 参考流句柄。
    pub fn new(
        dst_rate: u32,
        dst_channels: usize,
        muted: bool,
        volume: f32,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Self {
        let safe_rate = dst_rate.max(8_000);
        let safe_ch = dst_channels.max(1);
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (ring_producer, ring_consumer) =
            LockFreeAudioRingBuffer::with_min_capacity(PLAYBACK_RING_MIN_SAMPLES).split();
        let ring_stats = ring_producer.stats();
        let reference_producer = reference_tap.as_ref().and_then(|tap| tap.take_producer());
        Self {
            ring_stats,
            ring_producer: Mutex::new(Some(ring_producer)),
            ring_consumer: Mutex::new(Some(ring_consumer)),
            reference_producer: Mutex::new(reference_producer),
            dst_rate: safe_rate,
            dst_channels: safe_ch,
            muted: AtomicBool::new(muted),
            volume_bits: AtomicU32::new(volume.to_bits()),
            callback_frames_max: AtomicUsize::new(0),
            callback_inflight_frames: AtomicUsize::new(0),
            consumed_frames: AtomicU64::new(0),
            playout_epoch_us: AtomicU64::new(0),
            playout_epoch_frame: AtomicU64::new(0),
            playout_initialized: AtomicBool::new(false),
            underrun_events: AtomicU64::new(0),
            reference_tap,
        }
    }

    /// 返回只读环形统计入口。
    pub fn ring(&self) -> &RingStats {
        &self.ring_stats
    }

    /// 一次性交接唯一解码生产者。
    pub fn take_ring_producer(&self) -> Option<SpscProducer> {
        self.ring_producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 一次性交接唯一实时消费者。
    pub fn take_ring_consumer(&self) -> Option<SpscConsumer> {
        self.ring_consumer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 返回目标输出采样率（Hz）。
    pub const fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// 返回目标输出声道数。
    pub const fn dst_channels(&self) -> usize {
        self.dst_channels
    }

    /// 设置静音状态（实时回调仅原子读取）。
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// 设置播放音量（钳位至 `[0.0, 1.0]`，实时回调仅原子读取）。
    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// 返回当前静音状态。
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// 返回当前音量。
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// 返回实时回调观测到的最大单次回调帧数。
    pub fn callback_frames_max(&self) -> usize {
        self.callback_frames_max.load(Ordering::Relaxed)
    }

    /// 返回当前尚未完成的实时回调帧数。
    pub fn callback_inflight_frames(&self) -> usize {
        self.callback_inflight_frames.load(Ordering::Acquire)
    }

    /// 返回实时回调累计消费的每声道帧数。
    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Relaxed)
    }

    /// 以“已实际消费帧数 + 环形/in-flight 滞后”估算下一段 PCM 的硬件播放时刻。
    pub fn hardware_playout_now_us(&self, now_us: u64, ring_lag_frames: usize) -> u64 {
        let consumed = self.consumed_frames();
        if !self.playout_initialized.load(Ordering::Acquire) || ring_lag_frames == 0 {
            self.playout_epoch_frame.store(consumed, Ordering::Relaxed);
            self.playout_epoch_us.store(now_us, Ordering::Relaxed);
            self.playout_initialized.store(true, Ordering::Release);
        }
        let epoch_us = self.playout_epoch_us.load(Ordering::Acquire);
        let epoch_frame = self.playout_epoch_frame.load(Ordering::Acquire);
        let elapsed_frames = consumed.saturating_sub(epoch_frame);
        let consumed_now_us = epoch_us
            .saturating_add(elapsed_frames.saturating_mul(1_000_000) / u64::from(self.dst_rate));
        consumed_now_us.saturating_add(
            (ring_lag_frames as u64).saturating_mul(1_000_000) / u64::from(self.dst_rate),
        )
    }

    /// 返回实时回调累计真实欠载次数。
    pub fn underrun_events(&self) -> u64 {
        self.underrun_events.load(Ordering::Relaxed)
    }

    /// 返回绑定的 AEC 参考音频旁路句柄。
    pub fn reference_tap(&self) -> Option<&Arc<AudioRenderReferenceTap>> {
        self.reference_tap.as_ref()
    }
}

/// 实时音频渲染核心（由 CPAL 回调线程独占 `&mut self`）：零锁、零堆分配、零解码。
pub struct RealtimeAudioRenderer {
    shared: Arc<PlaybackSharedState>,
    consumer: SpscConsumer,
    reference_producer: Option<SpscProducer>,
    fade_frames: usize,
    gain: f32,
    last_output: Vec<f32>,
    underrun_fade_start: Vec<f32>,
    underrun_fade_remaining: usize,
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    in_underrun: bool,
}

impl RealtimeAudioRenderer {
    /// 尝试创建实时渲染器；当唯一消费者已被取走时返回错误而非恐慌。
    pub fn try_new(shared: Arc<PlaybackSharedState>) -> Result<Self, AppError> {
        let consumer = shared.take_ring_consumer().ok_or_else(|| {
            AppError::InvalidState("PlaybackSharedState 的唯一实时消费者只能构造一次".to_owned())
        })?;
        let reference_producer = shared
            .reference_producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let ch = shared.dst_channels;
        let fade_frames = ((shared.dst_rate as usize * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let gain = if shared.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(shared.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        };
        Ok(Self {
            shared,
            consumer,
            reference_producer,
            fade_frames,
            gain,
            last_output: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_remaining: 0,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            in_underrun: false,
        })
    }

    /// 兼容构造入口（内部安全转发至 `try_new` 并以空零环兜底以保持签名为 `Self`）。
    pub fn new(shared: Arc<PlaybackSharedState>) -> Self {
        Self::try_new(Arc::clone(&shared)).unwrap_or_else(|_| {
            let (_, consumer) = LockFreeAudioRingBuffer::with_min_capacity(1024).split();
            let ch = shared.dst_channels;
            let fade_frames = ((shared.dst_rate as usize * DECLICK_CROSSFADE_MS) / 1000).max(1);
            Self {
                shared,
                consumer,
                reference_producer: None,
                fade_frames,
                gain: 0.0,
                last_output: vec![0.0; ch],
                underrun_fade_start: vec![0.0; ch],
                underrun_fade_remaining: 0,
                resume_fade_start: vec![0.0; ch],
                resume_fade_pos: fade_frames,
                in_underrun: true,
            }
        })
    }

    /// 将输出切片填充为最终送往声卡的 `f32` 样本。
    pub fn render_into_f32(&mut self, dst: &mut [f32]) {
        let shared = &self.shared;
        let ch = shared.dst_channels;
        let total_frames = dst.len() / ch;
        if total_frames == 0 {
            dst.fill(0.0);
            return;
        }
        shared
            .callback_frames_max
            .fetch_max(total_frames, Ordering::Relaxed);
        shared
            .callback_inflight_frames
            .store(total_frames, Ordering::Release);
        let muted = shared.muted.load(Ordering::Relaxed);
        let target_gain = if muted {
            0.0
        } else {
            f32::from_bits(shared.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        };
        let popped_samples = self.consumer.pop_into_slice_frames(dst, ch);
        let valid_frames = (popped_samples / ch).min(total_frames);
        let fade_frames = self.fade_frames;
        let gain_step = 1.0 / fade_frames as f32;

        if valid_frames > 0 && self.in_underrun {
            self.in_underrun = false;
            self.underrun_fade_remaining = 0;
            self.resume_fade_start.copy_from_slice(&self.last_output);
            self.resume_fade_pos = 0;
        }
        for frame in 0..total_frames {
            let base = frame * ch;
            if self.gain < target_gain {
                self.gain = (self.gain + gain_step).min(target_gain);
            } else if self.gain > target_gain {
                self.gain = (self.gain - gain_step).max(target_gain);
            }
            if frame < valid_frames {
                if self.resume_fade_pos < fade_frames {
                    let alpha = (self.resume_fade_pos + 1) as f32 / fade_frames as f32;
                    self.resume_fade_pos += 1;
                    for c in 0..ch {
                        let target = (dst[base + c] * self.gain).clamp(-1.0, 1.0);
                        let blended = self.resume_fade_start[c] * (1.0 - alpha) + target * alpha;
                        dst[base + c] = blended;
                        self.last_output[c] = blended;
                    }
                } else {
                    for c in 0..ch {
                        let out = (dst[base + c] * self.gain).clamp(-1.0, 1.0);
                        dst[base + c] = out;
                        self.last_output[c] = out;
                    }
                }
            } else {
                if !self.in_underrun {
                    self.in_underrun = true;
                    self.underrun_fade_start.copy_from_slice(&self.last_output);
                    self.underrun_fade_remaining = fade_frames;
                    shared.underrun_events.fetch_add(1, Ordering::Relaxed);
                }
                if self.underrun_fade_remaining > 0 {
                    let gain_fade = self.underrun_fade_remaining as f32 / fade_frames as f32;
                    for c in 0..ch {
                        let out = (self.underrun_fade_start[c] * gain_fade).clamp(-1.0, 1.0);
                        dst[base + c] = out;
                        self.last_output[c] = out;
                    }
                    self.underrun_fade_remaining -= 1;
                } else {
                    for c in 0..ch {
                        dst[base + c] = 0.0;
                        self.last_output[c] = 0.0;
                    }
                }
            }
        }
        if total_frames * ch < dst.len() {
            dst[total_frames * ch..].fill(0.0);
        }
        shared
            .consumed_frames
            .fetch_add(valid_frames as u64, Ordering::Relaxed);
        let reference_active = shared
            .reference_tap
            .as_ref()
            .is_some_and(|tap| tap.prepare_render(shared.dst_rate));
        if reference_active && let Some(producer) = self.reference_producer.as_mut() {
            let _ = producer.push_downmixed_mono(dst, ch);
        }
        shared.callback_inflight_frames.store(0, Ordering::Release);
    }
}

impl Drop for RealtimeAudioRenderer {
    /// 销毁时归还 AEC 参考音频生产者端点。
    fn drop(&mut self) {
        if let (Some(tap), Some(producer)) = (
            self.shared.reference_tap.as_ref(),
            self.reference_producer.take(),
        ) {
            tap.release_producer(producer);
        }
    }
}
