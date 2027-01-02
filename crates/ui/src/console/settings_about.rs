//! 设置页「关于」分页视图：产品身份信息卡（品牌图标、版本标签、一键复制版本信息、开源协议与安全校验）
//! 与独立的应用内签名自更新卡片（`settings_update::render_update_card`）。
//!
//! 严格遵循 `gpui-kit-design-guides` 与 `design.md`：只读信息克制排布，零硬编码色值，所有操作均经 `UiAppBridge`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_proto::DeviceOs;

use crate::{
    console::{MainConsoleView, settings_update},
    i18n::{t, tf},
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{brand_mark, mono_meta_badge, panel_card, selectable_text},
    },
};

/// 渲染「关于」分页：上方展示产品品牌与可核验元信息卡片，下方展示应用内签名自更新卡片。
pub(crate) fn render_about_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = settings_update::format_version_tag(&view.update_status.current_version);
    let platform_label = match current_local_os() {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Desktop",
    };
    let copy_payload = format!("nnDesk {version_tag} ({platform_label}) · GPL-3.0-or-later");

    let about_card = panel_card(theme)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(14.0))
                .pb(px(12.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .min_w_0()
                        .child(brand_mark(40.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_heading)
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(theme.foreground)
                                                .child("nnDesk"),
                                        )
                                        .child(mono_meta_badge(
                                            theme,
                                            SharedString::from(version_tag.clone()),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(t("settings.about.tagline")),
                                ),
                        ),
                )
                .child(
                    Button::new("settings-about-copy-version")
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .label(t("settings.about.copy_version"))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.copy_text(
                                &copy_payload,
                                tf(
                                    "settings.about.copy_version_success",
                                    &[("payload", copy_payload.as_str())],
                                ),
                                cx,
                            );
                        })),
                ),
        )
        .child(about_meta_row(
            "settings-about-val-platform",
            t("settings.about.platform"),
            platform_label,
            false,
            true,
            1,
            theme,
        ))
        .child(about_meta_row(
            "settings-about-val-license",
            t("settings.about.license"),
            "GPL-3.0-or-later",
            true,
            false,
            2,
            theme,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(about_card)
        .child(settings_update::render_update_card(view, theme, cx))
        .into_any_element()
}

/// 渲染「关于」产品信息卡片中的单条对齐键值行，数值使用可划选文本以保持与设备信息页一致。
fn about_meta_row(
    id: &'static str,
    label: &'static str,
    value: impl Into<SharedString>,
    mono: bool,
    border_bottom: bool,
    document_order: u64,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .pb(if border_bottom { px(10.0) } else { px(0.0) })
        .when(border_bottom, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(label),
        )
        .child(selectable_text(id, value, theme, mono, document_order))
        .into_any_element()
}
