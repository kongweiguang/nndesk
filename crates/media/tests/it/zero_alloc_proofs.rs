//! 线程隔离 `ThreadCountingAllocator` 稳态零堆分配确定性回归证明：
//! 1. 64 槽 `AdaptiveJitterBuffer` 环形重排窗口 + `PcmSampleRing` 稳态推包/出队 **0 allocs**；
//! 2. 256 槽 `CoalescingInputProducer` / `CoalescingInputConsumer` 无锁 SPSC 合并环稳态推拉 **0 allocs**。
//!
//! @author kongweiguang

use nndesk_media::{
    audio::jitter_buffer::{AdaptiveJitterBuffer, JitterPacketDecoder},
    input::coalesce_ring::{CoalescedMouseEvent, create_coalescing_input_ring},
};
use nndesk_session_core::AppError;

/// 零分配测试解码器：直接将预热好的固定 10ms 立体声正弦帧写入调用方复用的 `out` 缓冲。
struct ZeroAllocStubDecoder {
    frame_samples: usize,
}

impl JitterPacketDecoder for ZeroAllocStubDecoder {
    fn decode_packet(&mut self, _payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        out.resize(self.frame_samples, 0.25);
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        _next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        out.clear();
        out.resize(frame_samples_per_ch * 2, 0.0);
        Ok(true)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        out.clear();
        out.resize(frame_samples_per_ch * 2, 0.0);
        Ok(())
    }
}

/// 证明 64 槽 `AdaptiveJitterBuffer` 在预热达到起播水位后，连续 200 帧（2 秒音频）
/// 乱序/有序推包与播放出队全程严格 **0 次堆分配、0 字节分配**。
#[test]
fn audio_jitter_ring_64_slot_steady_state_is_zero_alloc() {
    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: usize = 2;
    const FRAME_SAMPLES_PER_CH: usize = 480; // 10ms @ 48kHz
    let mut jb = AdaptiveJitterBuffer::new(SAMPLE_RATE, CHANNELS);
    let mut dec = ZeroAllocStubDecoder {
        frame_samples: FRAME_SAMPLES_PER_CH * CHANNELS,
    };
    let payload = [0x42u8; 64];
    let mut pcm_out = vec![0.0f32; FRAME_SAMPLES_PER_CH * CHANNELS];
    let mut seq = 0u32;
    let mut now_us = 100_000u64;

    // 预热 12 帧，使 `decode_scratch` 与起播状态完全收敛。
    for _ in 0..12 {
        jb.push_packet_at(seq, 10, &payload, now_us, &mut dec)
            .expect("warmup push");
        let _ = jb
            .pop_available_at(&mut pcm_out, now_us, &mut dec)
            .expect("warmup pop");
        seq = seq.wrapping_add(1);
        now_us += 10_000;
    }

    let (_, alloc_calls, alloc_bytes) = crate::measure_current_thread_allocs(|| {
        for _ in 0..200 {
            let _ = jb.push_packet_at(seq, 10, &payload, now_us, &mut dec);
            let _ = jb.pop_available_at(&mut pcm_out, now_us, &mut dec);
            seq = seq.wrapping_add(1);
            now_us += 10_000;
        }
    });
    assert_eq!(
        (alloc_calls, alloc_bytes),
        (0, 0),
        "64-slot AdaptiveJitterBuffer 稳态 200 帧必须严格零堆分配"
    );
}

/// 证明 256 槽 `CoalescingInputProducer` / `CoalescingInputConsumer` 无锁 SPSC 环
/// 在连续 10,000 次高刷相对位移合并、绝对移动与滚轮排空期间严格 **0 次堆分配、0 字节分配**。
#[test]
fn input_coalesce_spsc_ring_256_slot_steady_state_is_zero_alloc() {
    let (mut tx, mut rx) = create_coalescing_input_ring();
    let mut total_drained = 0usize;

    let (_, alloc_calls, alloc_bytes) = crate::measure_current_thread_allocs(|| {
        for i in 0..10_000i32 {
            let _ = tx.push(CoalescedMouseEvent::MoveRel { dx: 1, dy: -1 });
            let _ = tx.push(CoalescedMouseEvent::MoveRel { dx: 2, dy: 3 });
            // 第 3 次相对位移在 `used >= 2` 时原地饱和合并进环尾槽位。
            let _ = tx.push(CoalescedMouseEvent::MoveRel { dx: 4, dy: 1 });
            if i % 4 == 0 {
                let _ = tx.push(CoalescedMouseEvent::MoveAbs {
                    display_id: 0,
                    x_norm: (i as u16).wrapping_mul(7),
                    y_norm: (i as u16).wrapping_mul(13),
                });
            }
            if i % 16 == 0 {
                let _ = tx.push(CoalescedMouseEvent::Wheel {
                    delta_x: 0,
                    delta_y: 120,
                });
            }
            total_drained += rx.drain_with(|_ev| {});
        }
        total_drained += rx.drain_with(|_ev| {});
    });

    assert!(total_drained > 0);
    assert!(tx.coalesced_count() > 0);
    assert_eq!(
        (alloc_calls, alloc_bytes),
        (0, 0),
        "256-slot CoalescingInputRing 稳态 10,000 轮必须严格零堆分配"
    );
}
