//! 不依赖屏幕录制权限的 ScreenCaptureKit 尺寸状态回归。
//!
//! @author kongweiguang

use super::{FrameAction, SCK_QUEUE_DEPTH, SckOutputSize};

/// 模拟从小屏切到 4K、不同宽高比和竖屏，再退回小屏，比较两条零拷贝缩放路径。
#[test]
fn switching_displays_keeps_the_negotiated_cap() {
    let mut output = SckOutputSize::new(Some((1920, 1080)), Some((2560, 1440)));
    output.initialize((1920, 1080));
    assert_eq!(output.desired, None);
    for (source, expected) in [
        ((3840, 2160), (2560, 1440)),
        ((3456, 2234), (2226, 1440)),
        ((1080, 1920), (810, 1440)),
        ((1920, 1080), (1920, 1080)),
    ] {
        output.select_display(source);
        assert_eq!(output.source, Some(source));
        assert_eq!(output.desired.unwrap_or(source), expected);
        assert_eq!(output.frame_size(source, true), expected);
        assert_eq!(output.frame_size(expected, false), expected);
    }
}

/// 延迟启动、系统调整分辨率及恢复时不重复对已经内接的 Retina 尺寸取整。
#[test]
fn delayed_start_and_resize_fit_from_the_physical_source_once() {
    let mut output = SckOutputSize::new(Some((3340, 2160)), Some((3840, 2160)));
    let retina = (3456, 2234);
    output.refresh_source(retina);
    assert_eq!(output.frame_size(retina, true), (3340, 2160));
    assert!(!output.refresh_source(retina));
    assert!(output.refresh_source((1920, 1080)));
    assert_eq!(output.desired, None);
    assert!(output.refresh_source((7680, 4320)));
    assert_eq!(output.desired, Some((3840, 2160)));
    output.reconfigure((7680, 4320), Some((1920, 1080)));
    assert_eq!(output.frame_size((7680, 4320), true), (1920, 1080));
    output.select_display((7680, 4320));
    assert_eq!(output.desired, Some((3840, 2160)));
}

/// 未协商的调用保留旧接口行为，切屏释放固定目标后允许物理屏继续增大。
#[test]
fn unnegotiated_capture_retains_native_following() {
    let mut output = SckOutputSize::new(Some((3840, 2160)), None);
    output.initialize((3456, 2234));
    assert_eq!(output.desired, Some((3342, 2160)));
    output.select_display((1920, 1080));
    assert_eq!(output.desired, None);
    let next = (5120, 2880);
    assert!(!output.refresh_source(next));
    let frame = output.frame_size(next, true);
    assert_eq!(frame, next);
    assert_eq!(output.source.unwrap_or(frame), next);
}

/// 重配时偶发旧帧可以丢弃；整队列仍超限时请求重建，只有真实重建成功后仍超限才报告 `Fail`。
#[test]
fn oversized_frames_force_bounded_recovery() {
    let source = (3840, 2160);
    let target = (2560, 1440);
    let mut output = SckOutputSize::new(Some(target), Some(target));
    output.initialize(source);
    assert_eq!(output.check_frame(source), FrameAction::Discard);
    assert_eq!(output.check_frame(target), FrameAction::Accept);
    for _ in 1..SCK_QUEUE_DEPTH {
        assert_eq!(output.check_frame(source), FrameAction::Discard);
    }
    assert_eq!(output.check_frame(source), FrameAction::Rebuild);
    assert!(output.needs_rebuild());
    // 未完成真实重建前（如重建被退避或暂时失败）不得误报 `Fail`，继续要求重建。
    output.refresh_source(source);
    assert_eq!(output.check_frame(source), FrameAction::Rebuild);
    // 只有新 `SCStream` 句柄真实建流成功后仍输出超限帧才显式升级为 `Fail`。
    output.mark_rebuilt();
    assert!(!output.needs_rebuild());
    assert_eq!(output.check_frame(source), FrameAction::Fail);
    // 切屏或收到合规帧后必须清零重建状态。
    output.select_display((5120, 2880));
    assert!(!output.needs_rebuild());
    assert_eq!(output.check_frame(source), FrameAction::Discard);
    assert_eq!(output.check_frame(target), FrameAction::Accept);
}
