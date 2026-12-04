//! 控制中心`画质 › 自定义 ›`三级码率滑块飞出面板。
//!
//! 拆离自 `control_center_quality.rs` 以保持单文件 `<500` 行高内聚；
//! 禁用态直接复用 `Slider::disabled(true)` 内部样式并搭配 `theme.subtle` 底色，不叠加双层 `.opacity(0.5)` 以确保浅/深色主题可读性。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Div, FontWeight, SharedString, component::slider::Slider, div, prelude::*, px,
};

use crate::{
    session::RemoteSessionView,
    theme::{
        ThemeTokens,
        ui_popup::{PopupSwitchRowSpec, popup_divider, popup_switch_row, submenu_group_title},
    },
};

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
                                .text_color(if enabled { theme.accent } else { theme.muted })
                                .child(format!("{preview_mbps} Mbps")),
                        ),
                )
                .child(
                    Slider::new(&view.custom_bitrate_slider)
                        .disabled(!enabled)
                        .when(!enabled, |s| s.bg(theme.subtle)),
                )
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
                        .child(if enabled {
                            "拖动实时预览数值，松手后立即热切换码率"
                        } else {
                            "开启上方开关后可拖拽滑块设定 1~500 Mbps 上限"
                        }),
                ),
        )
}
