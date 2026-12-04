//! 远程协助视图：精致三段式结构——顶部一体化焦点连接条（智能解析分享口令 + 最近连接胶囊），
//! 下方 50% / 50% 并排对称双卡：左卡`本机协助凭证`（`quick_assist_local.rs`）与右卡`局域网附近设备 (mDNS)`（`quick_assist_lan.rs`）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::AccessMode;

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind, quick_assist_lan::render_lan_discovery_card,
        quick_assist_local::render_local_device_card,
    },
    theme::ThemeTokens,
};

pub use crate::console::quick_assist_lan::{compact_ticket, format_pin, parse_assist_share_input};

/// 渲染现代三段式远程协助主内容区：顶部焦点连接命令卡 + 下方并排对称双卡（本机凭证 / mDNS 局域网发现）。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("console-pane-quick-assist")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child("远程协助"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("端到端加密 P2P 直连，粘贴分享口令自动拆填票据与验证码"),
                ),
        )
        .child(render_focus_connect_card(view, theme, cx))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_stretch()
                .gap(px(14.0))
                .child(render_local_device_card(view, theme, cx))
                .child(render_lan_discovery_card(view, theme, cx)),
        )
        .into_any_element()
}

/// 统一执行远控连接提交：先尝试智能解析分享口令自动拆填目标与 PIN，再经桥接发起真实 P2P 会话。
pub(crate) fn submit_assist_connection(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let raw_target = view.assist_target_input.read(cx).value().to_string();
    let (parsed_target, parsed_pin) = parse_assist_share_input(&raw_target);
    if parsed_target.is_empty() {
        view.assist_error =
            Some("请输入对端 EndpointId、nnd1:... 协助票据或完整分享口令".to_owned());
        cx.notify();
        return;
    }

    if parsed_target != raw_target.trim() {
        let clean = parsed_target.clone();
        view.assist_target_input.update(cx, |state, cx| {
            state.set_value(clean, window, cx);
        });
    }

    let raw_cred = view.assist_credential_input.read(cx).value().to_string();
    let credential = if !raw_cred.trim().is_empty() {
        Some(raw_cred.trim().to_owned())
    } else if let Some(pin) = parsed_pin {
        let fill = pin.clone();
        view.assist_credential_input.update(cx, |state, cx| {
            state.set_value(fill, window, cx);
        });
        Some(pin)
    } else {
        None
    };

    let req = SessionLaunchRequest {
        device_id: None,
        target_input: parsed_target.clone(),
        credential,
        access_mode: AccessMode::FullControl,
        profile: view.settings_draft.default_profile.clone(),
        preferred_display_id: None,
    };
    match view.bridge.open_session(req) {
        Ok(()) => {
            view.record_recent_assist_target(&parsed_target);
            view.assist_error = None;
            view.show_notice(NoticeKind::Success, "正在建立 P2P 加密连接…", cx);
        }
        Err(err) => {
            view.assist_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染顶部焦点连接命令卡（远控他人优先）：单行组合输入框 + 主按钮 + 最近连接快捷胶囊。
fn render_focus_connect_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.assist_error.clone();
    let recent_targets = sorted_recent_targets(view);

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .p(px(16.0))
        .gap(px(12.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.surface)
        .shadow_sm()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(24.0))
                                .h(px(24.0))
                                .rounded(theme.radius_ctrl)
                                .bg(theme.accent_soft)
                                .text_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::Link2).size(px(14.0))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_body)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("快速远控他人"),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("支持粘贴微信/飞书整段分享口令自动拆填"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&view.assist_target_input)),
                )
                .child(
                    div()
                        .w(px(168.0))
                        .flex_shrink_0()
                        .child(Input::new(&view.assist_credential_input)),
                )
                .child(
                    Button::new("assist-connect-submit")
                        .primary()
                        .label("发起连接 →")
                        .on_click(cx.listener(|view, _, window, cx| {
                            submit_assist_connection(view, window, cx);
                        })),
                ),
        )
        .when(!recent_targets.is_empty(), |card| {
            card.child(render_recent_chips_bar(view, recent_targets, theme, cx))
        })
        .when_some(error_text, |card, err| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .into_any_element()
}

/// 渲染输入栏下方的紧凑「最近连接」胶囊行，支持点击回填、收藏星标、单条移除与一键清空。
fn render_recent_chips_bar(
    view: &MainConsoleView,
    recent_targets: Vec<String>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut tags_row = div().flex().flex_wrap().items_center().gap(px(6.0));
    for target in recent_targets {
        let matched_device = view
            .devices
            .iter()
            .find(|dev| dev.endpoint_id.as_str().eq_ignore_ascii_case(&target));
        let matched_device_id = matched_device.map(|dev| dev.id);
        let is_starred = matched_device
            .map(|dev| dev.favorite)
            .unwrap_or_else(|| view.starred_recent_targets.contains(&target));
        let chip_label = matched_device
            .map(|dev| format!("{} · {}", dev.name, compact_ticket(&target)))
            .unwrap_or_else(|| compact_ticket(&target));

        let target_fill = target.clone();
        let target_star = target.clone();
        let target_remove = target.clone();
        let chip_id = SharedString::from(format!("assist-recent-{target}"));
        let star_id = SharedString::from(format!("assist-recent-star-{target}"));
        let rm_id = SharedString::from(format!("assist-recent-rm-{target}"));

        tags_row = tags_row.child(
            div()
                .id(chip_id)
                .h(px(26.0))
                .pl(px(6.0))
                .pr(px(5.0))
                .rounded_full()
                .border_1()
                .border_color(if is_starred {
                    theme.accent
                } else {
                    theme.border
                })
                .bg(if is_starred {
                    theme.accent_soft
                } else {
                    theme.surface_subtle
                })
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(if is_starred {
                    theme.foreground
                } else {
                    theme.muted
                })
                .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                .on_click(cx.listener(move |view, _, window, cx| {
                    let val = target_fill.clone();
                    view.assist_target_input.update(cx, |state, cx| {
                        state.set_value(val, window, cx);
                    });
                    view.assist_error = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id(star_id)
                        .w(px(16.0))
                        .h(px(16.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(if is_starred {
                            theme.warning
                        } else {
                            theme.subtle
                        })
                        .hover(move |style| style.bg(theme.selected).text_color(theme.warning))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(device_id) = matched_device_id {
                                match view.bridge.toggle_favorite(device_id) {
                                    Ok(updated) => {
                                        view.devices = view.bridge.devices();
                                        view.show_notice(
                                            NoticeKind::Info,
                                            if updated.favorite {
                                                format!("已收藏设备 {}", updated.name)
                                            } else {
                                                format!("已取消收藏 {}", updated.name)
                                            },
                                            cx,
                                        );
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            } else if view.starred_recent_targets.contains(&target_star) {
                                view.starred_recent_targets.remove(&target_star);
                                cx.notify();
                            } else {
                                view.starred_recent_targets.insert(target_star.clone());
                                cx.notify();
                            }
                        }))
                        .child(Icon::new(IconName::Star).size(px(11.0))),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .child(chip_label),
                )
                .child(
                    div()
                        .id(rm_id)
                        .w(px(16.0))
                        .h(px(16.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.subtle)
                        .hover(move |style| style.bg(theme.selected).text_color(theme.foreground))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            view.recent_assist_targets
                                .retain(|item| item != &target_remove);
                            view.starred_recent_targets.remove(&target_remove);
                            view.persist_recent_assist_targets();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).size(px(11.0))),
                ),
        );
    }

    div()
        .pt(px(2.0))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("最近连接"),
                )
                .child(
                    Button::new("assist-clear-recent")
                        .ghost()
                        .xsmall()
                        .label("清空")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.recent_assist_targets.clear();
                            view.starred_recent_targets.clear();
                            view.persist_recent_assist_targets();
                            cx.notify();
                        })),
                ),
        )
        .child(tags_row)
        .into_any_element()
}

/// 按星标优先排序最近连接记录，便于常用设备保持在首行可见位置。
fn sorted_recent_targets(view: &MainConsoleView) -> Vec<String> {
    let mut items = view.recent_assist_targets.clone();
    items.sort_by_key(|target| {
        let starred = view
            .devices
            .iter()
            .find(|dev| dev.endpoint_id.as_str().eq_ignore_ascii_case(target))
            .map(|dev| dev.favorite)
            .unwrap_or_else(|| view.starred_recent_targets.contains(target));
        !starred
    });
    items
}
