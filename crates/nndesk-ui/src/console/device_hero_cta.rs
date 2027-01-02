//! 设备指挥卡右侧分层 CTA 按钮簇（自 `device_hero_preview.rs` 拆离）。
//!
//! @author kongweiguang

//! 彻底告别花哨深蓝光环背景与装饰噪点。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, Role, TestSupportExt as _, anchored,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, StreamProfile};

use crate::{
    console::{
        MainConsoleView, NoticeKind,
        device_detail::render_device_context_menu,
    },
    theme::ThemeTokens,
};

/// 渲染顶部设备指挥卡：左侧 `44×44` 系统图标与精炼技术摘要，右侧清晰分层操作 CTA 与 `⋮` 菜单，
/// 顶部设备指挥卡右侧 CTA 渲染参数集合。
pub(crate) struct CommandCtaSpec {
    pub(crate) device_id: nndesk_domain::DeviceId,
    pub(crate) device_name: String,
    pub(crate) online: bool,
    pub(crate) connected: bool,
    pub(crate) is_explicit_local: bool,
    pub(crate) has_saved_password: bool,
    pub(crate) active_sessions: usize,
    pub(crate) has_wol: bool,
    pub(crate) wake_busy: bool,
    pub(crate) launching: bool,
    pub(crate) menu_open: bool,
    pub(crate) default_profile: StreamProfile,
}

/// 渲染指挥卡右侧操作簇：根据已连接 / 在线或本地跨网可直连 / 离线含 WoL / 账号确认离线呈现主次按钮及 `⋮` 菜单。
pub(crate) fn render_command_cta_cluster(
    spec: CommandCtaSpec,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = spec.device_id;
    let profile_connect = spec.default_profile.clone();
    let profile_view = spec.default_profile.clone();
    let profile_menu = spec.default_profile;

    let mut cluster = div().flex_shrink_0().flex().items_center().gap(px(8.0));

    if spec.connected {
        cluster = cluster
            .child(
                Button::new("device-cmd-focus")
                    .primary()
                    .icon(IconName::MonitorPlay)
                    .label(crate::i18n::t("console.device_hero.show_window"))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        match view.bridge.focus_device_session(&device_id) {
                            Ok(()) => view.show_notice(
                                NoticeKind::Info,
                                crate::i18n::t("console.device_hero.window_focused_notice"),
                                cx,
                            ),
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
            )
            .child(
                div()
                    .id("device-cmd-disconnect")
                    .role(Role::Button)
                    .aria_label(crate::i18n::t("console.device_hero.disconnect"))
                    .h(px(32.0))
                    .px(px(12.0))
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.danger.opacity(0.45))
                    .bg(theme.background)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme.text_sm)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .hover(move |style| style.bg(theme.danger_hover).border_color(theme.danger))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        match view.bridge.disconnect_device_sessions(&device_id) {
                            Ok(()) => {
                                view.refresh_snapshots(cx);
                                view.show_notice(
                                    NoticeKind::Info,
                                    crate::i18n::t("console.device_hero.disconnected_all_notice"),
                                    cx,
                                );
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    }))
                    .child(crate::i18n::t("console.device_hero.disconnect")),
            );
    } else if spec.online || spec.is_explicit_local {
        cluster = cluster
            .child(
                Button::new("device-cmd-connect")
                    .primary()
                    .disabled(spec.launching)
                    .icon(IconName::Monitor)
                    .label(if spec.launching {
                        crate::i18n::t("console.device_hero.connecting")
                    } else {
                        crate::i18n::t("console.device_hero.connect_desktop")
                    })
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.launch_device_session_in(
                            device_id,
                            AccessMode::FullControl,
                            profile_connect.clone(),
                            None,
                            window,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("device-cmd-viewonly")
                    .outline()
                    .disabled(spec.launching)
                    .icon(IconName::Eye)
                    .label(crate::i18n::t("console.device_hero.view_only"))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.launch_device_session_in(
                            device_id,
                            AccessMode::ViewOnly,
                            profile_view.clone(),
                            None,
                            window,
                            cx,
                        );
                    })),
            );
    } else if spec.has_wol {
        let wake_busy = spec.wake_busy;
        cluster = cluster.child(
            Button::new("device-cmd-wol")
                .primary()
                .disabled(wake_busy)
                .icon(IconName::Power)
                .label(if wake_busy {
                    crate::i18n::t("console.device_hero.waking")
                } else {
                    crate::i18n::t("console.device_hero.wake_on_lan")
                })
                .on_click(cx.listener(move |view, _, _, cx| {
                    if wake_busy {
                        return;
                    }
                    view.wake_device_async(device_id, cx);
                })),
        );
    } else {
        cluster = cluster.child(
            Button::new("device-cmd-offline")
                .outline()
                .disabled(true)
                .icon(IconName::Monitor)
                .label(crate::i18n::t("console.device_hero.device_offline")),
        );
    }

    cluster
        .child(
            div()
                .relative()
                .flex_shrink_0()
                .child(
                    div()
                        .id("device-more-menu-trigger")
                        .test_support()
                        .role(Role::Button)
                        .aria_label(crate::i18n::t("console.device_hero.more_actions"))
                        .w(px(32.0))
                        .h(px(32.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if spec.menu_open {
                            theme.border_strong
                        } else {
                            theme.border
                        })
                        .bg(if spec.menu_open {
                            theme.hover
                        } else {
                            theme.background
                        })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(|window, cx| {
                            Tooltip::new(crate::i18n::t("console.device_hero.more_actions"))
                                .build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.device_menu_open = !view.device_menu_open;
                            view.more_actions_open = false;
                            window.focus(&view.focus_handle, cx);
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::EllipsisVertical).small()),
                )
                .when(spec.menu_open, |anchor_host| {
                    anchor_host.child(
                        div().absolute().top_full().right_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopRight)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_device_context_menu(
                                        crate::console::device_detail::DeviceContextMenuSpec {
                                            device_id,
                                            device_name: spec.device_name,
                                            active_sessions: spec.active_sessions,
                                            online: spec.online,
                                            has_saved_password: spec.has_saved_password,
                                            default_profile: profile_menu,
                                        },
                                        theme,
                                        cx,
                                    )),
                            )
                            .with_priority(1),
                        ),
                    )
                }),
        )
        .into_any_element()
}

