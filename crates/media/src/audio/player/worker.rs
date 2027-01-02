//! 播放工作线程无锁 64 槽位 SPSC 包队列与全原子统计快照（P5：稳态 **0 锁、0 堆分配**）。
//!
//! 设计原因：彻底消除旧实现中 `player.rs:823` 每 2ms 抢一次 `Mutex<JitterBufferStats>`、
//! 以及每包 `AudioFrame::clone()` + `Mutex<VecDeque>` 的锁竞争与堆分配；
//! 仅在消费者空队列休眠时配合 `AtomicBool` + `Thread::unpark()` 零延迟唤醒。
//!
//! @author kongweiguang

use std::{
    cell::UnsafeCell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use nndesk_session_core::ports::media::AudioFrame;
use tracing::warn;

use super::{
    drift::{PlaybackDriftController, PlaybackPipeline, compute_target_ring_frames},
    shared::PlaybackSharedState,
};
use crate::audio::{
    JitterBufferStats, STREAM_AUDIO_SAMPLE_RATE, cpal_stream::CpalOutputErrorSink,
    monotonic_now_us, opus_codec::MAX_OPUS_PACKET_BYTES, rt_priority::elevate_audio_rt_thread,
};

/// 播放解码线程 SPSC 环形槽位数（必须为 2 的整数次幂，64 × 10ms = 640ms）。
const PLAYER_RING_SLOTS: usize = 64;
const PLAYER_RING_MASK: usize = PLAYER_RING_SLOTS - 1;

/// 无锁原子化 `JitterBufferStats`（每 2ms 写入 0 锁竞争）。
#[derive(Default)]
pub(super) struct AtomicJitterBufferStats {
    received_packets: AtomicU64,
    reordered_packets: AtomicU64,
    late_dropped_packets: AtomicU64,
    fec_recovered_frames: AtomicU64,
    plc_concealed_frames: AtomicU64,
    underrun_events: AtomicU64,
    overrun_trim_events: AtomicU64,
    sequence_resets: AtomicU64,
    sustained_underrun_events: AtomicU64,
    decode_errors: AtomicU64,
}

impl AtomicJitterBufferStats {
    /// 无锁发布最新统计快照。
    #[inline]
    pub(super) fn store(&self, s: JitterBufferStats) {
        self.received_packets
            .store(s.received_packets, Ordering::Relaxed);
        self.reordered_packets
            .store(s.reordered_packets, Ordering::Relaxed);
        self.late_dropped_packets
            .store(s.late_dropped_packets, Ordering::Relaxed);
        self.fec_recovered_frames
            .store(s.fec_recovered_frames, Ordering::Relaxed);
        self.plc_concealed_frames
            .store(s.plc_concealed_frames, Ordering::Relaxed);
        self.underrun_events
            .store(s.underrun_events, Ordering::Relaxed);
        self.overrun_trim_events
            .store(s.overrun_trim_events, Ordering::Relaxed);
        self.sequence_resets
            .store(s.sequence_resets, Ordering::Relaxed);
        self.sustained_underrun_events
            .store(s.sustained_underrun_events, Ordering::Relaxed);
        self.decode_errors.store(s.decode_errors, Ordering::Relaxed);
    }

    /// 无锁读取最近统计快照。
    #[inline]
    pub(super) fn load(&self) -> JitterBufferStats {
        JitterBufferStats {
            received_packets: self.received_packets.load(Ordering::Relaxed),
            reordered_packets: self.reordered_packets.load(Ordering::Relaxed),
            late_dropped_packets: self.late_dropped_packets.load(Ordering::Relaxed),
            fec_recovered_frames: self.fec_recovered_frames.load(Ordering::Relaxed),
            plc_concealed_frames: self.plc_concealed_frames.load(Ordering::Relaxed),
            underrun_events: self.underrun_events.load(Ordering::Relaxed),
            overrun_trim_events: self.overrun_trim_events.load(Ordering::Relaxed),
            sequence_resets: self.sequence_resets.load(Ordering::Relaxed),
            sustained_underrun_events: self.sustained_underrun_events.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
        }
    }
}

/// 预分配单包槽位（内联覆盖全部 Opus 帧，0 alloc）。
struct PacketRingSlot {
    seq: u32,
    frame_ms: u8,
    arrived_us: u64,
    generation: Option<u64>,
    inline_len: usize,
    inline_data: [u8; MAX_OPUS_PACKET_BYTES],
    overflow: Option<Vec<u8>>,
}

impl PacketRingSlot {
    /// 构造空槽位。
    const fn empty() -> Self {
        Self {
            seq: 0,
            frame_ms: 0,
            arrived_us: 0,
            generation: None,
            inline_len: 0,
            inline_data: [0u8; MAX_OPUS_PACKET_BYTES],
            overflow: None,
        }
    }

    /// 写入新包（常规 Opus 包零分配）。
    fn write(&mut self, frame: &AudioFrame, arrived_us: u64, generation: Option<u64>) {
        self.seq = frame.seq;
        self.frame_ms = frame.frame_ms;
        self.arrived_us = arrived_us;
        self.generation = generation;
        if frame.payload.len() <= MAX_OPUS_PACKET_BYTES {
            self.inline_data[..frame.payload.len()].copy_from_slice(&frame.payload);
            self.inline_len = frame.payload.len();
            self.overflow = None;
        } else {
            self.inline_len = 0;
            let buf = self.overflow.get_or_insert_with(Vec::new);
            buf.clear();
            buf.extend_from_slice(&frame.payload);
        }
    }

    /// 返回当前载荷只读视图。
    #[inline]
    fn payload(&self) -> &[u8] {
        match &self.overflow {
            Some(buf) => buf.as_slice(),
            None => &self.inline_data[..self.inline_len],
        }
    }
}

/// 无锁 SPSC 网络音频包环 + 原子统计 + 无锁 `park/unpark` 唤醒信号。
pub(super) struct PlayerRuntime {
    pub(super) playback: Arc<PlaybackSharedState>,
    pub(super) output_errors: CpalOutputErrorSink,
    slots: Box<[UnsafeCell<PacketRingSlot>; PLAYER_RING_SLOTS]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    pub(super) stop: AtomicBool,
    pub(super) dropped_packets: AtomicU64,
    pub(super) pipeline_errors: AtomicU64,
    stats: AtomicJitterBufferStats,
    worker_parked: AtomicBool,
    worker_thread: std::sync::OnceLock<thread::Thread>,
}

// SAFETY: `PlayerPacketProducer` 独占写 `slots[w]` 与 `write_pos`，
// 唯一工作线程独占读 `slots[r]` 与推进 `read_pos`；Acquire/Release 保证跨线程可见性。
unsafe impl Send for PlayerRuntime {}
unsafe impl Sync for PlayerRuntime {}

/// 独占生产端句柄（由 `CpalAudioPlayer` 持有 `&mut self`，从类型系统锁死单一生产者）。
pub(super) struct PlayerPacketProducer {
    runtime: Arc<PlayerRuntime>,
}

impl PlayerPacketProducer {
    /// 零锁、零分配推入一帧；满载时计入丢包并保持有界不阻塞调用方。
    pub(super) fn push(&mut self, frame: &AudioFrame, arrived_us: u64, generation: Option<u64>) {
        let rt = &*self.runtime;
        let w = rt.write_pos.load(Ordering::Relaxed);
        let r = rt.read_pos.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= PLAYER_RING_SLOTS {
            // 满载时放弃本次写入而非与消费者抢 `read_pos`，保持严格 SPSC 无锁安全。
            rt.dropped_packets.fetch_add(1, Ordering::Relaxed);
            rt.wake_worker();
            return;
        }
        // SAFETY: `w - r < PLAYER_RING_SLOTS` 保证消费者不会同时读该槽位，且仅本句柄写入。
        unsafe {
            (*rt.slots[w & PLAYER_RING_MASK].get()).write(frame, arrived_us, generation);
        }
        rt.write_pos.store(w.wrapping_add(1), Ordering::Release);
        // Dekker 屏障：防止 StoreLoad 重排导致生产者看不到 `worker_parked == true` 而漏唤醒。
        std::sync::atomic::fence(Ordering::SeqCst);
        rt.wake_worker();
    }
}

impl PlayerRuntime {
    /// 创建运行期状态及独占生产端句柄。
    pub(super) fn new(
        playback: Arc<PlaybackSharedState>,
        output_errors: CpalOutputErrorSink,
    ) -> (Arc<Self>, PlayerPacketProducer) {
        let slots = Box::new(std::array::from_fn(|_| {
            UnsafeCell::new(PacketRingSlot::empty())
        }));
        let rt = Arc::new(Self {
            playback,
            output_errors,
            slots,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            dropped_packets: AtomicU64::new(0),
            pipeline_errors: AtomicU64::new(0),
            stats: AtomicJitterBufferStats::default(),
            worker_parked: AtomicBool::new(false),
            worker_thread: std::sync::OnceLock::new(),
        });
        let producer = PlayerPacketProducer {
            runtime: Arc::clone(&rt),
        };
        (rt, producer)
    }

    /// 绑定解码线程句柄以支持低延迟 `unpark()` 唤醒。
    pub(super) fn register_worker_thread(&self, handle: thread::Thread) {
        let _ = self.worker_thread.set(handle);
    }

    /// 仅在消费者确已挂起时执行 `unpark()`，稳态活跃期零系统调用（`SeqCst` 配合 Dekker 握手）。
    #[inline]
    pub(super) fn wake_worker(&self) {
        if self.worker_parked.swap(false, Ordering::SeqCst)
            && let Some(t) = self.worker_thread.get()
        {
            t.unpark();
        }
    }

    /// 无锁读取最近发布的抖动缓冲统计快照。
    #[inline]
    pub(super) fn stats_snapshot(&self) -> JitterBufferStats {
        self.stats.load()
    }
}

/// 解码/播放工作线程主循环：MMCSS/RT 提权 -> 无锁排空包环 -> 自适应抖动缓冲 -> SPSC PCM 环 -> 原子统计。
pub(super) fn run_playback_worker(runtime: Arc<PlayerRuntime>, mut pipeline: PlaybackPipeline) {
    let _rt_guard = elevate_audio_rt_thread();
    let Some(mut ring_producer) = runtime.playback.take_ring_producer() else {
        warn!("PlaybackSharedState 的唯一解码生产者已被占用，退出重复工作线程");
        return;
    };
    let mut drift = PlaybackDriftController::new(0.0);
    let mut last_callback_margin = usize::MAX;
    while !runtime.stop.load(Ordering::Acquire) {
        if let Some(kind) = runtime.output_errors.take_pending() {
            warn!(?kind, "CPAL 音频输出流报告异步错误");
        }
        let now_us = monotonic_now_us();

        // 严格单消费无锁排空，零 Vec 分配、零 Mutex。
        let mut r = runtime.read_pos.load(Ordering::Relaxed);
        let w = runtime.write_pos.load(Ordering::Acquire);
        while r != w && !runtime.stop.load(Ordering::Acquire) {
            // SAFETY: `r != w` 保证生产者已完成该槽位的 Release 写入。
            let slot = unsafe { &*runtime.slots[r & PLAYER_RING_MASK].get() };
            if pipeline
                .push_raw_packet_at(
                    slot.seq,
                    slot.frame_ms,
                    slot.payload(),
                    slot.arrived_us,
                    slot.generation,
                )
                .is_err()
            {
                runtime.pipeline_errors.fetch_add(1, Ordering::Relaxed);
            }
            r = r.wrapping_add(1);
            runtime.read_pos.store(r, Ordering::Release);
        }

        let cb_frames_dst = runtime.playback.callback_frames_max();
        let cb_frames_48k = if cb_frames_dst > 0 {
            cb_frames_dst
                .saturating_mul(STREAM_AUDIO_SAMPLE_RATE as usize)
                .div_ceil(runtime.playback.dst_rate() as usize)
                .max(1)
        } else {
            0
        };
        if cb_frames_48k != last_callback_margin {
            pipeline.set_callback_quantum_frames(cb_frames_48k);
            last_callback_margin = cb_frames_48k;
        }
        let target_ring_frames =
            compute_target_ring_frames(runtime.playback.dst_rate(), cb_frames_dst);
        let inflight = runtime.playback.callback_inflight_frames();
        let ring_lag = (ring_producer.available_read() / runtime.playback.dst_channels())
            .saturating_add(inflight);
        let playout_now_us = runtime.playback.hardware_playout_now_us(now_us, ring_lag);
        if pipeline
            .pump_into_ring_at_playout(
                &mut ring_producer,
                now_us,
                playout_now_us,
                target_ring_frames,
                &mut drift,
                inflight,
            )
            .is_err()
        {
            runtime.pipeline_errors.fetch_add(1, Ordering::Relaxed);
        }

        // 无锁原子发布统计（彻底替代每 2ms 抢 Mutex<JitterBufferStats>）。
        runtime.stats.store(pipeline.jitter_stats());

        let active = pipeline.jitter().is_playing()
            || pipeline.jitter().total_queued_frames() > 0
            || runtime.playback.ring().available_read() > 0;
        let current_w = runtime.write_pos.load(Ordering::Acquire);
        if current_w == r && !runtime.stop.load(Ordering::Acquire) {
            runtime.worker_parked.store(true, Ordering::SeqCst);
            // Dekker 屏障：确保挂起标记对生产者可见后再复核 `write_pos` 与 `stop`。
            std::sync::atomic::fence(Ordering::SeqCst);
            if runtime.write_pos.load(Ordering::SeqCst) == r
                && !runtime.stop.load(Ordering::Acquire)
            {
                let timeout = if active {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(10)
                };
                thread::park_timeout(timeout);
            }
            runtime.worker_parked.store(false, Ordering::Release);
        }
    }
}
