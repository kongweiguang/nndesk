//! 远程协助左卡`本机协助凭证`视图：允许他人接入开关（关闭柔和降饱和并显示安全提示）、
//! 等宽协助票据复制、分组 6 位临时 PIN（显隐切换 + 手动刷新）与一键复制分享口令。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::system::PlatformPermissionState;

use crate::{
    console::{
        MainConsoleView, NoticeKind,
        quick_assist::{compact_ticket, format_pin},
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

/// 依据本机权限巡检结果生成远程协助凭证卡内的权限就绪引导条文案与首选跳转权限项。
///
/// 仅当 `missing_permissions` 非空时返回 `Some((summary, primary_permission))`；
/// 授权完整后返回 `None`，卡片自动隐藏提示条且不产生布局抖动。
pub fn permission_banner_summary(state: &PlatformPermissionState) -> Option<(String, String)> {
    let primary = state
        .missing_permissions
        .iter()
        .find(|item| !item.trim().is_empty())?
        .trim()
        .to_owned();
    let summary = state
        .guidance
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "需授予系统权限（{}）后方可被远控",
                state.missing_permissions.join("、")
            )
        });
    Some((summary, primary))
}

/// 渲染左卡`本机协助凭证`：与右卡局域网发现 50% / 50% 并排对称，关闭接入时柔和降饱和并展示安全提示。
pub fn render_local_device_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let allow_assist = view.allow_remote_assist;
    let pin_visible = view.pin_visible;
    let ticket_full = view.share_ticket.clone();
    let ticket_display = compact_ticket(&ticket_full);
    let raw_pin = view.temporary_pin.clone();
    let formatted_pin = format_pin(&raw_pin);
    let pin_display = if pin_visible {
        formatted_pin
    } else {
        "••• •••".to_owned()
    };
    let relay_ready = view.node_status.ready;
    let relay_summary = view.node_status.path_summary.clone();
    let permission_banner = permission_banner_summary(&view.permission_state);
    let pin_rotation_note = match view.settings_draft.access_policy.pin_rotation {
        nndesk_domain::PinRotationPolicy::EveryMinutes(mins) => {
            format!("每 {mins} 分钟自动轮换 · 端到端加密")
        }
        nndesk_domain::PinRotationPolicy::PerSession => {
            "单次连接后自动轮换 · 端到端加密".to_owned()
        }
        nndesk_domain::PinRotationPolicy::Disabled => "手动刷新轮换 · 端到端加密".to_owned(),
    };

    panel_card(theme)
        .flex_1()
        .min_w(px(330.0))
        .justify_between()
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(theme.text_body)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child("本机协助凭证"),
                                )
                                .child(soft_tag(
                                    theme,
                                    if allow_assist {
                                        "可被接入"
                                    } else {
                                        "已暂停"
                                    },
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child("允许他人接入"),
                                )
                                .child(
                                    Switch::new("assist-allow-incoming")
                                        .checked(allow_assist)
                                        .on_click(cx.listener(
                                            |view, checked: &bool, window, cx| {
                                                let next = *checked;
                                                view.commit_settings_change(
                                                    |draft| {
                                                        draft.access_policy.allow_incoming = next
                                                    },
                                                    window,
                                                    cx,
                                                );
                                                if let Some(err) = view.settings_save_error.clone()
                                                {
                                                    let persisted = view
                                                        .bridge
                                                        .settings()
                                                        .access_policy
                                                        .allow_incoming;
                                                    view.allow_remote_assist = persisted;
                                                    view.settings_draft
                                                        .access_policy
                                                        .allow_incoming = persisted;
                                                    view.show_notice(
                                                        NoticeKind::Error,
                                                        format!("切换失败：{err}"),
                                                        cx,
                                                    );
                                                } else {
                                                    view.allow_remote_assist = next;
                                                    view.show_notice(
                                                        NoticeKind::Info,
                                                        if next {
                                                            "已开启本机远程协助接入"
                                                        } else {
                                                            "已关闭外部远程协助接入"
                                                        },
                                                        cx,
                                                    );
                                                }
                                            },
                                        )),
                                ),
                        ),
                )
                .when_some(permission_banner, |col, (summary, primary_perm)| {
                    col.child(
                        div()
                            .id("assist-permission-readiness-bar")
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.warning)
                            .bg(theme.background)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(theme.warning)
                                            .child(Icon::new(IconName::Shield).size(px(14.0))),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.foreground)
                                            .child(summary),
                                    ),
                            )
                            .child(
                                Button::new("assist-open-permission-settings")
                                    .ghost()
                                    .xsmall()
                                    .label("打开系统设置")
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        match view.bridge.open_permission_settings(&primary_perm) {
                                            Ok(()) => {
                                                view.permission_state =
                                                    view.bridge.platform_permission_state();
                                                view.show_notice(
                                                    NoticeKind::Info,
                                                    "已打开系统权限设置，授权完成后将自动就绪",
                                                    cx,
                                                );
                                            }
                                            Err(err) => {
                                                view.show_notice(NoticeKind::Error, err, cx);
                                            }
                                        }
                                    })),
                            ),
                    )
                })
                .when(!allow_assist, |col| {
                    col.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(theme.background)
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(
                                div()
                                    .text_color(theme.warning)
                                    .child(Icon::new(IconName::Shield).size(px(14.0))),
                            )
                            .child("已暂停外部临时接入，对方暂时无法通过下方凭证连接本机"),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .opacity(if allow_assist { 1.0 } else { 0.52 })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child("本机协助票据 (Iroh P2P)"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(5.0))
                                                .text_size(theme.text_xs)
                                                .text_color(if relay_ready {
                                                    theme.subtle
                                                } else {
                                                    theme.warning
                                                })
                                                .child(status_dot(theme, relay_ready))
                                                .child(relay_summary),
                                        ),
                                )
                                .child(
                                    div()
                                        .h(px(40.0))
                                        .px(px(12.0))
                                        .rounded(theme.radius_ctrl)
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.background)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(ThemeTokens::mono_font_family())
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(ticket_display),
                                        )
                                        .child(
                                            Button::new("assist-copy-ticket")
                                                .ghost()
                                                .xsmall()
                                                .disabled(!allow_assist)
                                                .icon(IconName::Copy)
                                                .tooltip("复制完整协助票据")
                                                .on_click(cx.listener(|view, _, _, cx| {
                                                    let latest = view.bridge.local_share_ticket();
                                                    view.share_ticket = latest.clone();
                                                    view.copy_text(
                                                        &latest,
                                                        "已复制最新本机 Iroh 协助票据",
                                                        cx,
                                                    );
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child("临时验证码"),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.subtle)
                                                .child(pin_rotation_note),
                                        ),
                                )
                                .child(
                                    div()
                                        .h(px(44.0))
                                        .px(px(12.0))
                                        .rounded(theme.radius_ctrl)
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.background)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .font_family(ThemeTokens::mono_font_family())
                                                .text_size(px(17.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(theme.foreground)
                                                .child(pin_display),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(2.0))
                                                .child(
                                                    Button::new("assist-copy-pin")
                                                        .ghost()
                                                        .xsmall()
                                                        .disabled(!allow_assist)
                                                        .icon(IconName::Copy)
                                                        .tooltip("复制 6 位临时验证码")
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            let latest_pin =
                                                                view.bridge.local_temporary_pin();
                                                            view.temporary_pin = latest_pin.clone();
                                                            view.copy_text(
                                                                &latest_pin,
                                                                "已复制最新 6 位临时验证码",
                                                                cx,
                                                            );
                                                        })),
                                                )
                                                .child(
                                                    Button::new("assist-toggle-pin-visibility")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(if pin_visible {
                                                            IconName::EyeOff
                                                        } else {
                                                            IconName::Eye
                                                        })
                                                        .tooltip(if pin_visible {
                                                            "隐藏验证码"
                                                        } else {
                                                            "显示验证码"
                                                        })
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            view.pin_visible = !view.pin_visible;
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("assist-refresh-pin")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::RefreshCw)
                                                        .tooltip("刷新临时验证码")
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            match view
                                                                .bridge
                                                                .refresh_temporary_pin()
                                                            {
                                                                Ok(pin) => {
                                                                    view.temporary_pin = pin;
                                                                    view.show_notice(
                                                                        NoticeKind::Success,
                                                                        "已刷新 6 位临时验证码",
                                                                        cx,
                                                                    );
                                                                }
                                                                Err(err) => {
                                                                    view.show_notice(
                                                                        NoticeKind::Error,
                                                                        err,
                                                                        cx,
                                                                    );
                                                                }
                                                            }
                                                        })),
                                                ),
                                        ),
                                ),
                        ),
                ),
        )
        .child(
            Button::new("assist-copy-and-share")
                .w_full()
                .small()
                .disabled(!allow_assist)
                .icon(IconName::Share2)
                .label("复制分享口令")
                .on_click(cx.listener(|view, _, _, cx| {
                    let latest = view.bridge.local_share_ticket();
                    view.share_ticket = latest.clone();
                    let latest_pin = view.bridge.local_temporary_pin();
                    view.temporary_pin = latest_pin.clone();
                    let pin = format_pin(&latest_pin);
                    let bundle = format!("nnDesk 远程协助\n票据：{latest}\n验证码：{pin}");
                    view.copy_text(&bundle, "已复制最新分享口令，可直接发送至微信或飞书", cx);
                })),
        )
        .into_any_element()
}
