//! 按现场关键帧大小重放 1.8 Mbps 自建中继冷启动，使用真正的排空和准入逻辑。
//! @author kongweiguang

use super::*;
use crate::video_gop_stream::{GopBudgetStep, GopStreamEstimator, evaluate_gop_budget_step};
use crate::video_idr_demand::{compute_relay_link_pacing, relay_delta_deadline};
use nndesk_domain::TransportPathKind;

const PAYLOADS: [usize; 10] = [
    99_730, 74_907, 74_734, 74_927, 91_467, 94_562, 95_684, 94_923, 95_076, 94_634,
];
const SEQ: u64 = 304;

/// 现场两次写后回调均落在三拍内。只合并一个自动刷新，不干涉后续丢帧和独立屏幕。
#[test]
fn abr_can_consume_one_recent_complete_repair_only() {
    let now = Instant::now();
    for delay in [422, 618] {
        let mut main = VideoFrameBacklog::new(Default::default());
        let mut sub = VideoFrameBacklog::new(Default::default());
        let abr = now + Duration::from_millis(delay);
        main.note_relay_repair(0, 0, now);
        assert!(!sub.take_relay_repair(abr));
        assert!(main.take_relay_repair(abr));
        assert!(!main.take_relay_repair(abr));
    }
}

/// 过期、暂停、换路、又一次在途失败与旧代次的迟到写入都不得压制新恢复。
#[test]
fn abr_repair_is_cleared_on_new_failures_or_epoch_changes() {
    let now = Instant::now();
    for scenario in 0..6 {
        let mut q = VideoFrameBacklog::new(Default::default());
        q.note_relay_repair(0, 0, now);
        match scenario {
            0 => {
                assert!(!q.take_relay_repair(now + Duration::from_millis(751)));
            }
            1 => q.clear_for_budget_pause(),
            2 => q.reset_for_route_epoch(2),
            3 => q.record_in_flight_reset(),
            4 => {
                q.on_hub_budget_pause(1);
                q.note_relay_repair(0, 0, now);
            }
            _ => {
                q.reset_for_route_epoch(2);
                q.note_relay_repair(0, 0, now);
            }
        }
        assert!(!q.take_relay_repair(now));
    }
}

#[path = "relay_delivery.rs"]
mod relay_delivery;

#[path = "relay_startup.rs"]
mod relay_startup;

#[path = "relay_receipts.rs"]
mod relay_receipts;

/// 直连、废弃的路径和切回中继共用一个发送句柄。只有仍在使用的中继才应采样突发策略。
#[test]
fn only_live_relay_samples_delta_burst_limits() {
    let sender = SenderFeedbackHandle::new(0, true);
    let mut samples = 0;
    for (strict_relay_pacing, route_changed, expected) in [
        (true, false, 1),
        (true, true, 1),
        (false, false, 1),
        (false, true, 1),
        (true, false, 2),
    ] {
        let pacing = GopPacingSample {
            slot_bps: 375_000,
            budget_bytes: 30_000,
            route_changed,
            strict_relay_pacing,
        };
        let rate = sender.sample_delta_rate(&pacing, 90_000, || {
            samples += 1;
            sender
                .burst_policy
                .bounds(TransportPathKind::Relay, 25, 1, pacing.slot_bps, None)
        });
        assert_eq!(samples, expected);
        assert_eq!(rate, pacing.slot_bps);
    }
}

/// 即使链路可以更快，3 Mbps 的自建上限和更低的协商档位都必须生效。
#[test]
fn published_burst_ceiling_cannot_exceed_a_smaller_user_limit() {
    use crate::abr::{AbrConfig, AbrController, RelayCapPolicy};
    use crate::video_burst_policy::VideoBurstPolicy;
    let policy = VideoBurstPolicy::default();
    for max_bitrate_kbps in [16_000, 2_500] {
        let cfg = AbrConfig {
            max_bitrate_kbps,
            ..AbrConfig::default()
        }
        .with_relay_policy(RelayCapPolicy::Custom { cap_kbps: 3_000 });
        policy.publish(&AbrController::new(cfg));
        let limits = policy.bounds(TransportPathKind::Relay, 25, 1, 225_000, None);
        assert_eq!(
            limits.policy_cap_bps,
            u64::from(max_bitrate_kbps.min(3_000)) * 125
        );
    }
}

/// 提交编码策略后，已有的发送槽位也应按自建上限执行。对照公共默认、受限出口和充裕出口。
#[test]
fn published_burst_policy_reaches_both_existing_and_future_slots() {
    use crate::abr::{AbrConfig, AbrController, RelayCapPolicy};
    use crate::video_burst_policy::VideoBurstPolicy;
    use crate::video_idr_demand::{DeltaAdmission, evaluate_delta_admission_with_rb};
    let policy = VideoBurstPolicy::default();
    let first = policy.clone();
    let path = TransportPathKind::Relay;
    assert_eq!(
        first.bounds(path, 25, 1, 225_000, None).policy_cap_bps,
        500_000
    );
    let mut abr = AbrController::new(AbrConfig::default());
    for (cap_kbps, bytes, should_admit) in [
        (16_000, 100_000, true),
        (3_000, 68_000, false),
        (4_000, 68_000, true),
    ] {
        abr.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps });
        policy.publish(&abr);
        let later = policy.clone();
        for slot in [&first, &later] {
            let b = slot.bounds(path, 25, 1, 225_000, None);
            let confirmed = b.effective_upper_bound_bps().min(900_000);
            let verdict = evaluate_delta_admission_with_rb(
                0,
                bytes,
                18_000,
                b.r0_bps,
                confirmed,
                Duration::from_millis(159),
            );
            assert_eq!(verdict == DeltaAdmission::Admit, should_admit, "{cap_kbps}");
            assert_eq!(b.policy_cap_bps, u64::from(cap_kbps) * 125);
            for rtt in [0, 160, 280, 600, 1200] {
                for kind in [path, TransportPathKind::Connecting] {
                    let multi = slot.bounds(kind, rtt, 2, 100_000, Some(240_000));
                    let cap = u64::from(abr.effective_bitrate_cap_for(kind, rtt)) * 125;
                    assert_eq!(multi.policy_cap_bps, cap / 2);
                    assert_eq!(multi.cwnd_cap_bps, Some(120_000));
                    assert_eq!(multi.r0_bps, 100_000);
                }
            }
        }
    }
    abr.set_relay_cap_policy(RelayCapPolicy::PublicDefault);
    policy.publish(&abr);
    assert_eq!(
        first.bounds(path, 280, 0, 50_000, None).policy_cap_bps,
        250_000
    );
}

/// 用显式单调时钟重放 1440p 滚动帧，测试线程即使被抢占也不会提前排空。
#[test]
fn bounded_recheck_before_a_large_delta_prevents_redundant_idr() {
    let t = Instant::now();
    let pacing = GopPacingSample {
        slot_bps: 299_500,
        budget_bytes: 23_960,
        route_changed: false,
        strict_relay_pacing: true,
    };
    let deadline = relay_delta_deadline();
    for (debt, frame, reroute) in [
        (1_853, 37_900, false),
        (5_990, 30_000, true),
        (13_000, 37_900, false),
    ] {
        let mut gop = GopStreamEstimator::new(t);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, SEQ, 91_197);
        gop.record_written(91_197, true, t, pacing.slot_bps);
        fb.ingest_datagram(&receipt(SEQ, 91_197), t);
        gop.record_written(debt, false, t, pacing.slot_bps);

        let (unsent, first) =
            gop.evaluate_send_budget(t, &pacing, pacing.slot_bps, frame, deadline);
        assert_eq!(unsent, debt as u64);
        assert_eq!(
            evaluate_gop_budget_step(&pacing, unsent, frame, deadline),
            GopBudgetStep::Drop
        );
        if debt == 13_000 {
            assert_eq!(first, GopBudgetStep::Drop);
            continue;
        }
        let GopBudgetStep::Wait(delay) = first else {
            panic!("旧债可及时排空，理应等候后复核，实际为 {first:?}");
        };
        assert!(delay > Duration::ZERO && delay < deadline);
        let next = GopPacingSample {
            route_changed: reroute,
            ..pacing
        };
        let expected = if reroute {
            GopBudgetStep::Drop
        } else {
            GopBudgetStep::Ready
        };
        assert_eq!(
            gop.evaluate_send_budget(t + delay, &next, next.slot_bps, frame, deadline - delay),
            (0, expected)
        );
    }
}

/// 构造接收端完整读取一帧后回报的累计线缆字节数，包含真实的 28 字节视频帧头。
fn receipt(seq: u64, bytes: usize) -> DatagramPacket {
    DatagramPacket::VideoDeliveryFeedback {
        route_epoch: 1,
        display_id: 0,
        latest_frame_seq: seq,
        received_wire_bytes: bytes as u64,
        receiver_elapsed_us: 66_000,
    }
}

/// 现场时序：先写 91 KB 首图，约 1 ms 后双边能力到齐，134–136 ms 后收到匹配的首帧回执。
#[test]
fn first_receipt_after_capability_sync_releases_the_existing_keyframe() {
    for (bytes, delay) in [(91_197, 134), (91_186, 136)] {
        let start = Instant::now();
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, false);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, 1, bytes);
        gop.record_written(bytes, true, start, 225_000);
        fb.set_enabled(true);
        let now = start + Duration::from_millis(delay);
        assert!(gop.estimated_unsent_bytes(now, 225_000) > 60_000);
        assert!(!fb.ingest_datagram(&receipt(1, bytes), now));
        assert!(gop.is_drained(now, 225_000), "首帧签收时协商已完成");
    }
}

/// 允许登记早发的首图，但不得重放未协商时的回包，撤销能力或换代也不能跨边界确认。
#[test]
fn early_registration_never_grants_permission_to_use_unnegotiated_feedback() {
    for case in 0..4 {
        let now = Instant::now();
        let mut gop = GopStreamEstimator::new(now);
        let fb = SenderFeedbackHandle::new(0, false);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, 1, 91_197);
        gop.record_written(91_197, true, now, 225_000);
        if case == 0 {
            fb.ingest_datagram(&receipt(1, 91_197), now);
            fb.set_enabled(true);
        } else {
            match case {
                1 => fb.invalidate(),
                2 => {
                    fb.sync_identity(0, 0, 1, None);
                }
                _ => {
                    fb.set_enabled(true);
                    fb.set_enabled(false);
                }
            }
            fb.set_enabled(true);
            fb.ingest_datagram(&receipt(1, 91_197), now);
        }
        assert_eq!(gop.estimated_unsent_bytes(now, 225_000), 91_197);
    }
}

/// 关键帧写完 33 ms 后增量帧到达，66 ms 时接收方已收完整图，不能再把它估算为在途。
#[test]
fn delivered_large_keyframe_releases_first_delta_before_deadline() {
    let link = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(32),
        None,
        1,
        1_800,
    );
    let pacing = GopPacingSample {
        slot_bps: link.slot_bps,
        budget_bytes: link.budget_bytes,
        route_changed: false,
        strict_relay_pacing: true,
    };
    let mut ready = 0;
    for payload in PAYLOADS {
        let start = Instant::now();
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        let bytes = VIDEO_FRAME_HEADER_SIZE + payload;
        fb.track_keyframe(&mut gop, SEQ, bytes);
        gop.record_written(bytes, true, start, link.slot_bps);
        let now = start + Duration::from_millis(66);
        let remaining = relay_delta_deadline() - Duration::from_millis(33);
        let delta_bytes = (1_024 + VIDEO_FRAME_HEADER_SIZE) as u64;
        let pending = gop.estimated_unsent_bytes(now, link.slot_bps);
        assert!(pending + delta_bytes > link.budget_bytes + link.slot_bps * 127 / 1_000);
        assert!(
            !fb.ingest_datagram(&receipt(SEQ, bytes), now),
            "单次回执不能凭空抬高服务速率"
        );
        let after = gop.estimated_unsent_bytes(now, link.slot_bps);
        if evaluate_gop_budget_step(&pacing, after, delta_bytes, remaining) == GopBudgetStep::Ready
        {
            ready += 1;
        }
    }
    assert_eq!(
        ready,
        PAYLOADS.len(),
        "收到整图确认后首张增量帧仍被旧的排队估算挡住"
    );
}

/// 只观察当前关键帧的有效回执，不得从错屏、错路、乱序、不足一帧或未经协商的反馈获益。
#[test]
fn rejects_mismatched_and_stale_receipts() {
    let start = Instant::now();
    let bytes = 90_028;
    for case in 0..13 {
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, case != 0);
        fb.sync_identity(0, 0, 0, None);
        let mut packet = receipt(SEQ, bytes);
        if case >= 10 {
            fb.ingest_datagram(&receipt(SEQ - 1, 100), start);
        }
        fb.track_keyframe(&mut gop, SEQ, bytes);
        gop.record_written(bytes, true, start, 225_000);
        let DatagramPacket::VideoDeliveryFeedback {
            route_epoch,
            display_id,
            latest_frame_seq,
            received_wire_bytes,
            receiver_elapsed_us,
        } = &mut packet
        else {
            unreachable!();
        };
        match case {
            0 => {}
            1 => *route_epoch = 2,
            2 => *display_id = 1,
            3 => *latest_frame_seq -= 1,
            4 => *latest_frame_seq += 1,
            5 => *received_wire_bytes -= 1,
            6 => {
                fb.sync_identity(0, 1, 0, None);
            }
            7 => fb.set_enabled(false),
            8 => fb.invalidate(),
            9 => {
                fb.sync_identity(0, 0, 1, None);
            }
            10 => *receiver_elapsed_us += 1,
            11 => {
                *received_wire_bytes += 100;
                *receiver_elapsed_us -= 1;
            }
            12 => {
                *received_wire_bytes += 100;
            }
            _ => unreachable!(),
        }
        fb.ingest_datagram(&packet, start);
        assert_eq!(
            gop.estimated_unsent_bytes(start, 225_000),
            bytes as u64,
            "错误回执 {case}"
        );
    }
}

/// 关键帧确认不抵扣后续增量帧，也不能复活过期帧或突破慢速中继的单帧容量。
#[test]
fn ack_preserves_delta_debt_and_deadline_even_on_slow_links() {
    for cap in [350, 1_800, 3_000, 5_000, 14_000] {
        let link = compute_relay_link_pacing(
            TransportPathKind::Relay,
            Duration::from_millis(32),
            None,
            1,
            cap,
        );
        let pacing = GopPacingSample {
            slot_bps: link.slot_bps,
            budget_bytes: link.budget_bytes,
            route_changed: false,
            strict_relay_pacing: true,
        };
        let start = Instant::now();
        let bytes = 90_028;
        let mut gop = GopStreamEstimator::new(start);
        let fb = SenderFeedbackHandle::new(0, true);
        fb.sync_identity(0, 0, 0, None);
        fb.track_keyframe(&mut gop, SEQ, bytes);
        gop.record_written(bytes + VIDEO_FRAME_HEADER_SIZE, true, start, link.slot_bps);
        gop.record_written(1_024, false, start, link.slot_bps);
        let now = start + Duration::from_millis(1);
        fb.ingest_datagram(&receipt(SEQ, bytes), now);
        assert_eq!(gop.estimated_unsent_bytes(now, link.slot_bps), 1_024);
        gop.record_written(64, false, now, link.slot_bps);
        fb.ingest_datagram(&receipt(SEQ, bytes), now);
        assert_eq!(gop.estimated_unsent_bytes(now, link.slot_bps), 1_088);
        assert_eq!(
            evaluate_gop_budget_step(&pacing, 0, 24, Duration::ZERO),
            GopBudgetStep::Drop
        );
        assert_ne!(
            evaluate_gop_budget_step(&pacing, 0, link.slot_bps, relay_delta_deadline()),
            GopBudgetStep::Ready
        );
    }
}

/// 同一路径同时只等待最新关键帧。回包比本地写入完成更早时仍须等整帧成功写入。
#[test]
fn replacement_keyframe_does_not_unlock_another_stream() {
    let start = Instant::now();
    let mut old = GopStreamEstimator::new(start);
    let mut new = GopStreamEstimator::new(start);
    let fb = SenderFeedbackHandle::new(0, true);
    fb.sync_identity(0, 0, 0, None);
    fb.track_keyframe(&mut old, SEQ, 1000);
    old.record_written(1000, true, start, 1000);
    fb.track_keyframe(&mut new, SEQ + 1, 1200);
    fb.ingest_datagram(&receipt(SEQ, 1000), start);
    let mut packet = receipt(SEQ + 1, 2200);
    if let DatagramPacket::VideoDeliveryFeedback {
        receiver_elapsed_us,
        ..
    } = &mut packet
    {
        *receiver_elapsed_us += 5_000;
    }
    assert!(!fb.ingest_datagram(&packet, start));
    new.record_written(1200, true, start, 1000);
    assert_eq!(new.estimated_unsent_bytes(start, 1000), 0);
    assert_eq!(old.estimated_unsent_bytes(start, 1000), 1000);
}
