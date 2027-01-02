//! 主控端单连接多屏线缆序号按屏隔离回归测试：
//! 锁死「主副屏两条独立 `frame_seq` 序列交替到达绝不误判缺口」，
//! 以及缺口、回退、`StreamReset` 基线重建只影响对应 `display_id`。
//!
//! @author kongweiguang

use nndesk_desktop::viewer_wire_seq::{DisplayWireSeqTracker, WireSeqObservation};

#[test]
fn interleaved_independent_display_sequences_never_report_false_gaps() {
    let mut tracker = DisplayWireSeqTracker::new();
    // 主屏 0 与拆出副屏 1 各自从 1 开始递增并交替到达（旧全局单序号实现会在此连续误判缺口）。
    assert_eq!(
        tracker.observe_frame(0, 100, true),
        WireSeqObservation::Baseline
    );
    assert_eq!(
        tracker.observe_frame(1, 1, true),
        WireSeqObservation::Baseline
    );
    for step in 1..=50_u64 {
        assert_eq!(
            tracker.observe_frame(0, 100 + step, false),
            WireSeqObservation::Contiguous
        );
        assert_eq!(
            tracker.observe_frame(1, 1 + step, false),
            WireSeqObservation::Contiguous
        );
    }
}

#[test]
fn gap_is_attributed_only_to_the_display_that_lost_frames() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe_frame(0, 10, true);
    tracker.observe_frame(2, 500, true);
    let secondary = tracker.observe_frame(2, 504, false);
    assert_eq!(secondary, WireSeqObservation::Gap { missing: 3 });
    assert!(secondary.is_gap());
    // 主屏序列不受副屏缺口影响。
    assert_eq!(
        tracker.observe_frame(0, 11, false),
        WireSeqObservation::Contiguous
    );
}

#[test]
fn rewound_sequence_rebaselines_without_gap() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe_frame(1, 900, false);
    let rewound = tracker.observe_frame(1, 1, true);
    assert_eq!(rewound, WireSeqObservation::Rewound);
    assert!(!rewound.is_gap());
    assert_eq!(
        tracker.observe_frame(1, 2, false),
        WireSeqObservation::Contiguous
    );
}

#[test]
fn stream_reset_clears_only_the_target_display_baseline() {
    let mut tracker = DisplayWireSeqTracker::new();
    tracker.observe_frame(0, 7, false);
    tracker.observe_frame(1, 70, false);
    tracker.reset_display(1);
    assert_eq!(tracker.last_seq(1), None);
    assert_eq!(tracker.last_seq(0), Some(7));
    // 副屏重置后跳号到达只建立基线，不触发 IDR 风暴。
    assert_eq!(
        tracker.observe_frame(1, 95, true),
        WireSeqObservation::Baseline
    );
    tracker.clear();
    assert_eq!(tracker.last_seq(0), None);
}

#[test]
fn late_or_duplicate_non_keyframe_never_rewinds_baseline_or_triggers_false_gap() {
    let mut tracker = DisplayWireSeqTracker::new();
    assert_eq!(
        tracker.observe_frame(0, 10, true),
        WireSeqObservation::Baseline
    );
    assert_eq!(
        tracker.observe_frame(0, 11, false),
        WireSeqObservation::Contiguous
    );

    // 迟到旧 P 帧 8 与重复 P 帧 11 均必须判定为 OutOfOrder，且绝不回退 last_seq。
    let late = tracker.observe_frame(0, 8, false);
    assert_eq!(late, WireSeqObservation::OutOfOrder);
    assert!(late.is_out_of_order());
    assert!(!late.is_gap());
    assert_eq!(tracker.last_seq(0), Some(11));

    let dup = tracker.observe_frame(0, 11, false);
    assert_eq!(dup, WireSeqObservation::OutOfOrder);
    assert_eq!(tracker.last_seq(0), Some(11));

    // 下一正常帧 12 必须依然是 Contiguous，不误报 Gap。
    assert_eq!(
        tracker.observe_frame(0, 12, false),
        WireSeqObservation::Contiguous
    );
    assert_eq!(tracker.last_seq(0), Some(12));

    // 仅真关键帧回退（如编码泵重建从 1 起算）才重锚 last_seq。
    assert_eq!(
        tracker.observe_frame(0, 1, true),
        WireSeqObservation::Rewound
    );
    assert_eq!(tracker.last_seq(0), Some(1));
    assert_eq!(
        tracker.observe_frame(0, 2, false),
        WireSeqObservation::Contiguous
    );
}
