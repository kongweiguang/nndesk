//! `400px` 右侧滑出端口映射管理抽屉：新增本地→远端 TCP 映射规则、实时启停监听隧道与移除规则。
//!
//! 视觉与交互严格对齐 `file_drawer.rs`，支持从设备 Hero 动作条、更多菜单及远控会话窗跨窗唤起。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceId;

use crate::{
    bridge::PortForwardRuleView,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, panel_card, soft_tag, status_dot},
    },
};

/// 渲染覆盖在标题栏下方的非破坏性端口映射右侧抽屉（宽 `400px`）。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let target_device_id = view
        .port_forward_drawer_device_id
        .or_else(|| view.selected_device().map(|device| device.id))
        .or_else(|| view.devices.first().map(|device| device.id));
    let target_name = target_device_id
        .and_then(|id| view.devices.iter().find(|item| item.id == id))
        .map(|device| device.name.clone())
        .unwrap_or_else(|| "当前设备".to_owned());

    let mut list = div()
        .id("port-forward-rule-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0));

    if view.port_forward_rules.is_empty() {
        list = list.child(empty_state(
            theme,
            IconName::Network,
            "暂无端口映射规则",
            Some(SharedString::from(
                "在上方填写本地监听端口与远端目标地址，添加后即可经由加密 P2P 通道安全转发 TCP 服务",
            )),
        ));
    } else {
        for item in &view.port_forward_rules {
            list = list.child(render_rule_card(item, target_device_id, theme, cx));
        }
    }

    div()
        .id("console-port-forward-drawer-backdrop")
        .occlude()
        .absolute()
        .top(theme.metrics.titlebar_height)
        .left_0()
        .right_0()
        .bottom_0()
        .bg(theme.scrim)
        .flex()
        .justify_end()
        .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .on_click(cx.listener(|view, _, _, cx| {
            cx.stop_propagation();
            view.close_port_forward_drawer(cx);
        }))
        .child(
            div()
                .id("console-port-forward-drawer")
                .occlude()
                .w(theme.metrics.file_drawer_width)
                .h_full()
                .bg(theme.background)
                .border_l_1()
                .border_color(theme.border)
                .shadow_lg()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(format!("端口映射 · {target_name}")),
                        )
                        .child(
                            Button::new("pf-drawer-close")
                                .ghost()
                                .small()
                                .icon(IconName::X)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_port_forward_drawer(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("经由独立 Iroh QUIC 双向流建立本地→远端 TCP 加密隧道，支持随时启停与删除。"),
                )
                .child(render_add_rule_form(view, target_device_id, theme, cx))
                .child(list)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("pf-drawer-refresh")
                                .ghost()
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("刷新状态")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.port_forward_rules = view.bridge.port_forward_rules();
                                    view.show_notice(NoticeKind::Info, "已刷新端口映射运行状态", cx);
                                })),
                        )
                        .child(
                            Button::new("pf-drawer-collapse")
                                .label("收起")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_port_forward_drawer(cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染抽屉顶部的新增端口映射规则表单（本地端口、远端主机、远端端口与提交按钮）。
fn render_add_rule_form(
    view: &MainConsoleView,
    target_device_id: Option<DeviceId>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.port_forward_error.clone();

    panel_card(theme)
        .p(px(12.0))
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("新建本地→远端转发"),
                )
                .child(soft_tag(theme, "TCP")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(96.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "本地端口"))
                        .child(Input::new(&view.pf_local_port_input)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "远端主机"))
                        .child(Input::new(&view.pf_remote_host_input)),
                )
                .child(
                    div()
                        .w(px(96.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "远端端口"))
                        .child(Input::new(&view.pf_remote_port_input)),
                ),
        )
        .when_some(error_text, |card, err| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .child(
            Button::new("pf-add-rule-submit")
                .primary()
                .w_full()
                .icon(IconName::Plus)
                .label("添加并启动映射")
                .on_click(cx.listener(move |view, _, window, cx| {
                    submit_add_port_forward(view, target_device_id, window, cx);
                })),
        )
        .into_any_element()
}

/// 渲染单条端口映射规则卡片：展示绑定→目标地址、运行状态、`Switch` 实时启停与删除按钮。
fn render_rule_card(
    item: &PortForwardRuleView,
    target_device_id: Option<DeviceId>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let rule = &item.rule;
    let rule_id = rule.id;
    let active = rule.enabled && item.active_local_addr.is_some();
    let local_display = item
        .active_local_addr
        .clone()
        .unwrap_or_else(|| format!("{}:{}", rule.bind_host, rule.bind_port));
    let remote_display = format!("{}:{}", rule.target_host, rule.target_port);
    let status_text = if active { "运行中" } else { "已停止" };

    panel_card(theme)
        .id(SharedString::from(format!("pf-rule-card-{rule_id}")))
        .p(px(12.0))
        .gap(px(8.0))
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
                        .gap(px(6.0))
                        .min_w_0()
                        .child(status_dot(theme, active))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { theme.success } else { theme.muted })
                                .child(status_text),
                        )
                        .child(soft_tag(theme, "TCP")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Switch::new(SharedString::from(format!("pf-rule-switch-{rule_id}")))
                                .checked(rule.enabled)
                                .on_click(cx.listener(move |view, checked: &bool, _, cx| {
                                    let Some(device_id) = target_device_id else {
                                        view.show_notice(
                                            NoticeKind::Error,
                                            "请先选择目标设备再操作端口映射",
                                            cx,
                                        );
                                        return;
                                    };
                                    let next_enabled = *checked;
                                    match view.bridge.toggle_port_forward_rule(
                                        device_id,
                                        rule_id,
                                        next_enabled,
                                    ) {
                                        Ok(_) => {
                                            view.port_forward_rules =
                                                view.bridge.port_forward_rules();
                                            view.port_forward_error = None;
                                            view.show_notice(
                                                NoticeKind::Info,
                                                if next_enabled {
                                                    "端口映射隧道已启动"
                                                } else {
                                                    "端口映射隧道已停止"
                                                },
                                                cx,
                                            );
                                        }
                                        Err(err) => {
                                            view.port_forward_error = Some(err.clone());
                                            view.show_notice(NoticeKind::Error, err, cx);
                                        }
                                    }
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("pf-rule-delete-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    match view.bridge.remove_port_forward_rule(rule_id) {
                                        Ok(()) => {
                                            view.port_forward_rules =
                                                view.bridge.port_forward_rules();
                                            view.port_forward_error = None;
                                            view.show_notice(
                                                NoticeKind::Info,
                                                "已移除端口映射规则",
                                                cx,
                                            );
                                        }
                                        Err(err) => {
                                            view.port_forward_error = Some(err.clone());
                                            view.show_notice(NoticeKind::Error, err, cx);
                                        }
                                    }
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(local_display)
                .child(
                    Icon::new(IconName::ArrowRight)
                        .size(px(12.0))
                        .text_color(theme.subtle),
                )
                .child(remote_display),
        )
        .into_any_element()
}

/// 校验并提交新增端口映射表单，成功后清空端口输入框并刷新抽屉规则列表。
pub(crate) fn submit_add_port_forward(
    view: &mut MainConsoleView,
    target_device_id: Option<DeviceId>,
    window: &mut gpui_kit::Window,
    cx: &mut Context<MainConsoleView>,
) {
    let Some(device_id) = target_device_id else {
        view.port_forward_error = Some("请先选择目标设备再添加端口映射".to_owned());
        cx.notify();
        return;
    };
    let local_raw = view.pf_local_port_input.read(cx).value().trim().to_owned();
    let host_raw = view.pf_remote_host_input.read(cx).value().trim().to_owned();
    let remote_raw = view.pf_remote_port_input.read(cx).value().trim().to_owned();

    let Ok(local_port) = local_raw.parse::<u16>() else {
        view.port_forward_error = Some("请输入有效的本地端口号（1~65535）".to_owned());
        cx.notify();
        return;
    };
    if local_port == 0 {
        view.port_forward_error = Some("本地端口不能为 0".to_owned());
        cx.notify();
        return;
    }
    let remote_host = if host_raw.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        host_raw
    };
    let Ok(remote_port) = remote_raw.parse::<u16>() else {
        view.port_forward_error = Some("请输入有效的远端端口号（1~65535）".to_owned());
        cx.notify();
        return;
    };
    if remote_port == 0 {
        view.port_forward_error = Some("远端端口不能为 0".to_owned());
        cx.notify();
        return;
    }

    match view
        .bridge
        .add_port_forward_rule(device_id, local_port, remote_host, remote_port)
    {
        Ok(created) => {
            view.port_forward_rules = view.bridge.port_forward_rules();
            view.port_forward_error = None;
            view.pf_local_port_input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
            view.pf_remote_port_input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
            let addr = created
                .active_local_addr
                .unwrap_or_else(|| format!("127.0.0.1:{local_port}"));
            view.show_notice(
                NoticeKind::Success,
                format!(
                    "端口映射已启动：{addr} → {}:{}",
                    created.rule.target_host, created.rule.target_port
                ),
                cx,
            );
        }
        Err(err) => {
            view.port_forward_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染抽屉输入字段的小号辅助标签。
fn field_label(theme: ThemeTokens, text: &'static str) -> AnyElement {
    div()
        .text_size(px(11.0))
        .text_color(theme.muted)
        .child(text)
        .into_any_element()
}
