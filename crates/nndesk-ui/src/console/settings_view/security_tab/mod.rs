//! 设置页「安全」分页实现：同账号控制权限、允许外部设备接入、外部验证方式与无人值守密码管理、协助文件互传。
//!
//! 拆离自 `console/settings_view.rs`，异步提交与回执逻辑拆分至 `settings_security_actions.rs` 以保持单文件 `<450` 行；
//! 展示规则集中于纯函数 `describe_security_auth_section`，便于测试与视图共享单一真值。
//!
//! @author kongweiguang

mod actions;
mod password;

pub use actions::{should_apply_unattended_password_result, unattended_password_result_notice};
use gpui_kit::{
    AnyElement, Context, SharedString, Window,
    component::{
        Disableable as _,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::AssistAuthMode,
    console::{
        MainConsoleView, NoticeKind,
        settings_tabs::{
            choice_button_with_disabled, setting_row, setting_row_with_desc,
        },
    },
    i18n::{t, tf},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 「设置 → 安全」外部验证方式与无人值守密码区块的纯展示状态模型，供渲染与外置测试共享。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecurityAuthSectionPresentation {
    pub mode_controls_disabled: bool,
    pub subtitle: &'static str,
    pub subtitle_is_warning: bool,
    pub show_password_section: bool,
    pub password_status_label: &'static str,
    pub password_status_is_warning: bool,
    pub show_clear_button: bool,
    pub show_inactive_password_manage_row: bool,
}

/// 纯函数：根据外部接入开关、验证方式与是否已配置固定密码推导安全页验证区块展示状态。
pub fn describe_security_auth_section(
    allow_incoming: bool,
    auth_mode: AssistAuthMode,
    unattended_configured: bool,
) -> SecurityAuthSectionPresentation {
    if !allow_incoming {
        return SecurityAuthSectionPresentation {
            mode_controls_disabled: true,
            subtitle: t("settings.security.auth_disabled_subtitle"),
            subtitle_is_warning: false,
            show_password_section: false,
            password_status_label: if unattended_configured {
                t("settings.security.pwd_status_configured")
            } else {
                t("settings.security.pwd_status_unset")
            },
            password_status_is_warning: false,
            show_clear_button: false,
            show_inactive_password_manage_row: unattended_configured,
        };
    }
    let show_password_section = matches!(
        auth_mode,
        AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
    );
    let missing_required_pwd =
        auth_mode == AssistAuthMode::UnattendedOnly && !unattended_configured;
    let password_status_label = if unattended_configured {
        t("settings.security.pwd_status_configured")
    } else if missing_required_pwd {
        t("settings.security.pwd_status_missing_required")
    } else {
        t("settings.security.pwd_status_unset")
    };
    SecurityAuthSectionPresentation {
        mode_controls_disabled: false,
        subtitle: t("settings.security.auth_enabled_subtitle"),
        subtitle_is_warning: false,
        show_password_section,
        password_status_label,
        password_status_is_warning: missing_required_pwd,
        show_clear_button: show_password_section && unattended_configured,
        show_inactive_password_manage_row: !show_password_section && unattended_configured,
    }
}

/// 解析无人值守密码操作按钮展示文案：提交中按清空/写入意图切换明确进度反馈，平时区分新建与更新。
pub fn unattended_password_button_label(
    busy: bool,
    clearing: bool,
    configured: bool,
) -> &'static str {
    if busy && clearing {
        t("settings.security.pwd_btn_clearing")
    } else if busy {
        t("settings.security.pwd_btn_saving")
    } else if configured {
        t("settings.security.pwd_btn_update")
    } else {
        t("settings.security.pwd_btn_save")
    }
}

/// 根据本机是否已配置无人值守密码返回输入框占位提示文案。
pub fn unattended_password_placeholder(configured: bool) -> &'static str {
    if configured {
        t("settings.security.pwd_placeholder_update")
    } else {
        t("settings.security.pwd_placeholder_new")
    }
}

/// 当密码配置状态发生变化时同步输入框占位文案，避免每次渲染无谓触发实体重绘。
pub(crate) fn sync_unattended_password_placeholder(
    view: &MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let expected = unattended_password_placeholder(view.unattended_password_configured);
    if view
        .unattended_password_input
        .read(cx)
        .presentation()
        .placeholder()
        .as_ref()
        != expected
    {
        view.unattended_password_input.update(cx, |state, cx| {
            state.set_placeholder(expected, window, cx);
        });
    }
}

/// 渲染「外部验证方式」行，复用共享分段按钮与设置行布局并在展开密码区时隐去多余底分割线。
fn render_auth_mode_row(
    view: &MainConsoleView,
    presentation: &SecurityAuthSectionPresentation,
    auth_mode: AssistAuthMode,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let auth_mode_options = [
        (
            "settings-auth-pin",
            t("settings.security.auth_pin_only"),
            AssistAuthMode::PinOnly,
        ),
        (
            "settings-auth-unattended",
            t("settings.security.auth_unattended_only"),
            AssistAuthMode::UnattendedOnly,
        ),
        (
            "settings-auth-both",
            t("settings.security.auth_both"),
            AssistAuthMode::Both,
        ),
    ];
    let disabled =
        presentation.mode_controls_disabled || view.unattended_password_pending.is_some();
    let mut group = div().flex().flex_wrap().items_center().gap(px(6.0));
    for (id, label, target_mode) in auth_mode_options {
        group = group.child(choice_button_with_disabled(
            id,
            label,
            auth_mode == target_mode,
            disabled,
            theme,
            cx.listener(move |view, _, _, cx| {
                let _ = view.commit_ui_prefs_change(|p| p.assist_auth_mode = target_mode, cx);
            }),
        ));
    }
    let controls = group.into_any_element();
    let show_divider = !presentation.show_password_section;
    if !presentation.subtitle_is_warning {
        return setting_row(
            t("settings.security.auth_mode_title"),
            presentation.subtitle,
            show_divider,
            theme,
            controls,
        );
    }
    let warning_desc = div()
        .flex()
        .items_center()
        .gap(theme.metrics.gap_sm)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
        .child(
            div()
                .w(theme.metrics.gap_sm)
                .h(theme.metrics.gap_sm)
                .flex_shrink_0()
                .rounded_full()
                .bg(theme.warning),
        )
        .child(presentation.subtitle)
        .into_any_element();
    setting_row_with_desc(
        t("settings.security.auth_mode_title"),
        warning_desc,
        show_divider,
        theme,
        controls,
    )
}


/// 渲染「安全」分页：同账号控制权限、允许外部设备接入、外部验证方式与无人值守密码、协助文件互传权限。
pub(in crate::console) fn render_security_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let auth_mode = prefs.assist_auth_mode;
    let presentation = describe_security_auth_section(
        settings.access_policy.allow_incoming,
        auth_mode,
        view.unattended_password_configured,
    );

    panel_card(theme)
        .child(section_header(
            theme,
            t("settings.security.section_title"),
            Some(SharedString::from(t("settings.security.section_desc"))),
        ))
        .child(setting_row(
            t("settings.security.allow_same_account_title"),
            t("settings.security.allow_same_account_desc"),
            true,
            theme,
            Switch::new("settings-allow-same-account")
                .checked(prefs.allow_same_account_control)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_same_account_control = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.security.allow_same_account_takeover_title"),
            if prefs.allow_same_account_control {
                t("settings.security.allow_same_account_takeover_desc")
            } else {
                t("settings.security.allow_same_account_takeover_desc_disabled")
            },
            true,
            theme,
            Switch::new("settings-allow-same-account-takeover")
                .checked(settings.access_policy.allow_same_account_takeover)
                .disabled(!prefs.allow_same_account_control)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    if !view.commit_settings_change(
                        |draft| draft.access_policy.allow_same_account_takeover = enabled,
                        window,
                        cx,
                    ) {
                        view.settings_draft
                            .access_policy
                            .allow_same_account_takeover = view
                            .bridge
                            .settings()
                            .access_policy
                            .allow_same_account_takeover;
                        if let Some(err) = view.last_settings_error().map(str::to_owned) {
                            view.show_notice(
                                NoticeKind::Error,
                                tf("settings.security.switch_failed", &[("err", err.as_str())]),
                                cx,
                            );
                        }
                    }
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            t("settings.security.allow_incoming_title"),
            t("settings.security.allow_incoming_desc"),
            true,
            theme,
            Switch::new("settings-allow-incoming-assist")
                .checked(settings.access_policy.allow_incoming)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    if !view.commit_settings_change(
                        |draft| draft.access_policy.allow_incoming = enabled,
                        window,
                        cx,
                    ) {
                        view.settings_draft.access_policy.allow_incoming =
                            view.bridge.settings().access_policy.allow_incoming;
                        if let Some(err) = view.last_settings_error().map(str::to_owned) {
                            view.show_notice(
                                NoticeKind::Error,
                                tf("settings.security.switch_failed", &[("err", err.as_str())]),
                                cx,
                            );
                        }
                    }
                }))
                .into_any_element(),
        ))
        .child(render_auth_mode_row(
            view,
            &presentation,
            auth_mode,
            theme,
            cx,
        ))
        .when(presentation.show_password_section, |card| {
            card.child(password::render_unattended_password_section(
                view,
                auth_mode,
                &presentation,
                theme,
                cx,
            ))
        })
        .when(presentation.show_inactive_password_manage_row, |card| {
            card.child(password::render_inactive_password_manage_row(
                view, auth_mode, theme, cx,
            ))
        })
        .child(setting_row(
            t("settings.security.allow_assist_files_title"),
            t("settings.security.allow_assist_files_desc"),
            false,
            theme,
            Switch::new("settings-allow-assist-files")
                .checked(prefs.allow_assist_file_transfer)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    let _ =
                        view.commit_ui_prefs_change(|p| p.allow_assist_file_transfer = enabled, cx);
                }))
                .into_any_element(),
        ))
        .into_any_element()
}
