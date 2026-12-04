//! 控制中心`画质`二级子菜单与`自定义 ›`三级码率滑块飞出面板。
//!
//! 1:1 复刻 UU 远程：`自动 (当前档位)` / `原画 30M` / `超清 14M` / `高清 8M` / `自定义 ›`
//! （展开 `[✓] 启用自定义码率` + `1~500 Mbps` 可拖拽 `Slider`，松手 `Release` 才发信令）、
//! `144 帧 / 90 帧 / 60 帧 / 30 帧`、`真彩 / 常规色彩`、`HDR`（硬件互斥联动切换+清晰 Toast）与`使用安全中转连接`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Div, FontWeight, MouseButton, SharedString, component::slider::Slider,
    div, prelude::*, px,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};

#[path = "quality_model.rs"]
mod model;
pub use model::{BitrateChoice, resolve_bitrate_slider_event, resolve_chroma_hdr_transition};

use crate::{
    session::{RemoteSessionView, capabilities::BannerTone, control_center::ControlCenterFlyout},
    theme::{
        ThemeTokens,
        ui_popup::{
            PopupSwitchRowSpec, compact_pill, popup_divider, popup_switch_row, submenu_cascade_row,
            submenu_group_title, submenu_option_row,
        },
    },
};

/// 根据实时传输码率推导「自动 (当前档位)」右侧括号内的可读档位名。
fn resolve_auto_tier_name(bitrate_kbps: u32) -> &'static str {
    if bitrate_kbps >= 24_000 {
        "原画"
    } else if bitrate_kbps >= 11_000 {
        "超清"
    } else {
        "高清"
    }
}

/// 渲染控制中心`画质`二级子菜单内容。
pub fn render_quality_submenu(
    panel: Div,
    view: &RemoteSessionView,
    profile: &StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let bitrate_choice = view.bitrate_choice;
    let live_kbps = if view.snapshot.telemetry.bitrate_kbps > 0 {
        view.snapshot.telemetry.bitrate_kbps
    } else {
        profile.max_bitrate_kbps
    };
    let auto_label = format!("自动 ({})", resolve_auto_tier_name(live_kbps));
    let custom_active = view.control_center.open_flyout == Some(ControlCenterFlyout::CustomBitrate);
    let custom_summary = match bitrate_choice {
        BitrateChoice::Custom(kbps) => Some(SharedString::from(format!("{}M", kbps / 1_000))),
        _ if view.custom_bitrate_enabled => Some(SharedString::from(format!(
            "{}M",
            view.custom_bitrate_preview_mbps
        ))),
        _ => None,
    };

    let fps_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(fps_pill(
            "sub-fps-144",
            "144 帧",
            144,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-90",
            "90 帧",
            90,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-60",
            "60 帧",
            60,
            profile.target_fps,
            theme,
            cx,
        ))
        .child(fps_pill(
            "sub-fps-30",
            "30 帧",
            30,
            profile.target_fps,
            theme,
            cx,
        ));

    let chroma_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(compact_pill(
            "sub-chroma-444",
            "真彩",
            profile.chroma == ChromaSubsampling::Yuv444,
            theme,
            cx.listener(|view, _, _, cx| {
                let (next, note) = resolve_chroma_hdr_transition(
                    &view.snapshot.profile,
                    Some(ChromaSubsampling::Yuv444),
                    None,
                    true,
                );
                view.apply_profile_with_note(next, note, cx);
            }),
        ))
        .child(compact_pill(
            "sub-chroma-420",
            "常规色彩",
            profile.chroma == ChromaSubsampling::Yuv420,
            theme,
            cx.listener(|view, _, _, cx| {
                let (next, note) = resolve_chroma_hdr_transition(
                    &view.snapshot.profile,
                    Some(ChromaSubsampling::Yuv420),
                    None,
                    true,
                );
                view.apply_profile_with_note(next, note, cx);
            }),
        ));

    let codec_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(codec_pill(
            "sub-codec-hevc",
            "HEVC",
            VideoCodecKind::Hevc,
            profile.preferred_codec,
            theme,
            cx,
        ))
        .child(codec_pill(
            "sub-codec-h264",
            "H.264",
            VideoCodecKind::H264,
            profile.preferred_codec,
            theme,
            cx,
        ));

    let hw_pending = view.control_ack.pending_hardware_codec.is_some();

    panel
        .child(submenu_group_title(theme, "码率档位"))
        .child(bitrate_row(
            "sub-br-auto",
            auto_label,
            BitrateChoice::Auto,
            bitrate_choice == BitrateChoice::Auto,
            theme,
            cx,
        ))
        .child(bitrate_row(
            "sub-br-30m",
            "原画 30M",
            BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_row(
            "sub-br-14m",
            "超清 14M",
            BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_row(
            "sub-br-8m",
            "高清 8M",
            BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            theme,
            cx,
        ))
        .child(
            submenu_cascade_row(
                "sub-br-custom-cascade",
                theme,
                "自定义",
                custom_summary,
                custom_active || matches!(bitrate_choice, BitrateChoice::Custom(_)),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::CustomBitrate))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::CustomBitrate));
                cx.notify();
            })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "帧率"))
        .child(fps_row)
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "色彩与编码"))
        .child(chroma_row)
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-q-hdr10",
                label: SharedString::from("HDR"),
                subtitle: None,
                checked: profile.color_depth == ColorDepth::Bit10,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let (next, note) = resolve_chroma_hdr_transition(
                    &view.snapshot.profile,
                    None,
                    Some(*checked),
                    true,
                );
                view.apply_profile_with_note(next, note, cx);
            }),
            None,
        ))
        .child(codec_row)
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-q-hwcodec",
                label: SharedString::from("使用硬件编解码"),
                subtitle: Some(SharedString::from(if hw_pending {
                    "正在等待被控端确认编解码切换…"
                } else {
                    "提升高分辨率与高刷流畅度"
                })),
                checked: view.control_ack.hardware_codec_enabled,
                disabled: hw_pending,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec(*checked, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    "正在等待被控端确认硬件编解码切换…",
                    cx,
                );
            }))),
        ))
        .child(popup_divider(theme))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-q-force-relay",
                label: SharedString::from("使用安全中转连接"),
                subtitle: Some(SharedString::from(
                    "画面卡顿时，可提升流畅度，仅本次远控生效",
                )),
                checked: view.force_relay_enabled || view.snapshot.force_relay,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_force_relay(*checked, cx);
            }),
            None,
        ))
}

/// 渲染`自定义 ›`三级飞出面板：`[✓] 启用自定义码率` + `1~500 Mbps` 可拖拽连续滑块。
pub fn render_custom_bitrate_flyout(
    panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let enabled = view.custom_bitrate_enabled;
    let preview_mbps = view.custom_bitrate_preview_mbps;

    panel
        .child(submenu_group_title(theme, "自定义码率上限"))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "flyout-br-enable",
                label: SharedString::from("启用自定义码率"),
                subtitle: None,
                checked: enabled,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, window, cx| {
                view.toggle_custom_bitrate_mode(*checked, Some(window), cx);
            }),
            None,
        ))
        .child(popup_divider(theme))
        .child(
            div()
                .flex_shrink_0()
                .px(px(8.0))
                .py(px(6.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .when(!enabled, |box_el| box_el.opacity(0.5))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.muted)
                                .child("目标上限"),
                        )
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if enabled {
                                    theme.accent
                                } else {
                                    theme.foreground
                                })
                                .child(format!("{preview_mbps} Mbps")),
                        ),
                )
                .child(Slider::new(&view.custom_bitrate_slider).disabled(!enabled))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(10.5))
                        .text_color(theme.subtle)
                        .child("1 Mbps")
                        .child("250 Mbps")
                        .child("500 Mbps"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.muted)
                        .child("拖动实时预览数值，松手后立即热切换码率"),
                ),
        )
}

/// 渲染码率档位单选行。
fn bitrate_row(
    id: &'static str,
    label: impl Into<SharedString>,
    choice: BitrateChoice,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    submenu_option_row(id, theme, label, selected, false)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, _, cx| {
            view.custom_bitrate_enabled = false;
            view.control_center.open_flyout = None;
            view.select_bitrate_choice(choice, cx);
        }))
        .into_any_element()
}

/// 渲染帧率分段选择胶囊按钮。
fn fps_pill(
    id: &'static str,
    label: &'static str,
    fps: u16,
    current_fps: u16,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        current_fps == fps,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.target_fps = fps;
            view.apply_profile_with_note(next, format!("帧率已切换为 {fps} 帧"), cx);
        }),
    )
}

/// 渲染视频编码器分段选择胶囊按钮；切回 H.264 时同步关闭真彩与 HDR 并明确提示。
fn codec_pill(
    id: &'static str,
    label: &'static str,
    codec: VideoCodecKind,
    current: VideoCodecKind,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        current == codec,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.preferred_codec = codec;
            let mut note = "编码器已热切换生效";
            if codec == VideoCodecKind::H264 {
                let downgraded = next.chroma == ChromaSubsampling::Yuv444
                    || next.color_depth == ColorDepth::Bit10;
                next.chroma = ChromaSubsampling::Yuv420;
                next.color_depth = ColorDepth::Bit8;
                if downgraded {
                    note = "已切换为 H.264，真彩 4:4:4 与 HDR 已自动关闭";
                }
            }
            view.apply_profile_with_note(next, note, cx);
        }),
    )
}
