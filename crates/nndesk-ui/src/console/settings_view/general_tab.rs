//! 设置页「常规」分页视图（自 `settings_view.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    component::{Disableable as _, Sizable as _, button::Button, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::{LanguagePreference, ThemePreference};

use crate::{
    console::{
        MainConsoleView,
        settings_host_service,
        settings_hw_codec::render_hardware_codec_row,
        settings_tabs::{choice_button, setting_row},
    },
    i18n::{SUPPORTED_LOCALES, t},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 设置页顶部分页枚举：6 个职责清晰且全部真实可用的分组（`常规`/`安全`/`键盘`/`网络`/`驱动`/`关于`）。
use super::auto_start_setting_description;

/// 渲染「常规」分页：聚焦「常规与系统集成」卡片（外设与驱动已收归独立「驱动」分页）。
pub(super) fn render_general_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let current_theme = settings.theme;
    let current_language = settings.language;
    let show_host_svc = view.host_service_status.supported;

    let local_device_name = if settings.device_name.trim().is_empty() {
        t("settings.general.local_device_fallback").to_owned()
    } else {
        settings.device_name.trim().to_owned()
    };

    let mut language_choices =
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(choice_button(
                "settings-lang-system",
                t("settings.general.language_system"),
                current_language == LanguagePreference::System,
                theme,
                cx.listener(|view, _, window, cx| {
                    view.commit_settings_change(
                        |draft| draft.language = LanguagePreference::System,
                        window,
                        cx,
                    );
                }),
            ));
    for desc in SUPPORTED_LOCALES {
        let pref = desc.preference;
        let id = SharedString::from(format!("settings-lang-{}", desc.code));
        language_choices = language_choices.child(choice_button(
            id,
            desc.native_name,
            current_language == pref,
            theme,
            cx.listener(move |view, _, window, cx| {
                view.commit_settings_change(|draft| draft.language = pref, window, cx);
            }),
        ));
    }

    let mut card = panel_card(theme)
        .child(section_header(
            theme,
            t("settings.general.section_title"),
            None,
        ))
        .child(setting_row(
            t("settings.general.device_name_title"),
            t("settings.general.device_name_desc"),
            true,
            theme,
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(local_device_name),
                )
                .child(
                    Button::new("settings-rename-local-device")
                        .small()
                        .label(t("settings.general.rename_button"))
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.open_rename_local_modal(window, cx);
                        })),
                )
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.general.theme_title"),
            t("settings.general.theme_desc"),
            true,
            theme,
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-theme-light",
                    t("settings.general.theme_light"),
                    current_theme == ThemePreference::Light,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Light,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-dark",
                    t("settings.general.theme_dark"),
                    current_theme == ThemePreference::Dark,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Dark,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-system",
                    t("settings.general.theme_system"),
                    current_theme == ThemePreference::System,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::System,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.general.language_title"),
            t("settings.general.language_desc"),
            true,
            theme,
            language_choices.into_any_element(),
        ))
        .child(setting_row(
            t("settings.general.reduce_motion_title"),
            t("settings.general.reduce_motion_desc"),
            true,
            theme,
            Switch::new("settings-reduce-motion")
                .checked(settings.reduce_motion)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(|draft| draft.reduce_motion = enabled, window, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.general.autostart_title"),
            auto_start_setting_description(&view.host_service_status),
            true,
            theme,
            Switch::new("settings-launch-startup")
                .checked(settings.launch_on_startup)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.launch_on_startup = enabled,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .child({
            let auto_start_enabled = settings.launch_on_startup;
            let desc = if auto_start_enabled {
                t("settings.general.autostart_silent_desc_enabled")
            } else {
                t("settings.general.autostart_silent_desc_disabled")
            };
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_x(px(16.0))
                .gap_y(px(8.0))
                .pl(px(14.0))
                .pb(px(12.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w(px(200.0))
                        .when(!auto_start_enabled, |el| el.opacity(0.65))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if auto_start_enabled {
                                    theme.foreground
                                } else {
                                    theme.muted
                                })
                                .child(t("settings.general.autostart_silent_title")),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(desc),
                        ),
                )
                .child(
                    div().flex_shrink_0().max_w_full().child(
                        Switch::new("settings-launch-minimized")
                            .checked(settings.launch_minimized_on_startup)
                            .disabled(!auto_start_enabled)
                            .on_click(cx.listener(|view, checked: &bool, window, cx| {
                                let enabled = *checked;
                                view.commit_settings_change(
                                    |draft| draft.launch_minimized_on_startup = enabled,
                                    window,
                                    cx,
                                );
                            })),
                    ),
                )
        })
        .child(setting_row(
            t("settings.general.prevent_sleep_title"),
            t("settings.general.prevent_sleep_desc"),
            true,
            theme,
            Switch::new("settings-prevent-sleep")
                .checked(prefs.prevent_sleep)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.prevent_sleep = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.general.clipboard_assist_title"),
            t("settings.general.clipboard_assist_desc"),
            true,
            theme,
            Switch::new("settings-clipboard-assist")
                .checked(prefs.clipboard_assist_auto_detect)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.clipboard_assist_auto_detect = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(render_hardware_codec_row(view, show_host_svc, theme, cx));

    if show_host_svc
        && let Some(host_service_row) =
            settings_host_service::render_host_service_row(view, false, theme, cx)
    {
        card = card.child(host_service_row);
    }

    card.into_any_element()
}
