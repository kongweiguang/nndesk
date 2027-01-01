//! 控制中心「画质」分页（默认页）：码率策略分段胶囊 + 内联 `1~500 Mbps` 自定义滑块、
//! 目标帧率、色彩采样与编码器、10-bit HDR、硬件编解码加速与加密中转链路策略。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, component::slider::Slider, div, prelude::*, px,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

#[path = "quality_model.rs"]
mod model;
pub use model::{
    BitrateChoice, PendingQualityCodecChange, QualityCodecSettlement, QualityNegotiationFeedback,
    chroma_444_pill_disabled_reason, collect_applicable_codec_adjustment_reasons,
    effective_quality_format, guard_software_codec_profile_change, hdr10_switch_disabled,
    hdr10_switch_disabled_reason, hdr10_switch_toggle_block_reason, hevc_pill_disabled_reason,
    hevc_pill_disabled_reason_for_endpoints, resolve_bitrate_slider_event,
    resolve_chroma_hdr_transition, resolve_quality_negotiation_feedback,
    settle_pending_quality_codec_change, settle_pending_quality_codec_change_with_context,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::BannerTone,
        control_center_kit::{
            AppleSwitchRowSpec, apple_group_card, apple_section_header, apple_segment_item,
            apple_segmented_trough, apple_switch_row,
        },
    },
    theme::ThemeTokens,
};

/// 渲染控制中心「画质」分页：Apple HIG 分组卡片布局，零手抖级联菜单。
pub(crate) fn render_quality_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let profile = &view.snapshot.profile;
    let choice = view.bitrate_choice;
    let is_custom = view.custom_bitrate_enabled || matches!(choice, BitrateChoice::Custom(_));
    let live_kbps = if view.snapshot.telemetry.bitrate_kbps > 0 {
        view.snapshot.telemetry.bitrate_kbps
    } else {
        profile.max_bitrate_kbps
    };
    let bitrate_summary = match choice {
        BitrateChoice::Auto => crate::i18n::tf(
            "session.control_center.quality_bitrate_auto_live",
            &[(
                "mbps",
                &format!("{:.1}", f64::from(live_kbps.max(1_000)) / 1_000.0),
            )],
        ),
        BitrateChoice::Preset(kbps) => format!("{} Mbps", kbps / 1_000),
        BitrateChoice::Custom(_) => format!("{} Mbps", view.custom_bitrate_preview_mbps),
    };

    let bitrate_trough = apple_segmented_trough(theme)
        .child(bitrate_pill(
            "cc-q-br-auto",
            crate::i18n::t("session.control_center.quality_auto"),
            BitrateChoice::Auto,
            choice == BitrateChoice::Auto && !view.custom_bitrate_enabled,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-smooth",
            crate::i18n::t("session.control_center.quality_smooth"),
            BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-balanced",
            crate::i18n::t("session.control_center.quality_balanced"),
            BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-high",
            crate::i18n::t("session.control_center.quality_high"),
            BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            theme,
            cx,
        ))
        .child(apple_segment_item(
            "cc-q-br-custom",
            crate::i18n::t("session.control_center.quality_custom"),
            is_custom,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                if !view.custom_bitrate_enabled {
                    view.toggle_custom_bitrate_mode(true, Some(window), cx);
                }
            }),
        ));

    let bitrate_card =
        apple_group_card(theme)
            .child(apple_section_header(
                theme,
                crate::i18n::t("session.control_center.quality_bitrate_header"),
                Some(SharedString::from(bitrate_summary)),
            ))
            .child(bitrate_trough)
            .when(is_custom, |card| {
                let preview_mbps = view.custom_bitrate_preview_mbps;
                card.child(
                    div()
                        .flex_shrink_0()
                        .pt(px(4.0))
                        .px(px(2.0))
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(11.5)).text_color(theme.muted).child(
                                    crate::i18n::t("session.control_center.quality_target_cap"),
                                ))
                                .child(
                                    div()
                                        .font_family(ThemeTokens::mono_font_family())
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.accent)
                                        .child(format!("{preview_mbps} Mbps")),
                                ),
                        )
                        .child(Slider::new(&view.custom_bitrate_slider))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(10.0))
                                .text_color(theme.subtle)
                                .child("1 Mbps")
                                .child(crate::i18n::t("session.control_center.quality_drag_hint"))
                                .child("500 Mbps"),
                        ),
                )
            });

    let fps_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.quality_fps_header"),
            Some(SharedString::from(format!("{} fps", profile.target_fps))),
        ))
        .child(
            apple_segmented_trough(theme)
                .child(fps_pill(
                    "cc-q-fps-30",
                    "30",
                    30,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-60",
                    "60",
                    60,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-90",
                    "90",
                    90,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-144",
                    "144",
                    144,
                    profile.target_fps,
                    theme,
                    cx,
                )),
        );

    let control_ack = view.control_ack_snapshot();
    let hw_enabled = control_ack.hardware_codec_enabled;
    let hw_pending = control_ack.pending_hardware_codec.is_some();
    let format_pending = view.pending_quality_codec_change.is_some();
    let (raw_codec, raw_chroma, raw_depth) =
        effective_quality_format(profile, view.snapshot.negotiated.as_ref());
    let eff_chroma = if hw_enabled {
        raw_chroma
    } else {
        ChromaSubsampling::Yuv420
    };
    let eff_codec = if hw_enabled {
        raw_codec
    } else {
        VideoCodecKind::H264
    };
    let eff_hdr = hw_enabled && raw_depth == ColorDepth::Bit10;
    let hevc_disabled_reason = hevc_pill_disabled_reason_for_endpoints(
        hw_enabled,
        view.snapshot.local_supports_hevc,
        view.snapshot.remote_video_capabilities,
        format_pending,
    );
    let chroma_444_disabled_reason = chroma_444_pill_disabled_reason(
        hw_enabled,
        view.snapshot.local_supports_hevc,
        view.snapshot.local_supports_yuv444,
        view.snapshot.remote_video_capabilities,
        format_pending,
    );
    let hdr_disabled_reason = hdr10_switch_disabled_reason(
        hw_enabled,
        view.snapshot.local_supports_hevc,
        view.snapshot.local_supports_hdr10,
        view.snapshot.remote_video_capabilities,
        format_pending,
    );
    let hdr_subtitle = if !hw_enabled {
        Some(SharedString::from(crate::i18n::t(
            "session.control_center.quality_hdr_requires_hw",
        )))
    } else if !format_pending {
        hdr_disabled_reason.map(SharedString::from)
    } else {
        None
    };
    let h264_disabled_reason =
        format_pending.then(|| crate::i18n::t("session.control_center.quality_codec_pending"));

    let color_codec_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.quality_color_header"),
            None,
        ))
        .child(
            apple_segmented_trough(theme)
                .child(apple_segment_item(
                    "cc-q-chroma-420",
                    crate::i18n::t("session.control_center.quality_chroma_420"),
                    eff_chroma == ChromaSubsampling::Yuv420,
                    format_pending,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        // `apple_segment_item` 仅视觉置灰仍会触发点击回调，须在入口二次门控。
                        if view.pending_quality_codec_change.is_some() {
                            view.show_banner_with_tone(
                                BannerTone::Info,
                                crate::i18n::t("session.control_center.quality_codec_pending"),
                                cx,
                            );
                            return;
                        }
                        let base = effective_profile_snapshot(view);
                        let (next, _) = resolve_chroma_hdr_transition(
                            &base,
                            Some(ChromaSubsampling::Yuv420),
                            None,
                            true,
                        );
                        view.apply_quality_format_profile_change(next, false, cx);
                    }),
                ))
                .child(apple_segment_item(
                    "cc-q-chroma-444",
                    crate::i18n::t("session.control_center.quality_chroma_444"),
                    eff_chroma == ChromaSubsampling::Yuv444,
                    chroma_444_disabled_reason.is_some(),
                    theme,
                    cx.listener(|view, _, _, cx| {
                        // 点击瞬间按最新快照重算双端能力，拦截置灰透传并防止状态陈旧误发请求。
                        if let Some(reason) = chroma_444_pill_disabled_reason(
                            view.control_ack_snapshot().hardware_codec_enabled,
                            view.snapshot.local_supports_hevc,
                            view.snapshot.local_supports_yuv444,
                            view.snapshot.remote_video_capabilities,
                            view.pending_quality_codec_change.is_some(),
                        ) {
                            view.show_banner_with_tone(BannerTone::Info, reason, cx);
                            return;
                        }
                        let base = effective_profile_snapshot(view);
                        let (next, _) = resolve_chroma_hdr_transition(
                            &base,
                            Some(ChromaSubsampling::Yuv444),
                            None,
                            true,
                        );
                        view.apply_quality_format_profile_change(next, false, cx);
                    }),
                )),
        )
        .child(
            apple_segmented_trough(theme)
                .child(codec_pill(
                    "cc-q-codec-hevc",
                    "HEVC",
                    VideoCodecKind::Hevc,
                    eff_codec,
                    hevc_disabled_reason,
                    theme,
                    cx,
                ))
                .child(codec_pill(
                    "cc-q-codec-h264",
                    "H.264",
                    VideoCodecKind::H264,
                    eff_codec,
                    h264_disabled_reason,
                    theme,
                    cx,
                )),
        )
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-hdr10",
                label: SharedString::from("10-bit HDR"),
                subtitle: hdr_subtitle,
                checked: eff_hdr,
                disabled: hdr10_switch_disabled(eff_hdr, format_pending, hdr_disabled_reason),
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                if let Some(reason) = hdr10_switch_toggle_block_reason(
                    *checked,
                    view.control_ack_snapshot().hardware_codec_enabled,
                    view.snapshot.local_supports_hevc,
                    view.snapshot.local_supports_hdr10,
                    view.snapshot.remote_video_capabilities,
                    view.pending_quality_codec_change.is_some(),
                ) {
                    view.show_banner_with_tone(BannerTone::Info, reason, cx);
                    return;
                }
                let base = effective_profile_snapshot(view);
                let (next, _) = resolve_chroma_hdr_transition(&base, None, Some(*checked), true);
                view.apply_quality_format_profile_change(next, false, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                let msg = hdr10_switch_disabled_reason(
                    view.control_ack_snapshot().hardware_codec_enabled,
                    view.snapshot.local_supports_hevc,
                    view.snapshot.local_supports_hdr10,
                    view.snapshot.remote_video_capabilities,
                    view.pending_quality_codec_change.is_some(),
                )
                .unwrap_or_else(|| crate::i18n::t("session.control_center.quality_codec_pending"));
                view.show_banner_with_tone(BannerTone::Info, msg, cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-hwcodec",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.quality_hw_codec",
                )),
                subtitle: Some(SharedString::from(if hw_pending {
                    crate::i18n::t("session.control_center.quality_hw_pending")
                } else {
                    crate::i18n::t("session.control_center.quality_hw_desc")
                })),
                checked: hw_enabled,
                disabled: hw_pending,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec(*checked, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.control_center.quality_hw_pending_toast"),
                    cx,
                );
            }))),
        ));

    let relay_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.quality_link_header"),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-force-relay",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.quality_force_relay",
                )),
                subtitle: Some(SharedString::from(crate::i18n::t(
                    "session.control_center.quality_force_relay_desc",
                ))),
                checked: view.force_relay_enabled,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_force_relay(*checked, cx);
            }),
            None,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(bitrate_card)
        .child(fps_card)
        .child(color_codec_card)
        .child(relay_card)
        .into_any_element()
}

/// 渲染码率策略预设分段项；不提前乐观覆写 `custom_bitrate_enabled`，仅在桥接提交成功后更新状态。
fn bitrate_pill(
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
fn fps_pill(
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
fn effective_profile_snapshot(view: &RemoteSessionView) -> nndesk_domain::StreamProfile {
    let mut base = view.snapshot.profile.clone();
    let (codec, chroma, depth) =
        effective_quality_format(&view.snapshot.profile, view.snapshot.negotiated.as_ref());
    base.preferred_codec = codec;
    base.chroma = chroma;
    base.color_depth = depth;
    base
}

/// 渲染视频编码器分段胶囊按钮；统一经单飞等待态提交并在切回 H.264 时按真实基线标记降级说明。
fn codec_pill(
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
