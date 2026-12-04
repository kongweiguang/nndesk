//! 控制中心`画质`二级子菜单：UU 级实用分层，覆盖码率档位（含自定义步进）、帧率、色彩与编码及硬件编解码。
//!
//! 引入显式 `BitrateChoice` 状态枚举，彻底解耦码率选择与帧率/4:4:4/编码器切换，
//! 确保调整帧率或开启真彩 4:4:4 后「自动 (防冻)」高亮不丢失；分辨率统一收拢至「显示屏」子菜单。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Disableable as _, Icon, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, QualityPreset, StreamProfile, VideoCodecKind};

use crate::{
    session::RemoteSessionView,
    theme::{
        ThemeTokens,
        ui_popup::{popup_divider, submenu_group_title},
    },
};

/// 码率档位显式选择状态：与帧率、色度采样、位深解耦，确保切换其他画质项时不破坏「自动」高亮。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BitrateChoice {
    /// 自动（防冻动态码率，默认上限 45 Mbps，适配 1440p/4K 局域网高清直连）
    #[default]
    Auto,
    /// 固定档位预设（kbps：50_000 / 14_000 / 8_000）
    Preset(u32),
    /// 手动自定义码率（kbps：4_000..=120_000）
    Custom(u32),
}

impl BitrateChoice {
    /// 自定义码率下限（Mbps）。
    pub const MIN_CUSTOM_MBPS: u32 = 4;
    /// 自定义码率上限（Mbps）。
    pub const MAX_CUSTOM_MBPS: u32 = 120;
    /// 自动防冻档位默认码率上限（kbps），与 `StreamProfile::balanced()` 保持一致。
    pub const AUTO_MAX_KBPS: u32 = 45_000;
    /// 原画档位码率上限（kbps），高于自动档形成严格单调画质阶梯。
    pub const ORIGINAL_KBPS: u32 = 50_000;
    /// 超清档位码率上限（kbps）。
    pub const ULTRA_HD_KBPS: u32 = 14_000;
    /// 高清档位码率上限（kbps）。
    pub const HD_KBPS: u32 = 8_000;
    /// 自定义步进默认增量（Mbps）。
    pub const CUSTOM_STEP_MBPS: i32 = 4;

    /// 返回当前选择对应的码率上限（kbps）。
    pub const fn max_bitrate_kbps(self) -> u32 {
        match self {
            Self::Auto => Self::AUTO_MAX_KBPS,
            Self::Preset(kbps) | Self::Custom(kbps) => kbps,
        }
    }

    /// 返回与当前码率上限匹配的保底最低码率（kbps）。
    pub const fn min_bitrate_kbps(self) -> u32 {
        let max = self.max_bitrate_kbps();
        let sixth = max / 6;
        if sixth < 1_000 { 1_000 } else { sixth }
    }

    /// 返回当前档位对应的整数 Mbps 展示值（用于自定义步进器）。
    pub const fn display_mbps(self) -> u32 {
        let mbps = self.max_bitrate_kbps() / 1_000;
        if mbps < Self::MIN_CUSTOM_MBPS {
            Self::MIN_CUSTOM_MBPS
        } else if mbps > Self::MAX_CUSTOM_MBPS {
            Self::MAX_CUSTOM_MBPS
        } else {
            mbps
        }
    }

    /// 按给定 Mbps 增量步进自定义码率，并安全钳制在 `4..=120 Mbps` 范围内。
    pub fn step_custom(self, delta_mbps: i32) -> Self {
        let base = self.display_mbps() as i32;
        let next = (base + delta_mbps)
            .clamp(Self::MIN_CUSTOM_MBPS as i32, Self::MAX_CUSTOM_MBPS as i32)
            as u32;
        Self::Custom(next * 1_000)
    }

    /// 将当前码率档位写入目标 `StreamProfile`。
    pub fn apply_to_profile(self, profile: &mut StreamProfile) {
        profile.max_bitrate_kbps = self.max_bitrate_kbps();
        profile.min_bitrate_kbps = self.min_bitrate_kbps();
        profile.quality_preset = match self {
            Self::Auto => QualityPreset::Balanced,
            Self::Preset(_) | Self::Custom(_) => QualityPreset::Custom,
        };
    }

    /// 判断当前是否处于「自动 (防冻)」高亮态。
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 渲染精炼版`画质`子菜单内容并注入传入的浮层容器。
pub fn render_quality_submenu(
    panel: gpui_kit::Div,
    view: &RemoteSessionView,
    profile: &StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let bitrate_choice = view.bitrate_choice;
    let is_custom = matches!(bitrate_choice, BitrateChoice::Custom(_));
    let custom_mbps = bitrate_choice.display_mbps();

    let bitrate_grid_top = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(bitrate_pill(
            "sub-br-auto",
            "自动 (防冻)",
            BitrateChoice::Auto,
            bitrate_choice == BitrateChoice::Auto,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-50m",
            "原画 50M",
            BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            theme,
            cx,
        ));

    let bitrate_grid_bottom = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(bitrate_pill(
            "sub-br-14m",
            "超清 14M",
            BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "sub-br-8m",
            "高清 8M",
            BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            bitrate_choice == BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            theme,
            cx,
        ));

    let custom_bitrate_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(if is_custom { theme.accent } else { theme.muted })
                .font_weight(if is_custom {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .child("自定义码率"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(stepper_btn(
                    "sub-br-custom-dec",
                    IconName::Minus,
                    custom_mbps > BitrateChoice::MIN_CUSTOM_MBPS,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.step_custom_bitrate(-BitrateChoice::CUSTOM_STEP_MBPS, cx);
                    }),
                ))
                .child(
                    div()
                        .min_w(px(64.0))
                        .h(px(24.0))
                        .px(px(6.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(if is_custom {
                            theme.accent
                        } else {
                            theme.border
                        })
                        .bg(if is_custom {
                            theme.selected
                        } else {
                            theme.background
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(if is_custom {
                            theme.accent
                        } else {
                            theme.foreground
                        })
                        .child(if bitrate_choice.is_auto() {
                            "自适应".to_owned()
                        } else {
                            format!("{custom_mbps} Mbps")
                        }),
                )
                .child(stepper_btn(
                    "sub-br-custom-inc",
                    IconName::Plus,
                    custom_mbps < BitrateChoice::MAX_CUSTOM_MBPS,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.step_custom_bitrate(BitrateChoice::CUSTOM_STEP_MBPS, cx);
                    }),
                )),
        );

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
            "真彩 (4:4:4)",
            profile.chroma == ChromaSubsampling::Yuv444,
            theme,
            cx.listener(|view, _, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.chroma = ChromaSubsampling::Yuv444;
                let mut note = "已开启真彩 (4:4:4)";
                if next.preferred_codec == VideoCodecKind::H264 {
                    next.preferred_codec = VideoCodecKind::Hevc;
                    note = "已开启真彩 (4:4:4)，编码器已自动切换为 HEVC";
                }
                view.apply_profile_with_note(next, note, cx);
            }),
        ))
        .child(compact_pill(
            "sub-chroma-420",
            "常规色彩 (4:2:0)",
            profile.chroma == ChromaSubsampling::Yuv420,
            theme,
            cx.listener(|view, _, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.chroma = ChromaSubsampling::Yuv420;
                view.apply_profile_with_note(next, "已切换为常规色彩 (4:2:0)", cx);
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
    let hw_subtitle = if hw_pending {
        "正在等待被控端确认编解码切换…"
    } else {
        "需显卡支持，可提升帧率，仅本次远控生效"
    };

    panel
        .child(submenu_group_title(theme, "码率档位"))
        .child(bitrate_grid_top)
        .child(bitrate_grid_bottom)
        .child(custom_bitrate_row)
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "帧率 (FPS)"))
        .child(fps_row)
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "色彩与编码"))
        .child(chroma_row)
        .child(codec_row)
        .child(quality_switch_row(
            "sub-q-hdr10",
            "10-bit HDR",
            None,
            profile.color_depth == ColorDepth::Bit10,
            false,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let enable = *checked;
                let mut next = view.snapshot.profile.clone();
                next.color_depth = if enable {
                    ColorDepth::Bit10
                } else {
                    ColorDepth::Bit8
                };
                let mut note = if enable {
                    "已开启 10-bit HDR"
                } else {
                    "已关闭 10-bit HDR"
                };
                if enable && next.preferred_codec == VideoCodecKind::H264 {
                    next.preferred_codec = VideoCodecKind::Hevc;
                    note = "已开启 10-bit HDR，编码器已自动切换为 HEVC";
                }
                view.apply_profile_with_note(next, note, cx);
            }),
        ))
        .child(quality_switch_row(
            "sub-q-hwcodec",
            "使用硬件编解码",
            Some(hw_subtitle),
            view.control_ack.hardware_codec_enabled,
            hw_pending,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec(*checked, cx);
            }),
        ))
}

/// 渲染帧率分段选择胶囊按钮；仅修改 `target_fps` 绝不覆盖 `bitrate_choice`。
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

/// 渲染视频编码器分段选择胶囊按钮；切回 H.264 时同步关闭 4:4:4 与 10-bit HDR 并给出明确提示。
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
                    note = "已切换为 H.264，真彩 4:4:4 与 10-bit HDR 已自动关闭";
                }
            }
            view.apply_profile_with_note(next, note, cx);
        }),
    )
}

/// 渲染码率档位分段选择胶囊按钮，显式更新 `view.bitrate_choice`。
fn bitrate_pill(
    id: &'static str,
    label: &'static str,
    choice: BitrateChoice,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    compact_pill(
        id,
        label,
        selected,
        theme,
        cx.listener(move |view, _, _, cx| {
            view.select_bitrate_choice(choice, cx);
        }),
    )
}

/// 渲染带右侧 `Switch` 控件与可选副标题的画质特性开关行。
fn quality_switch_row(
    id: &'static str,
    label: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    disabled: bool,
    theme: ThemeTokens,
    on_toggle: impl Fn(&bool, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .when(disabled, |row| row.opacity(0.55))
        .hover(move |style| style.bg(theme.hover))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .when_some(subtitle, |col, sub| {
                    col.child(div().text_size(px(11.0)).text_color(theme.muted).child(sub))
                }),
        )
        .child(
            Switch::new(SharedString::from(id))
                .checked(checked)
                .disabled(disabled)
                .on_click(on_toggle),
        )
        .into_any_element()
}

/// 渲染自定义码率步进按钮（`-` / `+`）。
fn stepper_btn(
    id: &'static str,
    icon: IconName,
    enabled: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .w(px(24.0))
        .h(px(24.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex()
        .items_center()
        .justify_center()
        .text_color(if enabled {
            theme.foreground
        } else {
            theme.subtle
        })
        .when(enabled, |btn| {
            btn.cursor_pointer()
                .hover(move |s| s.bg(theme.hover).border_color(theme.border_strong))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(on_click)
        })
        .when(!enabled, |btn| btn.opacity(0.45).cursor_not_allowed())
        .child(Icon::new(icon).size(px(12.0)))
        .into_any_element()
}

/// 渲染画质子菜单内紧凑分段选项按钮，兼顾高密度可读性与清晰选中态。
pub(crate) fn compact_pill(
    id: &'static str,
    label: &'static str,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex_1()
        .h(px(26.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.selected
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.accent
        } else {
            theme.foreground
        })
        .hover(move |style| {
            if selected {
                style
            } else {
                style.bg(theme.hover)
            }
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(label)
        .into_any_element()
}
