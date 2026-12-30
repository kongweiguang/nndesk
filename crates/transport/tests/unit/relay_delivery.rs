//! 在真实回执时序上核对交付速率，覆盖早到、迟到、错序与限速。
//! @author kongweiguang

use super::*;

/// 3 Mbps 实测。第 5 个 701 B 小包迟到，后面两次已追平。不能因为它丢掉 18,033 B 画面。
/// 改变小包回程耗时，并对照最后两次回执仍在持续迟到的链路。
#[test]
fn tiny_late_delivery_is_not_an_independent_throughput_window() {
    for delay in [101, 114, 132, 151] {
        for slow in [false, true] {
            let samples = [
                (2, 175_810, 68, 48, 116_700),
                (3, 177_880, 205, 38, 243_801),
                (4, 181_602, 343, 45, 389_100),
                (5, 182_303, 409, delay, 524_200),
                (8, 185_302, 615, if slow { 155 } else { 39 }, 656_200),
                (10, 194_405, 752, if slow { 159 } else { 56 }, 807_900),
            ];
            let rate = replay_receipts(0, &samples, 225_000);
            assert_eq!(rate * 148 >= 18_033_000, !slow, "delay={delay} rate={rate}");
            assert!(rate <= 225_000);
        }
    }
}

/// 第二个保活已发送而第一个才回执，两个保活都不能成为局部更新的吞吐基线。
#[test]
fn delayed_heartbeat_cannot_revive_the_pre_idle_rate() {
    let t = Instant::now();
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    let mut gop = GopStreamEstimator::new(t);
    fb.track_keyframe(&mut gop, 1, 80_545);
    fb.ingest_datagram(&receipt(1, 80_545), t);
    fb.note_delta(2, 5000, true, t + Duration::from_millis(750));
    fb.note_delta(3, 1000, true, t + Duration::from_millis(1500));
    for (seq, bytes, ms) in [(2, 85_545, 1510), (3, 86_545, 1580)] {
        let mut packet = receipt(seq, bytes);
        if let DatagramPacket::VideoDeliveryFeedback {
            receiver_elapsed_us,
            ..
        } = &mut packet
        {
            *receiver_elapsed_us += ms * 1000;
        }
        assert!(
            !fb.ingest_datagram(&packet, t + Duration::from_millis(ms)),
            "seq={seq}"
        );
    }
}

/// 模拟静置时三次保活及恢复首帧。保活必须推进累计量，不能与空闲时长一起参与测速。
#[test]
fn idle_heartbeats_do_not_turn_into_a_slow_throughput_sample() {
    for (pulses, lost) in [
        ([2061, 1999, 1197], false),
        ([1977, 1969, 1969], false),
        ([1977, 1969, 1969], true),
    ] {
        let t = Instant::now();
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        let mut gop = GopStreamEstimator::new(t);
        fb.track_keyframe(&mut gop, 1, 80_545);
        fb.ingest_datagram(&receipt(1, 80_545), t);
        let bounds = DeliveryRateBounds {
            r0_bps: 225_000,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        };
        let mut total = 80_545;
        for (seq, ms, size, idle) in [
            (2, 130, 9_000, false),
            (3, 920, pulses[0], true),
            (4, 1700, pulses[1], true),
            (5, 2480, pulses[2], true),
            (6, 3010, 2465, false),
            (7, 3140, 8320, false),
        ] {
            let sent = t + Duration::from_millis(ms);
            fb.note_delta(seq, size, idle, sent);
            total += size;
            if lost && idle {
                continue;
            }
            let mut packet = receipt(seq, total);
            if let DatagramPacket::VideoDeliveryFeedback {
                receiver_elapsed_us,
                ..
            } = &mut packet
            {
                *receiver_elapsed_us += ms * 1000;
            }
            let now = sent + Duration::from_millis(35);
            let changed = fb.ingest_datagram(&packet, now);
            assert_eq!(changed, seq == 2 || seq == 7, "seq={seq}");
            if (3..=6).contains(&seq) {
                assert_eq!(fb.effective_rb_bps(bounds, now), 225_000);
            }
            if seq == 7 {
                assert_eq!(fb.effective_rb_bps(bounds, now), 54_400);
            }
        }
    }
}

/// 短暂抖动后两次及时的实测速率已经能交付 23,830 字节，且不外推到全额。
#[test]
fn two_prompt_receipts_restore_only_demonstrated_rate() {
    let rate = replay_receipts(
        0,
        &[
            (8, 194_948, 639, 43, 690_500),
            (10, 199_108, 774, 39, 819_100),
            (11, 209_224, 841, 148, 987_100),
            (16, 231_792, 1047, 33, 1_087_900),
            (19, 261_501, 1149, 75, 1_231_799),
        ],
        225_000,
    );
    assert!(rate * 159 >= 23_830_000, "rate={rate}");
    assert!(rate <= 29_709 * 850_000_u64 / 143_899);
}

/// 单次迟到的 1957 字节不足一个测速窗口。它不能刷新上次实测，也不能让拥塞无限延长。
#[test]
fn incomplete_rate_sample_does_not_erase_a_confirmed_burst() {
    let samples = [
        (8, 194_577, 638, 45, 688_300),
        (10, 198_236, 774, 41, 820_401),
        (12, 210_581, 910, 75, 980_601),
        (15, 236_867, 1011, 71, 1_086_300),
        (16, 238_824, 1045, 234, 1_263_101),
        (17, 245_824, 1250, 255, 1_468_500),
    ];
    let rate = replay_receipts(0, &samples[..5], 225_000);
    assert!(
        rate * 159 >= 25_932_000 && rate <= 26_286 * 850_000_u64 / 105_699,
        "rate={rate}"
    );
    assert!(replay_receipts(0, &samples, 225_000) * 159 < 25_932_000);
}

/// 发送强度先低后高。首图速率包含回程时间，后面每 150 ms 才有几千字节文字变化。
fn cold_rate(ack_ms: u64, gap: u64, slow: bool, mismatch: bool, ceiling: u64) -> u64 {
    let t = Instant::now();
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    let mut gop = GopStreamEstimator::new(t);
    let ack = fb.estimator.lock().unwrap().watch_keyframe(1, 170_759, t);
    gop.watch_keyframe(ack);
    gop.record_written(170_759, true, t, 225_000);
    let first = t + Duration::from_millis(ack_ms);
    fb.ingest_datagram(&receipt(1, 170_759), first);
    let mut now = first;
    for i in 1_u64..=gap {
        let sent = first + Duration::from_millis(i * 150);
        fb.note_delta(i + 1, 4_100, false, sent);
        let mut packet = receipt(i + 1, 170_759 + i as usize * 4_100 - usize::from(mismatch));
        if let DatagramPacket::VideoDeliveryFeedback {
            receiver_elapsed_us,
            ..
        } = &mut packet
        {
            *receiver_elapsed_us += 150_000 * i;
        }
        now = sent + Duration::from_millis(if slow && i == gap { 170 } else { 35 });
        fb.ingest_datagram(&packet, now);
    }
    fb.effective_rb_bps(
        DeliveryRateBounds {
            r0_bps: 225_000,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: Some(ceiling),
            aggregate_display_cap_bps: None,
        },
        now,
    )
}

/// 两次现场 31,018 和 32,178 字节更新，之前的完整图在 677 和 522 ms 内签收。
#[test]
fn cold_start_uses_only_corroborated_full_frame_throughput() {
    for (ack_ms, frame) in [(677, 31_018), (522, 32_178)] {
        let rate = cold_rate(ack_ms, 5, false, false, 375_000);
        assert!(rate * 158 >= frame * 1_000, "ack_ms={ack_ms}, rate={rate}");
        assert!(rate <= 225_000 && rate <= 170_759 * 850 / (ack_ms - 1));
    }
    assert_eq!(cold_rate(522, 5, false, false, 80_000), 80_000);
}

/// 低速、持续排队、计数偏差、相隔过久都不能用开场峰值解锁大帧。
#[test]
fn cold_start_does_not_assume_capacity_forever_or_on_a_slow_link() {
    for (ack, count, lag, bad) in [
        (1_350, 5, false, false),
        (522, 5, true, false),
        (522, 5, false, true),
        (522, 16, false, false),
        (522, 1, false, false),
    ] {
        let rate = cold_rate(ack, count, lag, bad, 375_000);
        assert!(rate * 160 < 31_018_000, "ack_ms={ack}, rate={rate}");
        if ack == 1_350 {
            assert!(rate < 110_000, "排队中的慢链路不允许用策略速率补齐");
        }
    }
}

/// 重放本地发送和接收端相对时钟。序号跳跃处的字节为两次回执之间各增量帧合计。
fn replay_receipts(early: usize, samples: &[(u64, usize, u64, u64, u64)], r0: u64) -> u64 {
    let t = Instant::now();
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    let mut gop = GopStreamEstimator::new(t);
    fb.track_keyframe(&mut gop, 1, 170_768);
    gop.record_written(170_768, true, t, r0);
    if early > 0 {
        fb.note_delta(2, early, false, t + Duration::from_millis(680));
    }
    fb.ingest_datagram(&receipt(1, 170_768), t + Duration::from_millis(700));
    let mut now = t;
    let mut last = 170_768 + early;
    for &(seq, total, sent_ms, flight_ms, rx_us) in samples {
        let sent = t + Duration::from_millis(700 + sent_ms);
        fb.note_delta(seq, total - last, false, sent);
        last = total;
        let mut packet = receipt(seq, total);
        if let DatagramPacket::VideoDeliveryFeedback {
            receiver_elapsed_us,
            ..
        } = &mut packet
        {
            *receiver_elapsed_us += rx_us;
        }
        now = sent + Duration::from_millis(flight_ms);
        fb.ingest_datagram(&packet, now);
    }
    fb.effective_rb_bps(
        DeliveryRateBounds {
            r0_bps: r0,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        },
        now,
    )
}

/// 实测首个增量早于首图回执写入。它的 13,099 字节不能从后续校验里消失。
#[test]
fn replay_early_delta_preserves_exact_accounting() {
    let samples = [
        (4, 188_976, 148, 38, 203_800),
        (6, 193_434, 290, 94, 400_600),
        (9, 197_030, 493, 33, 542_700),
        (11, 211_604, 631, 58, 706_700),
        (14, 222_518, 765, 33, 815_000),
    ];
    let rate = replay_receipts(13_099, &samples, 225_000);
    assert!(rate * 150 >= 22_071_000, "early rate={rate}");
}

/// 24 KB 的一帧迟到，随后追平。只用两端都实测达到的吞吐量，不能外推空闲容量。
#[test]
fn replay_measured_burst_after_one_late_receipt() {
    let mut samples = [
        (10, 197_282, 784, 49, 835_100),
        (12, 214_392, 921, 29, 952_500),
        (13, 239_240, 963, 132, 1_095_000),
        (18, 264_134, 1130, 74, 1_206_700),
    ];
    let rate = replay_receipts(0, &samples, 225_000);
    assert!(rate * 159 >= 23_078_000, "burst rate={rate}");
    assert!(rate <= 49_742 * 850_000_u64 / 254_200);
    samples[3].3 = 140;
    assert!(replay_receipts(0, &samples, 225_000) * 159 < 23_078_000);
}

/// 连续三次及时、累计量一致且跟得上发送节奏。旧的低速样本不能阻碍中等负载恢复。
#[test]
fn replay_moderate_load_recovers_without_exceeding_slot() {
    let rate = replay_receipts(
        0,
        &[
            (93, 192_200, 465, 55, 495_500),
            (95, 205_300, 576, 71, 636_400),
            (99, 211_303, 721, 35, 748_500),
            (102, 226_477, 824, 58, 875_500),
        ],
        150_375,
    );
    assert!(
        rate * 154 >= 12_489_000 && rate <= 150_375,
        "moderate rate={rate}"
    );
}

/// 复现 3 Mbps 下两组真实回执。中间一次突发或抖动不能抹掉整个交付窗口的空闲证据。
#[test]
fn measured_sparse_windows_tolerate_one_short_lived_jitter() {
    for (r0, bytes, times, flight, received, next) in [
        (
            103_375,
            [17_508, 3_565, 8_508],
            [0, 133, 270],
            [35, 39, 28],
            [0, 135, 262],
            10_407,
        ),
        (
            157_500,
            [1_268, 5_300, 4_884],
            [0, 138, 275],
            [27, 89, 53],
            [0, 198, 299],
            19_670,
        ),
    ] {
        let t = Instant::now();
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        let mut gop = GopStreamEstimator::new(t);
        fb.track_keyframe(&mut gop, 1, 170_028);
        gop.record_written(170_028, true, t, r0);
        fb.ingest_datagram(&receipt(1, 170_028), t);
        let mut total = 170_028;
        for i in 0..3 {
            let seq = i as u64 + 2;
            total += bytes[i];
            let sent = t + Duration::from_millis(400 + times[i]);
            fb.note_delta(seq, bytes[i], false, sent);
            let mut packet = receipt(seq, total);
            if let DatagramPacket::VideoDeliveryFeedback {
                receiver_elapsed_us,
                ..
            } = &mut packet
            {
                *receiver_elapsed_us += 400_000 + 1_000 * received[i];
            }
            fb.ingest_datagram(&packet, sent + Duration::from_millis(flight[i]));
        }
        let bounds = DeliveryRateBounds {
            r0_bps: r0,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        };
        let now = t + Duration::from_millis(400 + times[2] + flight[2] + 110);
        let rate = fb.effective_rb_bps(bounds, now);
        assert!(rate * 159 >= next * 1_000, "r0={r0}, rate={rate}");
    }
}

/// 只在首图已签收、连续两段回执紧跟发送时钟、且没有拥塞迹象时接受应用限速证据。
/// 模拟 3 Mbps 中继上 19,273 字节的滚动更新，之前每 210 ms 才产生约 4 KiB。
#[test]
fn sparse_updates_do_not_masquerade_as_a_slow_link() {
    for (gap_ms, flight_ms, mismatch, sparse) in [
        (210, 35, false, true),
        (150, 35, false, false),
        (210, 130, false, false),
        (210, 35, true, false),
    ] {
        let t = Instant::now();
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        let mut gop = GopStreamEstimator::new(t);
        fb.track_keyframe(&mut gop, 1, 80_028);
        gop.record_written(80_028, true, t, 202_500);
        fb.ingest_datagram(&receipt(1, 80_028), t);
        let bounds = DeliveryRateBounds {
            r0_bps: 202_500,
            policy_cap_bps: 375_000,
            cwnd_cap_bps: None,
            aggregate_display_cap_bps: None,
        };
        let mut now = t;
        for i in 1..=3 {
            now = t + Duration::from_millis(210 * i + flight_ms);
            fb.note_delta(1 + i, 4096, false, t + Duration::from_millis(gap_ms * i));
            let mut packet = receipt(1 + i, 80_028 + (4096 - usize::from(mismatch)) * i as usize);
            if let DatagramPacket::VideoDeliveryFeedback {
                receiver_elapsed_us,
                ..
            } = &mut packet
            {
                *receiver_elapsed_us += 210_000 * i;
            }
            fb.ingest_datagram(&packet, now);
            if i == 1 && mismatch {
                // 4,095 字节不足速率估算窗口，按已有规则回到保守单屏速率。
                assert_eq!(fb.effective_rb_bps(bounds, now), bounds.r0_bps);
            } else if i < 3 {
                assert!(fb.effective_rb_bps(bounds, now) < 20_000);
            }
        }
        let burst = fb.effective_rb_bps(bounds, now);
        assert_eq!(burst * 159 >= 19_273_000, sparse);
        assert!(burst <= bounds.r0_bps);
        assert!(
            fb.effective_rb_bps(
                DeliveryRateBounds {
                    cwnd_cap_bps: Some(5000),
                    ..bounds
                },
                now
            ) <= 5000
        );
        assert!(fb.effective_rb_bps(bounds, now + Duration::from_millis(301)) < 20_000);
        fb.sync_identity(2, 0, 0, None);
        assert_eq!(fb.effective_rb_bps(bounds, now), bounds.r0_bps);
    }
}
