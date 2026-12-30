//! 用同一组完整帧驱动原生接收端和中继发送端，验证回执边界。
//! @author kongweiguang

use super::*;
use crate::video_delivery_feedback::{
    DELIVERY_FEEDBACK_EMIT_INTERVAL, VideoDeliveryFeedbackTracker,
};
use nndesk_protocol::FEAT_VIDEO_KEYFRAME_RECEIPT;

/// 同屏退订后立即重订，接收端已清零累计字节。旧回执无论先于还是晚于新槽首帧登记都要丢弃。
#[test]
fn late_receipt_cannot_poison_a_resubscribed_display() {
    for old_arrives_first in [false, true] {
        let now = Instant::now();
        let mut tracker = VideoDeliveryFeedbackTracker::new();
        let packet = |tracker: &mut VideoDeliveryFeedbackTracker, seq, bytes| {
            tracker.record_received_frame(1, 7, seq, bytes, now);
            tracker
                .poll_ready_samples(true, Duration::ZERO, now)
                .pop()
                .unwrap()
                .into_datagram()
                .unwrap()
        };
        let old = packet(&mut tracker, 100, 5_000_000);
        tracker.reset_display(7);
        let current = packet(&mut tracker, 101, 200_000);
        let fb = SenderFeedbackHandle::with_policy(
            7,
            FEAT_VIDEO_DELIVERY_FEEDBACK | FEAT_VIDEO_KEYFRAME_RECEIPT,
            VideoBurstPolicy::default(),
        );
        fb.begin_sender();
        fb.sync_identity(0, 0, 0, None);
        let mut gop = GopStreamEstimator::new(now);
        let wake = Notify::new();
        if old_arrives_first {
            fb.ingest_with_wake(&old, now, &wake);
        }
        fb.track_keyframe(&mut gop, 101, 200_000);
        gop.record_written(200_000, true, now, 225_000);
        if !old_arrives_first {
            fb.ingest_with_wake(&old, now, &wake);
        }
        assert!(gop.waiting_for_keyframe_receipt());
        fb.ingest_with_wake(&current, now, &wake);
        assert!(
            gop.is_drained(now, 225_000),
            "old_arrives_first={old_arrives_first}"
        );
    }
}

/// 同一代次内改走直连或中继时，不能把迁移前的累计数据计入新路径，也不能永久拒收。
#[test]
fn first_direct_or_keyframe_write_reopens_the_new_path() {
    let now = Instant::now();
    let sample = |route_epoch, seq, bytes, us| DatagramPacket::VideoDeliveryFeedback {
        route_epoch,
        display_id: 0,
        latest_frame_seq: seq,
        received_wire_bytes: bytes,
        receiver_elapsed_us: us,
    };
    for direct in [true, false] {
        let fb = SenderFeedbackHandle::new(0, true);
        let mut gop = GopStreamEstimator::new(now);
        fb.begin_sender();
        assert!(fb.sync_identity(0, 0, 0, Some(PathId::from(1u32))));
        assert!(fb.sync_identity(0, 0, 0, Some(PathId::from(2u32))));
        assert!(!fb.ingest_datagram(&sample(1, 9, 90_000, 100_000), now));
        if direct {
            fb.note_direct_frame(10);
        } else {
            fb.track_keyframe(&mut gop, 10, 10_000);
            gop.record_written(10_000, true, now, 225_000);
        }
        assert!(!fb.ingest_datagram(&sample(1, 9, 90_000, 100_000), now));
        assert!(!fb.ingest_datagram(&sample(1, 10, 100_000, 200_000), now));
        if !direct {
            assert!(gop.is_drained(now, 225_000));
        }
        let later = now + Duration::from_millis(100);
        assert!(fb.ingest_datagram(&sample(1, 11, 110_000, 300_000), later));

        // 仅用较小的合成序号验证估算器已清除旧基线。真实发送队列换路后仍要求序号递增。
        assert!(fb.sync_identity(1, 0, 0, None));
        assert!(!fb.ingest_datagram(&sample(1, 12, 120_000, 400_000), later));
        fb.note_direct_frame(1);
        assert!(!fb.ingest_datagram(&sample(2, 1, 10_000, 100_000), later));
        assert!(fb.ingest_datagram(&sample(2, 2, 20_000, 200_000), later));
    }
}

/// 上游旧版仅按 100 ms 周期反馈。50 ms 时插入的恢复关键帧可能永远没有独立回执。
#[test]
fn periodic_feedback_alone_never_pauses_for_a_keyframe() {
    let start = Instant::now();
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    tracker.record_received_frame(1, 0, 10, 1000, start);
    for sample in tracker.poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, start) {
        fb.ingest_datagram(&sample.into_datagram().unwrap(), start);
    }
    let now = start + Duration::from_millis(50);
    let mut gop = GopStreamEstimator::new(now);
    fb.track_keyframe(&mut gop, 11, 90_000);
    gop.record_written(90_000, true, now, 225_000);
    // 旧版没有关键帧优先反馈，只能用下个采样周期中最新的帧序号。
    tracker.record_received_frame(1, 0, 11, 90_000, now);
    assert!(
        tracker
            .poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, now)
            .is_empty()
    );
    assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
    let later = start + DELIVERY_FEEDBACK_EMIT_INTERVAL;
    tracker.record_received_frame(1, 0, 12, 600, later);
    let samples = tracker.poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, later);
    assert_eq!(samples[0].latest_frame_seq, 12);
    fb.ingest_datagram(&samples[0].into_datagram().unwrap(), later);
    assert!(!gop.is_drained(later, 225_000));
}

/// 首帧允许先登记。旧端、撤销协商、换路时都不能继续等待已不可能收到的回执。
#[test]
fn only_negotiated_current_keyframes_can_pause_capture() {
    for change_route in [false, true] {
        let start = Instant::now();
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, false);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, 1, 170_754);
        gop.record_written(170_754, true, start, 225_000);
        let now = start + Duration::from_millis(296);
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
        fb.set_delivery_features(FEAT_VIDEO_KEYFRAME_RECEIPT);
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
        // 同账号接管和周期回执组合不代表支持逐关键帧回执。
        fb.set_delivery_features(
            FEAT_VIDEO_DELIVERY_FEEDBACK | nndesk_protocol::FEAT_SAME_ACCOUNT_TAKEOVER,
        );
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
        fb.set_delivery_features(FEAT_VIDEO_DELIVERY_FEEDBACK | FEAT_VIDEO_KEYFRAME_RECEIPT);
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_some());
        fb.set_delivery_features(FEAT_VIDEO_DELIVERY_FEEDBACK);
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
        fb.set_delivery_features(FEAT_VIDEO_DELIVERY_FEEDBACK | FEAT_VIDEO_KEYFRAME_RECEIPT);
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_some());
        if change_route {
            fb.sync_identity(1, 1, 0, None);
        } else {
            fb.set_enabled(false);
        }
        assert!(gop.keyframe_pause(now, 225_000, 18_000).is_none());
        fb.ingest_datagram(&receipt(1, 170_754), now);
        assert!(gop.estimated_unsent_bytes(now, 225_000) > 0);
    }
}

/// 相邻关键帧可落在同一微秒。只有对应屏幕立即反馈，其他屏和后续增量继续按周期发送。
#[test]
fn keyframe_receipt_bypasses_only_its_display_throttle() {
    for delay_ms in [0, 50] {
        let start = Instant::now();
        let mut tracker = VideoDeliveryFeedbackTracker::new();
        let (incarnation, _, _) = tracker.prepare_display(0, 0, start);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        for id in [0, 1] {
            tracker.record_received_frame(1, id, 10, 1000, start);
        }
        for sample in tracker.poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, start) {
            fb.ingest_datagram(&sample.into_datagram().unwrap(), start);
        }
        let now = start + Duration::from_millis(delay_ms);
        let mut gop = GopStreamEstimator::new(now);
        fb.track_keyframe(&mut gop, 11, 90_000);
        gop.record_written(90_000, true, now, 225_000);
        tracker.record_received_frame(1, 1, 11, 100, now);
        assert!(tracker.accept_stream_frame(0, 0, incarnation, 1, true, now));
        tracker.record_received_frame(1, 0, 11, 90_000, now);
        let ready = tracker.poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, now);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].display_id, 0);
        assert_eq!(ready[0].latest_frame_seq, 11);
        fb.ingest_datagram(&ready[0].into_datagram().unwrap(), now);
        assert!(gop.is_drained(now, 225_000));

        assert!(tracker.accept_stream_frame(0, 0, incarnation, 1, false, now));
        tracker.record_received_frame(1, 0, 12, 500, now);
        assert!(
            tracker
                .poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, now)
                .is_empty()
        );
        let later = now + DELIVERY_FEEDBACK_EMIT_INTERVAL;
        let ready = tracker.poll_ready_samples(true, DELIVERY_FEEDBACK_EMIT_INTERVAL, later);
        assert_eq!(ready.len(), 2);
        assert!(
            ready
                .iter()
                .any(|s| s.display_id == 0 && s.latest_frame_seq == 12)
        );
    }
}

/// 真实 3 Mbps 实验里，首图在 537–647 ms 后到达。发送队列空了不代表这张图已经送到。
#[test]
fn large_keyframe_keeps_preencode_backpressure_until_receipt_or_timeout() {
    for (size, ms) in [(170_754, 537), (209_914, 647)] {
        let start = Instant::now();
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.set_delivery_features(FEAT_VIDEO_DELIVERY_FEEDBACK | FEAT_VIDEO_KEYFRAME_RECEIPT);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, 1, size);
        gop.record_written(size, true, start, 225_000);
        let early = start + Duration::from_millis(296);
        assert!(gop.keyframe_pause(early, 225_000, 18_000).is_some());
        let due = start + Duration::from_millis(ms);
        assert!(gop.keyframe_pause(due, 225_000, 18_000).is_some());
        let wake = Notify::new();
        assert!(!fb.ingest_with_wake(&receipt(1, size), due, &wake));
        assert!(gop.keyframe_pause(due, 225_000, 18_000).is_none());
    }
}

/// 小图、已写后继帧和丢回包时均不能让编码永久停住。
#[test]
fn preencode_backpressure_does_not_freeze_a_quiet_or_slow_stream() {
    for (size, extra, age) in [(10_000, 0, 0), (210_000, 1000, 0), (210_000, 0, 1_100)] {
        let start = Instant::now();
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.set_delivery_features(FEAT_VIDEO_DELIVERY_FEEDBACK | FEAT_VIDEO_KEYFRAME_RECEIPT);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, 1, size);
        gop.record_written(size, true, start, 43_750);
        if extra > 0 {
            gop.record_written(extra, false, start, 43_750);
        }
        assert!(
            gop.keyframe_pause(start + Duration::from_millis(age), 43_750, 18_000)
                .is_none()
        );
    }
}

/// 收到完整的当前关键帧回执才唤醒在等排空的发送任务，普通速率采样无需唤醒。
#[tokio::test]
async fn only_matching_delivery_wakes_an_idle_sender() {
    let start = Instant::now();
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    let mut gop = GopStreamEstimator::new(start);
    fb.track_keyframe(&mut gop, 1, 210_000);
    let wake = Notify::new();
    let mut wrong = receipt(1, 210_000);
    if let DatagramPacket::VideoDeliveryFeedback { display_id, .. } = &mut wrong {
        *display_id = 3;
    }
    fb.ingest_with_wake(&wrong, start, &wake);
    assert!(
        tokio::time::timeout(Duration::ZERO, wake.notified())
            .await
            .is_err()
    );
    fb.ingest_with_wake(&receipt(1, 210_000), start, &wake);
    assert!(
        tokio::time::timeout(Duration::ZERO, wake.notified())
            .await
            .is_ok()
    );
    fb.ingest_with_wake(&receipt(1, 210_000), start, &wake);
    assert!(
        tokio::time::timeout(Duration::ZERO, wake.notified())
            .await
            .is_err()
    );
}
