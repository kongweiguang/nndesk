//! 设置页硬件编解码加速紧凑设置行渲染（自 `settings_hw_codec.rs` 拆离）。
//!
//! @author kongweiguang

use super::to_setting_status_tone;
use gpui_kit::{
    AnyElement, Context,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
};

use crate::{
    console::{
        MainConsoleView,
        settings_tabs::{
            setting_row, setting_status_indicator,
        },
    },
    i18n::t,
    theme::ThemeTokens,
};

/// 硬件编解码正在执行的操作分类，用于精确呈现关闭/启用/重测忙碌文案并避免重复「检测中…」。
use super::describe_hardware_codec_setting;

/// 渲染「设置 → 常规」中的「硬件编解码加速」紧凑设置行（状态圆点 + 可选「重新检测」+ 自动保存开关）。
pub(crate) fn render_hardware_codec_row(
    view: &MainConsoleView,
    show_divider: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = view.hardware_codec_busy;
    let presentation = describe_hardware_codec_setting(
        &view.hardware_codec_status,
        view.ui_prefs.hardware_codec_enabled,
        busy,
    );

    let mut controls = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme.metrics.gap)
        .child(setting_status_indicator(
            presentation.status_label,
            to_setting_status_tone(presentation.tone),
            theme,
        ));

    if presentation.show_reprobe_button {
        controls = controls.child(
            Button::new("settings-hw-codec-reprobe")
                .ghost()
                .small()
                .disabled(busy.is_some())
                .label(t("settings.hw_codec.action_reprobe"))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.reprobe_hardware_codecs_async(cx);
                })),
        );
    }

    controls = controls.child(
        Switch::new("settings-hardware-codec")
            .checked(presentation.switch_checked)
            .disabled(presentation.switch_disabled || busy.is_some())
            .on_click(cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec_async(*checked, cx);
            })),
    );

    setting_row(
        t("settings.hw_codec.title"),
        &presentation.subtitle,
        show_divider,
        theme,
        controls.into_any_element(),
    )
}
