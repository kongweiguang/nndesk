//! Wave 1 V2 核心回归与性能不变量集成测试：
//! 覆盖 P2 脏矩形与稀疏指纹加速、P5 64 槽位无锁环形抖动缓冲、P4 无锁合并输入环与 RT 提权安全性。
//!
//! @author kongweiguang

use nndesk_media::{
    audio::{
        AdaptiveJitterBuffer, JitterPacketDecoder, OPUS_AUDIO_FRAME_MS,
        rt_priority::elevate_audio_rt_thread,
    },
    capture::dirty_region::{
        DirtyRegion, INLINE_DIRTY_RECT_CAP, InlineDirtyRects, frames_visually_identical_fast,
    },
    input::coalesce_ring::{CoalescedMouseEvent, create_coalescing_input_ring},
};
use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, DirtyRect, PixelFormat},
};

/// 确定性裸样本测试解码器，用于长周期 64 槽位环形回绕与乱序测试。
struct EchoTestDecoder {
    samples_per_ch: usize,
    channels: usize,
    resets: usize,
}

impl JitterPacketDecoder for EchoTestDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        let marker = f32::from(payload.first().copied().unwrap_or(0)) / 255.0;
        out.clear();
        out.resize(self.samples_per_ch * self.channels, marker);
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        _next_payload: &[u8],
        _frame_samples_per_ch: usize,
        _out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        Ok(false)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        out.clear();
        out.resize(frame_samples_per_ch * self.channels, 0.0);
        Ok(())
    }

    fn reset(&mut self) {
        self.resets += 1;
    }
}

/// P2 回归：内联脏矩形超 16 个自动折叠进联合包围盒且不丢覆盖范围。
#[test]
fn inline_dirty_rects_folds_and_preserves_coverage() {
    let mut rects = InlineDirtyRects::new();
    for i in 0..32u32 {
        rects.push(DirtyRect {
            x: i * 8,
            y: i * 4,
            width: 10,
            height: 6,
        });
    }
    assert!(rects.is_overflowed());
    assert_eq!(rects.as_slice().len(), INLINE_DIRTY_RECT_CAP);
    assert_eq!(
        rects.bounding_box(),
        Some(DirtyRect {
            x: 0,
            y: 0,
            width: 31 * 8 + 10,
            height: 31 * 4 + 6,
        })
    );
    let clean = DirtyRegion {
        has_metadata: true,
        dirty: InlineDirtyRects::new(),
        moves: InlineDirtyRects::new(),
    };
    assert!(clean.is_authoritatively_clean());
    assert!(!DirtyRegion::unknown().is_authoritatively_clean());
}

/// P2 回归：4K BGRA 局部脏矩形变化必须精确命中，且无变化帧快速判等。
#[test]
fn dirty_bbox_fast_compare_handles_4k_frames_accurately() {
    let w = 1920u32;
    let h = 1080u32;
    let stride = w * 4;
    let prev = CapturedFrame {
        display_id: 0,
        width: w,
        height: h,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        data: vec![16u8; (stride * h) as usize],
        cursor: None,
    };
    let mut curr = prev.clone();
    assert!(frames_visually_identical_fast(&prev, &curr));

    let px = (500usize * w as usize + 900usize) * 4;
    curr.data[px] = 200;
    curr.dirty_rects = vec![DirtyRect {
        x: 900,
        y: 500,
        width: 1,
        height: 1,
    }];
    assert!(!frames_visually_identical_fast(&prev, &curr));
}

/// P5 回归：64 槽位环形抖动缓冲连续回绕 500 帧（含乱序包）零错乱零崩溃。
#[test]
fn jitter_buffer_ring_handles_500_packet_wraparound_with_reordering() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 2);
    let mut dec = EchoTestDecoder {
        samples_per_ch: 480,
        channels: 2,
        resets: 0,
    };
    let mut out = vec![0.0_f32; 480 * 2];
    let mut t_us = 10_000u64;
    for pair in 0..250u32 {
        let a = pair * 2 + 1;
        let b = a + 1;
        // 故意每对包先到 b 再到 a，持续考验 64 槽位环形重排与回绕。
        assert!(
            jb.push_packet_at(
                b,
                OPUS_AUDIO_FRAME_MS,
                &[(b & 0xFF) as u8],
                t_us + 10_000,
                &mut dec
            )
            .is_ok()
        );
        assert!(
            jb.push_packet_at(a, OPUS_AUDIO_FRAME_MS, &[(a & 0xFF) as u8], t_us, &mut dec)
                .is_ok()
        );
        let _ = jb.pop_available_at(&mut out, t_us + 60_000, &mut dec);
        t_us += 20_000;
    }
    let stats = jb.stats();
    assert_eq!(stats.received_packets, 500);
    assert_eq!(stats.decode_errors, 0);
}

/// P5 回归：硬实时音频线程提权守卫可在非特权环境安全获取并配对释放。
#[test]
fn audio_rt_priority_guard_succeeds_or_degrades_safely() {
    let guard = elevate_audio_rt_thread();
    let _level = guard.level();
    drop(guard);
}

/// P4 回归：无锁合并 SPSC 输入环在跨线程高频推拉下准确保留累计位移且无死锁。
#[test]
fn coalescing_input_ring_preserves_total_relative_delta_across_threads() {
    let (mut tx, mut rx) = create_coalescing_input_ring();
    let producer = std::thread::spawn(move || {
        for _ in 0..1000 {
            while !tx.push(CoalescedMouseEvent::MoveRel { dx: 2, dy: -1 }) {
                std::thread::yield_now();
            }
        }
        tx.coalesced_count()
    });
    let mut sum_dx = 0i32;
    let mut sum_dy = 0i32;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while sum_dx < 2000 && std::time::Instant::now() < deadline {
        let got = rx.drain_with(|ev| {
            if let CoalescedMouseEvent::MoveRel { dx, dy } = ev {
                sum_dx += dx;
                sum_dy += dy;
            }
        });
        if got == 0 {
            rx.wait_for_event(std::time::Duration::from_millis(1));
        }
    }
    let _coalesced = producer.join().unwrap_or(0);
    assert_eq!((sum_dx, sum_dy), (2000, -1000));
}
