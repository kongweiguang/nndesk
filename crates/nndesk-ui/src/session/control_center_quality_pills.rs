//! 控制中心「画质」分页分段胶囊构造器（自 `control_center_quality.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use super::control_center_quality::{
    BitrateChoice, effective_quality_format, hevc_pill_disabled_reason_for_endpoints,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::BannerTone,
        control_center_kit::apple_segment_item,
    },
    theme::ThemeTokens,
};


/// 渲染码率策略预设分段项；不提前乐观覆写 `custom_bitrate_enabled`，仅在桥接提交成功后更新状态。
pub(super) fn bitrate_pill(
    id: &'static str,
    label: &'static str,
    choice: BitrateChoice,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        selected,
        false,
        theme,
        cx.listener(move |view, _, _, cx| {
            let _ = view.select_bitrate_choice(choice, cx);
        }),
    )
}

/// 渲染目标帧率分段胶囊按钮。
pub(super) fn fps_pill(
    id: &'static str,
    label: &'static str,
    fps: u16,
    current_fps: u16,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        current_fps == fps,
        false,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.target_fps = fps;
            view.apply_profile_with_note(
                next,
                crate::i18n::tf(
                    "session.control_center.quality_fps_switched",
                    &[("fps", &fps.to_string())],
                ),
                cx,
            );
        }),
    )
}

/// 生成以权威协商格式（缺失时回退 `profile`）为基线的配置副本，避免基于未生效请求值计算降级联动。
pub(super) fn effective_profile_snapshot(view: &RemoteSessionView) -> nndesk_domain::StreamProfile {
    let mut base = view.snapshot.profile.clone();
    let (codec, chroma, depth) =
        effective_quality_format(&view.snapshot.profile, view.snapshot.negotiated.as_ref());
    base.preferred_codec = codec;
    base.chroma = chroma;
    base.color_depth = depth;
    base
}

/// 渲染视频编码器分段胶囊按钮；统一经单飞等待态提交并在切回 H.264 时按真实基线标记降级说明。
pub(super) fn codec_pill(
    id: &'static str,
    label: &'static str,
    codec: VideoCodecKind,
    current: VideoCodecKind,
    disabled_reason: Option<&'static str>,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        current == codec,
        disabled_reason.is_some(),
        theme,
        cx.listener(move |view, _, _, cx| {
            // `apple_segment_item` 仅视觉置灰仍触发回调；按点击瞬间最新快照二次核验双端能力。
            let live_disabled = match codec {
                VideoCodecKind::Hevc => hevc_pill_disabled_reason_for_endpoints(
                    view.control_ack_snapshot().hardware_codec_enabled,
                    view.snapshot.local_supports_hevc,
                    view.snapshot.remote_video_capabilities,
                    view.pending_quality_codec_change.is_some(),
                ),
                VideoCodecKind::H264 => view
                    .pending_quality_codec_change
                    .is_some()
                    .then(|| crate::i18n::t("session.control_center.quality_codec_pending")),
                VideoCodecKind::Av1 => view
                    .pending_quality_codec_change
                    .is_some()
                    .then(|| crate::i18n::t("session.control_center.quality_codec_pending")),
            };
            if let Some(reason) = live_disabled.or(disabled_reason) {
                view.show_banner_with_tone(BannerTone::Info, reason, cx);
                return;
            }
            let mut next = effective_profile_snapshot(view);
            let downgraded = codec == VideoCodecKind::H264
                && (next.chroma == ChromaSubsampling::Yuv444
                    || next.color_depth == ColorDepth::Bit10);
            next.preferred_codec = codec;
            if codec == VideoCodecKind::H264 {
                next.chroma = ChromaSubsampling::Yuv420;
                next.color_depth = ColorDepth::Bit8;
            }
            view.apply_quality_format_profile_change(next, downgraded, cx);
        }),
    )
}
