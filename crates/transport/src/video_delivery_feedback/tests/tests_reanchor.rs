//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 1~2fps 静止保活脉冲与超过 600ms 的静默间隔必须重新锚定反馈基线，绝不把 `R_b` 压塌至远低于 `R_0`。
#[test]
fn keepalive_and_stale_gap_reanchor_baseline_without_collapsing_rb() {
    let t0 = Instant::now();
    let r0 = 500_000;
    let b = bounds(r0, 6_250_000, None, None);
    let identity = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    };

    // 子场景 1：短保活脉冲（< 600ms）覆盖或跨越 `idle_through_seq` 时重新锚定基线，不以长空闲拉低 `R_b`。
    let mut est = VideoDeliveryFeedbackEstimator::new(true);
    est.sync_identity(identity);
    est.note_sent_frame(1_000, false);
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    est.note_sent_frame(500_000, false);
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 501_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        4_250_000
    );

    // 发送保活帧 3（500ms 静止间隔后仅携带 6 KB），跨越保活帧号的样本必须仅重锚定基线而不压塌 `R_b`。
    est.note_keepalive_frame(3);
    est.note_sent_frame(6_000, false);
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 3,
            received_wire_bytes: 507_000,
            receiver_elapsed_us: 610_000,
        },
        t0 + Duration::from_millis(600),
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(600)),
        4_250_000
    );

    // 恢复活跃运动后，新窗口必须从重锚定的帧 3 干净起算（而非跨 600ms 空闲平均）。
    // 使用 had_pressure = true：若误跨帧 2..4 计算会跌至约 433_500 (< r0)，正确重锚定后为
    // 0.65 * (300_000 * 10 * 0.85) + 0.35 * 4_250_000 = 3_145_000。
    est.note_sent_frame(300_000, true);
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 4,
            received_wire_bytes: 807_000,
            receiver_elapsed_us: 710_000,
        },
        t0 + Duration::from_millis(700),
    ));
    let after_keepalive = est.effective_rb_bps(b, t0 + Duration::from_millis(700));
    assert_eq!(after_keepalive, 3_145_000);
    assert!(
        after_keepalive >= r0,
        "保活恢复后不应跌破 R_0：{after_keepalive}"
    );

    // 子场景 2：超过 600ms 过期门限的静默间隔必须重锚定并清空旧估值，严格回到 R_0 而不除以长间隔压塌 R_b。
    let mut stale = VideoDeliveryFeedbackEstimator::new(true);
    stale.sync_identity(identity);
    stale.note_sent_frame(1_000, false);
    assert!(!stale.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    stale.note_sent_frame(400_000, false);
    assert!(stale.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 401_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        stale.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        3_400_000
    );
    // 1.5s 静默后仅到 10 KB；若误用跨间隔均值会塌缩至约 5.7 KB/s，且绝不可复活过期旧估值。
    stale.note_sent_frame(10_000, false);
    assert!(!stale.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 3,
            received_wire_bytes: 411_000,
            receiver_elapsed_us: 1_610_000,
        },
        t0 + Duration::from_millis(1_600),
    ));
    assert_eq!(
        stale.effective_rb_bps(b, t0 + Duration::from_millis(1_600)),
        r0
    );

    // 子场景 3：连续保活帧 seq 10、11 且先收到 feedback 10 时不得误清 idle_through_seq，
    // 也不得复活被应用受限抑制的冷启动低估值或永久续期过期低估值。
    let mut suppressed = VideoDeliveryFeedbackEstimator::new(true);
    suppressed.sync_identity(identity);
    suppressed.note_sent_frame(1_000, false);
    assert!(!suppressed.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 9,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    suppressed.note_sent_frame(8_000, false);
    assert!(suppressed.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 10,
            received_wire_bytes: 9_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        suppressed.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        r0
    );
    // 连续发送保活 11、12：先到达 11 时仍应保留 idle_through_seq=12 并保持 R_0 托底不复活 68_000。
    suppressed.note_keepalive_frame(11);
    suppressed.note_keepalive_frame(12);
    suppressed.note_sent_frame(6_000, false);
    assert!(!suppressed.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 11,
            received_wire_bytes: 15_000,
            receiver_elapsed_us: 410_000,
        },
        t0 + Duration::from_millis(400),
    ));
    assert_eq!(suppressed.idle_through_seq, Some(12));
    assert_eq!(
        suppressed.effective_rb_bps(b, t0 + Duration::from_millis(400)),
        r0
    );
    // 12 到达时仍被拦截并清除 idle_through_seq；且不续期过期计时，超过 600ms 后严格回退 R_0。
    suppressed.note_sent_frame(6_000, false);
    assert!(!suppressed.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 12,
            received_wire_bytes: 21_000,
            receiver_elapsed_us: 610_000,
        },
        t0 + Duration::from_millis(600),
    ));
    assert_eq!(suppressed.idle_through_seq, None);
    assert_eq!(
        suppressed.effective_rb_bps(b, t0 + Duration::from_millis(600)),
        r0
    );

    // 子场景 4：饱和低估值后反复收到保活脉冲，不得无限刷新 last_updated_at 将 R_b 锁死在 R_0 以下。
    let mut sat_idle = VideoDeliveryFeedbackEstimator::new(true);
    sat_idle.sync_identity(identity);
    sat_idle.note_sent_frame(1_000, false);
    assert!(!sat_idle.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    sat_idle.note_sent_frame(80_000, true);
    assert!(sat_idle.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 13_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        sat_idle.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        102_000
    );
    sat_idle.note_keepalive_frame(3);
    sat_idle.note_sent_frame(6_000, false);
    assert!(!sat_idle.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 3,
            received_wire_bytes: 19_000,
            receiver_elapsed_us: 610_000,
        },
        t0 + Duration::from_millis(600),
    ));
    assert_eq!(
        sat_idle.effective_rb_bps(b, t0 + Duration::from_millis(750)),
        r0
    );
}

/// 应用受限轻负载（无积压且无未偿还借债）绝不将 `R_b` 拉低至 `R_0` 以下；
/// 真实拥塞饱和链路（存在排队积压或借债压力）仍可快速收敛至 `R_0` 以下以保留 V3 保护。
#[test]
fn app_limited_low_motion_does_not_drag_rb_below_r0_while_saturated_link_does() {
    let t0 = Instant::now();
    let r0 = 600_000;
    let b = bounds(r0, 6_250_000, None, None);
    let identity = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: None,
        display_id: 0,
    };

    // 子场景 1：已有高容量估值时，应用受限轻负载（had_pressure = false）不拉低 R_b。
    let mut est = VideoDeliveryFeedbackEstimator::new(true);
    est.sync_identity(identity);
    est.note_sent_frame(1_000, false);
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    est.note_sent_frame(500_000, false);
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 501_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        4_250_000
    );

    est.note_sent_frame(8_000, false);
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 3,
            received_wire_bytes: 509_000,
            receiver_elapsed_us: 210_000,
        },
        t0 + Duration::from_millis(200),
    ));
    assert_eq!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(200)),
        4_250_000
    );

    // 同一估计器切入真实拥塞压力窗口（had_pressure = true）后必须快速下探低于 R_0。
    for step in 0..2u64 {
        let now = t0 + Duration::from_millis(300 + step * 100);
        est.note_sent_frame(80_000, true);
        assert!(est.ingest(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: 4 + step,
                received_wire_bytes: 509_000 + (step + 1) * 12_000,
                receiver_elapsed_us: 210_000 + (step + 1) * 100_000,
            },
            now,
        ));
    }
    assert!(
        est.effective_rb_bps(b, t0 + Duration::from_millis(400)) > r0,
        "两次快降仍未跌破 R_0 时继续验证第三次压力窗口"
    );
    est.note_sent_frame(80_000, true);
    assert!(est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 6,
            received_wire_bytes: 545_000,
            receiver_elapsed_us: 510_000,
        },
        t0 + Duration::from_millis(500),
    ));
    let saturated_rb = est.effective_rb_bps(b, t0 + Duration::from_millis(500));
    assert!(
        saturated_rb < r0,
        "持续拥塞压力窗口必须允许 R_b 跌破 R_0：{saturated_rb}"
    );

    // 子场景 2：首条有效样本即应用受限低运动时，effective_rb_bps 仍应钳在 min(R_0, upper) 以上而不跌破 R_0。
    let mut cold = VideoDeliveryFeedbackEstimator::new(true);
    cold.sync_identity(identity);
    cold.note_sent_frame(1_000, false);
    assert!(!cold.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    cold.note_sent_frame(8_000, false);
    assert!(cold.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 9_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        cold.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        r0
    );
    // 边界检查：upper < r0 时必须安全钳至 upper，不发生 clamp panic。
    let tight = bounds(r0, 200_000, None, None);
    assert_eq!(
        cold.effective_rb_bps(tight, t0 + Duration::from_millis(100)),
        200_000
    );

    // 子场景 3：首条有效样本即存在发送压力时，必须允许立即跌破 R_0。
    let mut sat = VideoDeliveryFeedbackEstimator::new(true);
    sat.sync_identity(identity);
    sat.note_sent_frame(1_000, false);
    assert!(!sat.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 1_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    sat.note_sent_frame(80_000, true);
    assert!(sat.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 13_000,
            receiver_elapsed_us: 110_000,
        },
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(
        sat.effective_rb_bps(b, t0 + Duration::from_millis(100)),
        102_000
    );
}
