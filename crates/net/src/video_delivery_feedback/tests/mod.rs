//! 视频交付反馈估计与显示器生命周期的回归测试。
//! @author kongweiguang

use super::*;

fn bounds(r0: u64, policy: u64, cwnd: Option<u64>, agg: Option<u64>) -> DeliveryRateBounds {
    DeliveryRateBounds {
        r0_bps: r0,
        policy_cap_bps: policy,
        cwnd_cap_bps: cwnd,
        aggregate_display_cap_bps: agg,
    }
}

/// 验证 `R_b` 估计器在缺失、未协商、乱序、过期、样本不足时均安全回退 `R_0`，
/// 并受策略/拥塞窗口/多屏聚合上限联合钳位。
#[test]
fn estimator_fallbacks_clamps_and_invalidates_on_native_path_change() {
    let t0 = Instant::now();
    let b = bounds(92_750, 333_000, Some(300_000), Some(280_000));
    let mut est = VideoDeliveryFeedbackEstimator::new(false);
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    est.set_enabled(true);
    let id0 = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: Some(PathId::from(10u32)),
        display_id: 0,
    };
    assert!(est.sync_identity(id0));
    assert!(!est.sync_identity(id0));
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    // 首条样本仅建立基线。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0
    ));
    assert_eq!(est.effective_rb_bps(b, t0), 92_750);

    // 时长或字节不足：拒绝更新估值。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 2_000,
            receiver_elapsed_us: 20_000,
        },
        t0 + Duration::from_millis(10)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(10)),
        92_750
    );

    // 有效窗口：100ms 收到 30_000B => 300_000 B/s * 0.85 = 255_000 B/s。
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 5,
            received_wire_bytes: 31_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        255_000
    );

    // 乱序倒退样本必须被忽略。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 4,
            received_wire_bytes: 40_000,
            receiver_elapsed_us: 210_000,
        },
        t0 + Duration::from_millis(200)
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(200)),
        255_000
    );

    // 受到更紧的 cwnd 上限钳位。
    let tight = bounds(92_750, 333_000, Some(180_000), Some(280_000));
    assert_eq!(
        est.effective_rb_bps(tight, t0 + Duration::from_millis(200)),
        180_000
    );

    // 过期后回退 R_0。
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(800)),
        92_750
    );

    // 即使 route_epoch 未变，native Iroh PathId 变化也必须立即失效旧 R_b 与基线。
    let id1 = DeliveryPathIdentity {
        native_path_id: Some(PathId::from(11u32)),
        ..id0
    };
    assert!(est.sync_identity(id1));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(150)),
        92_750
    );
}

/// 新鲜反馈可降到 `R_0` 以下，并在极低速率样本下钳到 1 B/s 安全地板。
#[test]
fn fresh_low_feedback_lowers_rate_to_safe_minimum() {
    let t0 = Instant::now();
    let b = bounds(200_000, 500_000, None, None);
    let identity = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    };
    let mut measured = VideoDeliveryFeedbackEstimator::new(true);
    measured.sync_identity(identity);
    assert!(!measured.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(measured.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 21_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        measured.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        170_000
    );

    let mut floor_limited = VideoDeliveryFeedbackEstimator::new(true);
    floor_limited.sync_identity(identity);
    assert!(!floor_limited.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(floor_limited.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 30_000,
            receiver_elapsed_us: u64::MAX,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        floor_limited.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        1
    );
}

/// 新鲜高吞吐反馈可越过 `R_0`，并受策略、拥塞窗口和多屏聚合三项上限联合约束。
#[test]
fn fresh_high_feedback_rises_to_the_tightest_upper_bound() {
    let t0 = Instant::now();
    let mut estimator = VideoDeliveryFeedbackEstimator::new(true);
    estimator.sync_identity(DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    });
    assert!(!estimator.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert!(estimator.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 301_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    let now = t0 + Duration::from_millis(100);
    let all_caps = bounds(200_000, 900_000, Some(500_000), Some(350_000));
    assert_eq!(all_caps.effective_upper_bound_bps(), 350_000);
    assert_eq!(estimator.effective_rb_bps(all_caps, now), 350_000);
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 280_000, Some(500_000), Some(350_000)), now),
        280_000
    );
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 900_000, Some(275_000), Some(350_000)), now),
        275_000
    );
    assert_eq!(
        estimator.effective_rb_bps(bounds(200_000, 900_000, Some(500_000), Some(180_000)), now),
        180_000
    );
}

/// 初始中继路径无需先升级即可接受真实的接收端反馈。
#[test]
fn fresh_relay_feedback_updates_sender_before_route_upgrade() {
    let now = Instant::now();
    let handle = crate::video_sender::SenderFeedbackHandle::new(7, true);
    handle.sync_identity(0, 0, 0, None);
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    tracker.record_received_frame(1, 7, 1, 8_000, now);
    let baseline = tracker
        .poll_ready_samples(true, Duration::ZERO, now)
        .pop()
        .unwrap();
    assert!(!handle.ingest_datagram(&baseline.into_datagram().unwrap(), now));

    let later = now + Duration::from_millis(100);
    tracker.record_received_frame(1, 7, 2, 30_000, later);
    let sample = tracker
        .poll_ready_samples(true, Duration::ZERO, later)
        .pop()
        .unwrap();
    assert!(handle.ingest_datagram(&sample.into_datagram().unwrap(), later));
    assert!(handle.effective_rb_bps(bounds(50_000, 400_000, None, None), later) > 50_000);
}

/// 接收端显示器反馈状态与接收槽位采用相同上限。
#[test]
fn tracker_is_bounded_and_release_discards_old_counters() {
    let now = Instant::now();
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    for display_id in 0..17 {
        tracker.record_received_frame(
            1,
            display_id,
            1,
            5_000,
            now + Duration::from_millis(u64::from(display_id)),
        );
    }
    assert!(tracker.displays.len() <= crate::video_incoming_queue::MAX_TRACKED_DISPLAYS);
    assert!(
        !tracker.displays.contains_key(&0),
        "满容量时淘汰最久未更新的槽位并清理其累计字节"
    );
    tracker.reset_display(16);
    assert!(!tracker.displays.contains_key(&16));
    tracker.record_received_frame(1, 16, 2, 100, now + Duration::from_millis(20));
    let sample = tracker
        .poll_ready_samples(true, Duration::ZERO, now + Duration::from_millis(21))
        .into_iter()
        .find(|sample| sample.display_id == 16)
        .unwrap();
    assert_eq!(sample.received_wire_bytes, 100);
}

/// 已读取帧头的旧流不得在路径切换、退订重订或槽位淘汰后写入新反馈。
#[test]
fn late_stream_cannot_contaminate_new_display_incarnation() {
    let now = Instant::now();
    let mut tracker = VideoDeliveryFeedbackTracker::new();
    let last_generation = u64::from(u16::MAX) - 1;
    let (old, _, _) = tracker.prepare_display(last_generation, 3, now);
    assert!(tracker.accept_stream_frame(3, last_generation, old, 4, true, now));
    let (wrapped, reset, _) = tracker.prepare_display(last_generation + 1, 3, now);
    assert!(reset);
    assert_ne!(old, wrapped);
    assert!(!tracker.accept_stream_frame(3, last_generation, old, 4, false, now));
    assert!(tracker.accept_stream_frame(3, last_generation + 1, wrapped, 0, true, now));

    tracker.reset_display(3);
    let (resubscribed, _, _) = tracker.prepare_display(last_generation + 1, 3, now);
    assert_ne!(wrapped, resubscribed);
    assert!(!tracker.accept_stream_frame(3, last_generation + 1, wrapped, 0, false, now));
    for display in 4..20 {
        tracker.prepare_display(last_generation + 1, display, now);
    }
    assert!(!tracker.accept_stream_frame(3, last_generation + 1, resubscribed, 0, false, now));
}

mod tests_issue83;
mod tests_loopback;
mod tests_reanchor;
