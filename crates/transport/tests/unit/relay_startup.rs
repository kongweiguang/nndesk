//! 以已确认的完整首图验证短时突发预算。
//! @author kongweiguang

use super::*;

/// 重放 170,757 字节首图和第 13 帧。首图实收耗时 536 ms，后续用等间隔小包模拟低产出。
/// 现有单屏分配只有 202,500 B/s，正常预算 16,200 字节。不能让它抹掉已验证的突发能力。
#[test]
fn startup_burst_admits_one_large_update_only_with_evidence() {
    use crate::video_idr_demand::{DeltaAdmission, evaluate_delta_admission_with_rb};
    let t = Instant::now();
    let first = t + Duration::from_millis(536);
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    fb.estimator.lock().unwrap().watch_keyframe(1, 170_757, t);
    fb.ingest_datagram(&receipt(1, 170_757), first);
    let bounds = DeliveryRateBounds {
        r0_bps: 202_500,
        policy_cap_bps: 375_000,
        cwnd_cap_bps: None,
        aggregate_display_cap_bps: None,
    };
    let f = 35_672;
    let b = 16_200;
    let send = |rate, debt, ms| {
        evaluate_delta_admission_with_rb(debt, f, b, bounds.r0_bps, rate, Duration::from_millis(ms))
    };
    for i in 1..=5 {
        let sent = first + Duration::from_millis(i * 150);
        fb.note_delta(i * 2, 4_100, false, sent);
        let mut ack = receipt(i * 2, 170_757 + i as usize * 4_100);
        if let DatagramPacket::VideoDeliveryFeedback {
            receiver_elapsed_us,
            ..
        } = &mut ack
        {
            *receiver_elapsed_us += i * 150_000;
        }
        let at = sent + Duration::from_millis(45);
        fb.ingest_datagram(&ack, at);
        if i < 3 {
            assert_eq!(
                send(fb.delta_rb_bps(bounds, at, f, b), 0, 159),
                DeltaAdmission::Drop
            );
        }
    }
    let now = first + Duration::from_millis(875);
    let normal = fb.effective_rb_bps(bounds, now);
    assert_eq!(send(normal, 0, 159), DeltaAdmission::Drop);
    assert_eq!(fb.delta_rb_bps(bounds, now, b, b), normal);
    let burst = fb.delta_rb_bps(bounds, now, f, b);
    assert_eq!(send(burst, 0, 159), DeltaAdmission::Admit, "rate={burst}");
    assert!(burst <= 170_757 * 850 / 536);
    assert_eq!(send(burst, 1, 159), DeltaAdmission::Drop);
    assert_eq!(send(burst, 0, 120), DeltaAdmission::Drop);
    for limited in [
        DeliveryRateBounds {
            cwnd_cap_bps: Some(190_000),
            ..bounds
        },
        DeliveryRateBounds {
            aggregate_display_cap_bps: Some(190_000),
            ..bounds
        },
        DeliveryRateBounds {
            policy_cap_bps: 190_000,
            ..bounds
        },
    ] {
        assert!(fb.delta_rb_bps(limited, now, f, b) <= 190_000);
    }
    assert!(fb.delta_rb_bps(bounds, now + Duration::from_millis(280), f, b) < 100_000);
    fb.sync_identity(2, 0, 0, None);
    assert_eq!(fb.delta_rb_bps(bounds, now, f, b), bounds.r0_bps);
}

/// 用现场两次首图的大小与签收时间，配合可控的回程抖动。每 140 ms 一批增量，累计字节精确。
/// 同时支持慢首图、最后回执过期以及静止重启的负对照。
fn rate_after_jitter(
    size: usize,
    roundtrip: u64,
    flights: &[u64],
    wait: u64,
    idle: bool,
    r0: u64,
) -> u64 {
    let fb = SenderFeedbackHandle::new(0, true);
    let t = Instant::now();
    fb.sync_identity(0, 0, 0, None);
    fb.estimator.lock().unwrap().watch_keyframe(1, size, t);
    let first = t + Duration::from_millis(roundtrip);
    fb.ingest_datagram(&receipt(1, size), first);
    let mut now = first;
    for (idx, &flight) in flights.iter().enumerate() {
        let i = idx as u64 + 1;
        let sent = first + Duration::from_millis(140 * i);
        fb.note_delta(i + 1, 6_000, false, sent);
        let mut pkt = receipt(i + 1, size + (idx + 1) * 6_000);
        if let DatagramPacket::VideoDeliveryFeedback {
            receiver_elapsed_us,
            ..
        } = &mut pkt
        {
            *receiver_elapsed_us += (140 * i + flight) * 1_000;
        }
        now = sent + Duration::from_millis(flight);
        fb.ingest_datagram(&pkt, now);
    }
    if idle {
        fb.note_delta(22, 800, true, now);
    }
    fb.delta_rb_bps(
        DeliveryRateBounds {
            r0_bps: r0,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        },
        now + Duration::from_millis(wait),
        24_615,
        18_000,
    )
}

/// 实测两个失败点的判定式。两段相隔的回执偶发 50 ms 偏移，所有确认都在期限内。
/// 第一个点先清 2,127 字节旧债，第二个点只剩 156 ms；不能把已实收的首图当成不存在。
#[test]
fn jittered_startup_does_not_replace_capacity_with_idle_goodput() {
    for (size, ms, r0, frame, remain) in [
        (170_770, 541, 202_500, 20_595, 148),
        (170_753, 553, 225_000, 24_615, 156),
    ] {
        for pattern in [
            [35, 47, 41, 31, 49, 34, 42, 90],
            [44, 31, 57, 64, 29, 44, 138, 58],
        ] {
            let rate = rate_after_jitter(size, ms, &pattern, 40, false, r0);
            assert!(rate * remain >= frame * 1_000, "frame={frame}, rate={rate}");
            assert!(rate <= size as u64 * 850 / ms);
        }
    }
}

/// 当新证据显示持续堵塞、时限已过或进入静止阶段，不允许以首图补齐低吞吐。
#[test]
fn jittered_startup_fails_closed_when_receipts_stop() {
    let quick = [35, 47, 41, 31, 49, 34, 42, 90];
    for rate in [
        rate_after_jitter(170_770, 1_600, &quick, 40, false, 202_500),
        rate_after_jitter(170_770, 541, &quick, 260, false, 202_500),
        rate_after_jitter(170_770, 541, &quick, 40, true, 202_500),
        rate_after_jitter(
            170_770,
            541,
            &[30, 32, 33, 50, 48, 51, 122, 150],
            40,
            false,
            202_500,
        ),
        rate_after_jitter(
            170_770,
            541,
            &[30, 32, 33, 50, 48, 51, 40, 172],
            40,
            false,
            202_500,
        ),
    ] {
        assert!(rate * 160 < 20_595_000, "rate={rate}");
    }
}

/// 开场已过，第一批数据后采集稀疏。下一批 19 KB 从第一次发送到整批签收共用 85 ms。
/// 这证明链路能送完 23,689 B 的现场增量。与两个回执间的 200 ms 间隔无关。
#[test]
fn active_batch_uses_verified_wire_span_not_the_gap_between_updates() {
    for (delay, mismatch, idle, stale, expected) in [
        (85, false, false, false, true),
        (140, false, false, false, false),
        (85, true, false, false, false),
        (85, false, true, false, false),
        (85, false, false, true, false),
    ] {
        let t = Instant::now();
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        fb.estimator.lock().unwrap().watch_keyframe(1, 170_765, t);
        fb.ingest_datagram(&receipt(1, 170_765), t + Duration::from_millis(538));
        let mut now = t;
        for (seq, sent_ms, flight_ms, bytes, total) in [
            (2, 3_000, 80, 6_000, 176_765),
            (3, 3_200, delay, 9_000, 185_765),
            (4, 3_225, delay - 25, 10_000, 195_765),
        ] {
            let sent = t + Duration::from_millis(sent_ms);
            fb.note_delta(seq, bytes, false, sent);
            if seq == 3 {
                continue;
            }
            now = sent + Duration::from_millis(flight_ms);
            let mut ack = receipt(seq, total - usize::from(mismatch && seq == 4));
            if let DatagramPacket::VideoDeliveryFeedback {
                receiver_elapsed_us,
                ..
            } = &mut ack
            {
                *receiver_elapsed_us += (sent_ms + flight_ms - 538) * 1000;
            }
            fb.ingest_datagram(&ack, now);
        }
        if idle {
            fb.note_delta(5, 800, true, now);
        }
        let bounds = DeliveryRateBounds {
            r0_bps: 272_250,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        };
        let when = now + Duration::from_millis(if stale { 570 } else { 25 });
        let rate = fb.delta_rb_bps(bounds, when, 23_689, 21_780);
        assert_eq!(
            rate * 159 >= 23_689_000,
            expected,
            "duration={delay} rate={rate} mismatch={mismatch} idle={idle} stale={stale}"
        );
        if expected {
            assert_eq!(rate, 19_000 * 850 / 85);
            assert!(fb.effective_rb_bps(bounds, when) < 100_000);
            assert!(
                fb.delta_rb_bps(
                    DeliveryRateBounds {
                        cwnd_cap_bps: Some(100_000),
                        ..bounds
                    },
                    when,
                    23_689,
                    21_780
                ) <= 100_000
            );
        }
    }
}
