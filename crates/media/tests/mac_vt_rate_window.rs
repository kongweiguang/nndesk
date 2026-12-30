//! VideoToolbox 会话的码率切换策略，不依赖系统硬件。
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_domain::VideoCodecKind;
use nndesk_media::codec::mac_vt_policy::{VtRateWindow, compute_data_rate_limit};

/// HEVC 大幅降档只开启观察，收到确切的跳帧信号才缩短限速窗口。
#[test]
fn rate_window_only_shortens_for_large_hevc_cuts() {
    for (previous, target, temporary) in [
        (None, 3_000, false),
        (Some(45_000), 3_000, true),
        (Some(14_000), 3_000, true),
        (Some(8_000), 4_000, true),
        (Some(8_000), 4_001, false),
        (Some(10_000), 5_500, false),
        (Some(3_000), 3_000, false),
        (Some(3_000), 45_000, false),
        (Some(100), 0, false),
        (Some(u32::MAX), 300_000, false),
    ] {
        let clamped = target.clamp(
            nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS,
            nndesk_domain::stream::MAX_STREAM_BITRATE_KBPS,
        );
        let normal = compute_data_rate_limit(clamped);
        let mut window = VtRateWindow::default();
        assert!(!window.restore_before_frame(60));
        assert_eq!(
            window.reconfigure(VideoCodecKind::H264, previous, target, 60),
            normal
        );
        assert!(!window.restore_before_frame(60));
        assert_eq!(window.after_drop(target), None);
        assert_eq!(
            window.reconfigure(VideoCodecKind::Hevc, previous, target, 60),
            normal
        );
        assert_eq!(window.after_drop(target), None);
        assert_eq!(window.is_first_frame_after_cut(), temporary);
        assert!(!window.restore_before_frame(60));
        assert!(!window.is_first_frame_after_cut());
        let next = window.after_drop(target);
        assert_eq!(next.is_some(), temporary);
        if let Some(next) = next {
            assert_eq!(next.window_seconds, 0.115);
            assert_eq!(next.window_bytes, normal.window_bytes * 115 / 500);
            assert_eq!(window.after_drop(target), None);
        }
    }
}

/// 重新建会话后，旧编码器的时间戳仍可连续，但当前会话没有任何旧帧可占用新预算。
#[test]
fn fresh_session_ignores_previous_rate_until_first_submission() {
    let mut window = VtRateWindow::default();
    let codec = VideoCodecKind::Hevc;
    assert_eq!(
        window.reconfigure(codec, Some(45_000), 3_000, 60),
        compute_data_rate_limit(3_000)
    );
    assert!(!window.is_first_frame_after_cut());
    window.reconfigure(codec, Some(3_000), 45_000, 60);
    assert!(!window.restore_before_frame(60));
    assert_eq!(
        window.reconfigure(codec, Some(45_000), 3_000, 60),
        compute_data_rate_limit(3_000)
    );
    assert!(window.is_first_frame_after_cut());
}

/// 过渡期内重发配置或小幅调节不能提前结束或无限延长窗口。恢复只触发一次，按实际提交的帧率计时。
#[test]
fn rate_window_restores_once_even_after_reconfiguration() {
    let codec = VideoCodecKind::Hevc;
    for fps in [0u16, 1, 15, 24, 30, 45, 60, 120, 144] {
        let mut w = VtRateWindow::default();
        assert!(!w.restore_before_frame(fps));
        w.reconfigure(codec, Some(45_000), 3_000, fps);
        let count = fps.max(1).div_ceil(2);
        for i in 0..count {
            assert!(!w.restore_before_frame(fps));
            if i == 0 {
                assert_eq!(w.after_drop(3_000).is_some(), count > 1);
            }
            if i == count / 2 && count > 1 {
                let still_short = w.reconfigure(codec, Some(3_000), 3_300, fps);
                assert_eq!(still_short.window_seconds, 0.115);
                assert_eq!(w.after_drop(3_300), None);
            }
        }
        assert_eq!(w.restore_before_frame(fps), count > 1);
        assert!(!w.restore_before_frame(fps));
        assert_eq!(
            w.reconfigure(codec, Some(3_300), 3_300, fps),
            compute_data_rate_limit(3_300)
        );
    }
    let mut w = VtRateWindow::default();
    assert!(!w.restore_before_frame(24));
    w.reconfigure(codec, Some(45_000), 8_000, 24);
    for _ in 0..6 {
        assert!(!w.restore_before_frame(24));
    }
    assert!(!w.is_first_frame_after_cut());
    w.reconfigure(codec, Some(8_000), 3_000, 24);
    assert!(w.is_first_frame_after_cut());
    assert!(!w.restore_before_frame(24));
    assert!(w.after_drop(3_000).is_some());
    for _ in 1..12 {
        assert!(!w.restore_before_frame(24));
    }
    assert!(w.restore_before_frame(24));
}

/// 无跳帧时始终使用正常预算。立即调回原码率时，先前的保护也不能影响新档位。
#[test]
fn healthy_cut_and_prompt_upgrade_leave_no_pending_limits() {
    let codec = VideoCodecKind::Hevc;
    let mut window = VtRateWindow::default();
    assert!(!window.restore_before_frame(60));
    assert_eq!(
        window.reconfigure(codec, Some(14_000), 3_000, 60),
        compute_data_rate_limit(3_000)
    );
    for _ in 0..32 {
        assert!(!window.restore_before_frame(60));
    }
    assert_eq!(window.after_drop(3_000), None);
    window.reconfigure(codec, Some(3_000), 45_000, 60);
    window.reconfigure(codec, Some(45_000), 3_000, 60);
    assert!(!window.restore_before_frame(60));
    assert!(window.after_drop(3_000).is_some());
    assert_eq!(
        window.reconfigure(codec, Some(3_000), 45_000, 60),
        compute_data_rate_limit(45_000)
    );
    assert_eq!(window.after_drop(45_000), None);
    for _ in 0..32 {
        assert!(!window.restore_before_frame(60));
    }
}

/// 中继切换可能同时改变帧率与码率。此时不在新节奏上套用旧窗口，后续同帧率降档仍可正常保护。
#[test]
fn changing_frame_rate_keeps_the_normal_budget() {
    let codec = VideoCodecKind::Hevc;
    for (from, to) in [(60, 30), (30, 60), (60, 24)] {
        let mut w = VtRateWindow::default();
        assert!(!w.restore_before_frame(from));
        assert_eq!(
            w.reconfigure(codec, Some(13_265), 3_000, to),
            compute_data_rate_limit(3_000)
        );
        assert!(!w.is_first_frame_after_cut());
        assert!(!w.restore_before_frame(to));
        assert_eq!(w.after_drop(3_000), None);

        w.reconfigure(codec, Some(3_000), 1_500, to);
        assert!(w.is_first_frame_after_cut());
        assert!(!w.restore_before_frame(to));
        assert!(w.after_drop(1_500).is_some());
        assert_eq!(
            w.reconfigure(codec, Some(1_500), 1_500, from),
            compute_data_rate_limit(1_500)
        );
        assert!(!w.restore_before_frame(from));
        assert_eq!(w.after_drop(1_500), None);
    }
}
