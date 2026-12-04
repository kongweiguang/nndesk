//! 控制中心`画质`二级子菜单与`自定义 ›`三级码率滑块飞出面板。
//!
//! 1:1 复刻 UU 远程：`自动 (当前档位)` / `原画 30M` / `超清 14M` / `高清 8M` / `自定义 ›`
//! （展开 `[✓] 启用自定义码率` + `1~500 Mbps` 可拖拽 `Slider`，松手 `Release` 才发信令）、
//! `144 帧 / 90 帧 / 60 帧 / 30 帧`、`真彩 / 常规色彩`、`HDR`（硬件互斥联动切换+清晰 Toast）与`使用安全中转连接`。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, Div, MouseButton, SharedString, div, prelude::*, px};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};

#[path = "control_center_quality_flyout.rs"]
mod flyout;
#[path = "quality_model.rs"]
mod model;
pub use flyout::render_custom_bitrate_flyout;
pub use model::{
    BitrateChoice, SOFTWARE_CODEC_LIMIT_NOTE, guard_software_codec_profile_change,
    resolve_bitrate_slider_event, resolve_chroma_hdr_transition,
};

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

    let hw_enabled = view.control_ack.hardware_codec_enabled;
    let eff_chroma = if hw_enabled {
        profile.chroma
    } else {
        ChromaSubsampling::Yuv420
    };
    let eff_codec = if hw_enabled {
        profile.preferred_codec
    } else {
        VideoCodecKind::H264
    };
    let eff_hdr = hw_enabled && profile.color_depth == ColorDepth::Bit10;

    let chroma_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            div()
                .flex_1()
                .flex()
                .when(!hw_enabled, |w| w.opacity(0.6))
                .child(compact_pill(
                    "sub-chroma-444",
                    "真彩",
                    eff_chroma == ChromaSubsampling::Yuv444,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        if let Some(reason) = guard_software_codec_profile_change(
                            view.control_ack.hardware_codec_enabled,
                            None,
                            Some(ChromaSubsampling::Yuv444),
                            None,
                        ) {
                            view.show_banner_with_tone(BannerTone::Info, reason, cx);
                            return;
                        }
                        let (next, note) = resolve_chroma_hdr_transition(
                            &view.snapshot.profile,
                            Some(ChromaSubsampling::Yuv444),
                            None,
                            true,
                        );
                        view.apply_profile_with_note(next, note, cx);
                    }),
                )),
        )
        .child(compact_pill(
            "sub-chroma-420",
            "常规色彩",
            eff_chroma == ChromaSubsampling::Yuv420,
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
        .child(
            div()
                .flex_1()
                .flex()
                .when(!hw_enabled, |w| w.opacity(0.6))
                .child(codec_pill(
                    "sub-codec-hevc",
                    "HEVC",
                    VideoCodecKind::Hevc,
                    eff_codec,
                    theme,
                    cx,
                )),
        )
        .child(codec_pill(
            "sub-codec-h264",
            "H.264",
            VideoCodecKind::H264,
            eff_codec,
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
                subtitle: (!hw_enabled)
                    .then(|| SharedString::from("需开启硬件编解码支持 10-bit HDR")),
                checked: eff_hdr,
                disabled: !hw_enabled,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                if let Some(reason) = guard_software_codec_profile_change(
                    view.control_ack.hardware_codec_enabled,
                    None,
                    None,
                    Some(*checked),
                ) {
                    view.show_banner_with_tone(BannerTone::Info, reason, cx);
                    return;
                }
                let (next, note) = resolve_chroma_hdr_transition(
                    &view.snapshot.profile,
                    None,
                    Some(*checked),
                    true,
                );
                view.apply_profile_with_note(next, note, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, SOFTWARE_CODEC_LIMIT_NOTE, cx);
            }))),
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
            if let Some(reason) = guard_software_codec_profile_change(
                view.control_ack.hardware_codec_enabled,
                Some(codec),
                None,
                None,
            ) {
                view.show_banner_with_tone(BannerTone::Info, reason, cx);
                return;
            }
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
