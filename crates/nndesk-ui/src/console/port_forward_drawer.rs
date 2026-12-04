//! `400px` 右侧滑出端口映射管理抽屉：常用服务快捷模板胶囊、本地端口冲突检测与推荐端口、
//! 远端内网跳板 IP 说明、按设备隔离的本地→远端 TCP 映射规则实时启停与移除。
//!
//! 全部新增/启停/删除操作通过后台执行器异步调度，绝不在按需建链期间阻塞 GPUI 主渲染线程。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceId;

use crate::{
    bridge::UiAppBridge,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, panel_card, soft_tag},
    },
};

#[path = "port_forward_submit.rs"]
mod submit;
use submit::render_rule_card;
pub(crate) use submit::submit_add_port_forward;
pub use submit::{resolve_port_forward_add_feedback, resolve_port_forward_toggle_feedback};

/// 端口映射抽屉顶部的常用开发与运维服务快捷模板描述符。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortForwardQuickTemplate {
    pub id: &'static str,
    pub label: &'static str,
    pub preferred_local_port: u16,
    pub remote_port: u16,
}

/// 1:1 对齐产品规范的常用服务快捷模板集合（`SSH 22` / `RDP 3389` / `MySQL 3306` / `Redis 6379` / `Web 5173` / `Web 8080`）。
pub const PORT_FORWARD_TEMPLATES: [PortForwardQuickTemplate; 6] = [
    PortForwardQuickTemplate {
        id: "pf-tpl-ssh",
        label: "SSH 22",
        preferred_local_port: 10022,
        remote_port: 22,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-rdp",
        label: "RDP 3389",
        preferred_local_port: 13389,
        remote_port: 3389,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-mysql",
        label: "MySQL 3306",
        preferred_local_port: 13306,
        remote_port: 3306,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-redis",
        label: "Redis 6379",
        preferred_local_port: 16379,
        remote_port: 6379,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-web-5173",
        label: "Web 5173",
        preferred_local_port: 5173,
        remote_port: 5173,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-web-8080",
        label: "Web 8080",
        preferred_local_port: 8080,
        remote_port: 8080,
    },
];

/// 本地监听端口可用性评估结果：若存在特权端口受限或已占用冲突，返回可读原因与推荐空闲端口。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalPortConflictAdvice {
    pub reason: String,
    pub recommended_port: u16,
}

/// 评估用户填写的本地监听端口字符串是否存在特权受限或占用冲突，并给出智能推荐端口。
pub fn evaluate_local_port_conflict(
    raw_local_port: &str,
    bridge: &dyn UiAppBridge,
) -> Option<LocalPortConflictAdvice> {
    let trimmed = raw_local_port.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(port) = trimmed.parse::<u16>() else {
        return None;
    };
    if port == 0 {
        return Some(LocalPortConflictAdvice {
            reason: "端口 0 不可作为固定映射入口".to_owned(),
            recommended_port: bridge.recommend_available_local_port(18080),
        });
    }
    if port < 1024 {
        let rec = bridge.recommend_available_local_port(port.saturating_add(10_000));
        return Some(LocalPortConflictAdvice {
            reason: format!("本地端口 {port} 为系统特权端口（<1024），普通权限可能无法监听"),
            recommended_port: rec,
        });
    }
    if !bridge.is_local_port_available(port) {
        let rec = bridge.recommend_available_local_port(port.saturating_add(1));
        return Some(LocalPortConflictAdvice {
            reason: format!("本地端口 {port} 当前已被占用或与现有映射规则冲突"),
            recommended_port: rec,
        });
    }
    None
}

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
                "点击上方快捷服务模板或填写端口，无需打开远控画面即可经加密 QUIC 隧道转发服务",
            )),
        ));
    } else {
        for item in &view.port_forward_rules {
            list = list.child(render_rule_card(
                item,
                target_device_id,
                view.port_forward_busy,
                theme,
                cx,
            ));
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
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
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
                .py(px(16.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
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
                .child(render_add_rule_form(view, target_device_id, theme, cx))
                .child(list)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(2.0))
                        .child(
                            Button::new("pf-drawer-refresh")
                                .ghost()
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("刷新状态")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.refresh_port_forward_rules_for(target_device_id);
                                    view.show_notice(
                                        NoticeKind::Info,
                                        "已刷新端口映射运行状态",
                                        cx,
                                    );
                                })),
                        )
                        .child(Button::new("pf-drawer-collapse").label("收起").on_click(
                            cx.listener(|view, _, _, cx| {
                                view.close_port_forward_drawer(cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
}

/// 渲染新增端口映射表单：快捷模板胶囊、端口与内网跳板主机输入、冲突推荐条与异步提交按钮。
fn render_add_rule_form(
    view: &MainConsoleView,
    target_device_id: Option<DeviceId>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.port_forward_error.clone();
    let busy = view.port_forward_busy;
    let local_raw = view.pf_local_port_input.read(cx).value().to_string();
    let host_raw = view
        .pf_remote_host_input
        .read(cx)
        .value()
        .trim()
        .to_string();
    let conflict = evaluate_local_port_conflict(&local_raw, view.bridge.as_ref());
    let is_lan_jump = !host_raw.is_empty() && host_raw != "127.0.0.1";

    let mut templates_row = div()
        .id("pf-quick-templates")
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(5.0));
    for tpl in PORT_FORWARD_TEMPLATES {
        let remote_str = tpl.remote_port.to_string();
        let active = view.pf_remote_port_input.read(cx).value().trim() == remote_str;
        templates_row = templates_row.child(
            div()
                .id(tpl.id)
                .px(px(7.0))
                .py(px(3.0))
                .rounded_full()
                .border_1()
                .border_color(if active { theme.accent } else { theme.border })
                .bg(if active {
                    theme.accent_soft
                } else {
                    theme.surface_subtle
                })
                .cursor_pointer()
                .text_size(px(11.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { theme.accent } else { theme.muted })
                .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                .on_click(cx.listener(move |view, _, window, cx| {
                    let rec_local = view
                        .bridge
                        .recommend_available_local_port(tpl.preferred_local_port);
                    view.pf_local_port_input.update(cx, |state, cx| {
                        state.set_value(rec_local.to_string(), window, cx);
                    });
                    if view.pf_remote_host_input.read(cx).value().trim().is_empty() {
                        view.pf_remote_host_input.update(cx, |state, cx| {
                            state.set_value("127.0.0.1".to_owned(), window, cx);
                        });
                    }
                    view.pf_remote_port_input.update(cx, |state, cx| {
                        state.set_value(tpl.remote_port.to_string(), window, cx);
                    });
                    view.port_forward_error = None;
                    cx.notify();
                }))
                .child(tpl.label),
        );
    }

    panel_card(theme)
        .p(px(12.0))
        .gap(px(8.0))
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
                .child(soft_tag(theme, "TCP · 支持内网跳板")),
        )
        .child(templates_row)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(92.0))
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
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(field_label(theme, "远端主机 / 局域网 IP"))
                                .when(is_lan_jump, |hdr| {
                                    hdr.child(
                                        div()
                                            .id("pf-reset-localhost")
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .text_color(theme.accent)
                                            .child("切回本机")
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.pf_remote_host_input.update(cx, |s, cx| {
                                                    s.set_value("127.0.0.1".to_owned(), window, cx);
                                                });
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .child(Input::new(&view.pf_remote_host_input)),
                )
                .child(
                    div()
                        .w(px(88.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "远端端口"))
                        .child(Input::new(&view.pf_remote_port_input)),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.subtle)
                .child("远端主机填 127.0.0.1 访问被控端本机服务，也可填远端局域网内其他设备 IP（如 192.168.x.x）作为内网跳板。"),
        )
        .when_some(conflict, |card, advice| {
            let rec = advice.recommended_port;
            card.child(
                div()
                    .id("pf-conflict-advice")
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.warning)
                    .bg(theme.surface_subtle)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.0))
                            .text_color(theme.warning)
                            .child(advice.reason),
                    )
                    .child(
                        Button::new("pf-apply-recommended-port")
                            .xsmall()
                            .label(format!("改用 {rec}"))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.pf_local_port_input.update(cx, |state, cx| {
                                    state.set_value(rec.to_string(), window, cx);
                                });
                                view.port_forward_error = None;
                                cx.notify();
                            })),
                    ),
            )
        })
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
                .disabled(busy)
                .icon(IconName::Plus)
                .label(if busy {
                    "正在建立加密映射隧道…"
                } else {
                    "添加并启动映射"
                })
                .on_click(cx.listener(move |view, _, window, cx| {
                    submit_add_port_forward(view, target_device_id, window, cx);
                })),
        )
        .into_any_element()
}

/// 渲染抽屉输入字段的小号辅助标签。
fn field_label(theme: ThemeTokens, text: &'static str) -> AnyElement {
    div()
        .text_size(px(11.0))
        .text_color(theme.muted)
        .child(text)
        .into_any_element()
}
