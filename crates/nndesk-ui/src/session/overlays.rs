//! 远程桌面会话生命周期覆盖层：多阶段连接卡片、断线重连顶缘条、失败态、危险电源二次确认与 UAC 安全桌面提示。
//!
//! 全部全屏覆盖层均挂载 `.occlude()` 与 `MouseDown`/`Click` 冒泡截断，杜绝任何底层画布穿透误触；
//! 危险电源确认弹窗不因误点背景遮罩关闭，提供明确的右上角关闭按钮与「取消 / 确认」操作区。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::SessionPhase;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 根据当前会话阶段与首帧到达态渲染连接中、等待首帧、断线重连或失败恢复覆盖层。
///
/// 彻底杜绝 `Streaming` 无首帧或 `Closed` 携带异常原因时留下无解释纯黑画布。
pub fn render_phase_overlay(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Option<AnyElement> {
    match view.snapshot.phase {
        SessionPhase::ResolvingPeer
        | SessionPhase::ConnectingTransport
        | SessionPhase::Authenticating
        | SessionPhase::NegotiatingStream => Some(render_connecting_card(view, theme, cx)),
        SessionPhase::Streaming if view.frame_store.current_image().is_none() => {
            Some(render_waiting_first_frame_card(view, theme))
        }
        SessionPhase::Failed => Some(render_failed_card(view, "连接失败", theme, cx)),
        SessionPhase::Closed if view.snapshot.last_error.is_some() => {
            Some(render_failed_card(view, "会话已中断", theme, cx))
        }
        _ => None,
    }
}

/// 渲染已建立加密连接但尚未收到首帧解码画面时的轻量过渡提示，首帧到达立即自动消失。
fn render_waiting_first_frame_card(view: &RemoteSessionView, theme: ThemeTokens) -> AnyElement {
    div()
        .id("session-waiting-first-frame-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .px(px(20.0))
                .py(px(14.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_md()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("已建立加密连接，正在等待远端首帧画面…"),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(format!(
                            "目标主机：{} · 首帧到达后将自动呈现",
                            view.device_name
                        )),
                ),
        )
        .into_any_element()
}

/// 渲染被控端进入 UAC 安全桌面且未以系统服务运行时的顶缘轻量引导提示胶囊（由父级堆栈统一定位避免重叠）。
pub fn render_uac_warning_bar(theme: ThemeTokens) -> AnyElement {
    div()
        .id("session-uac-warning-bar")
        .occlude()
        .px(px(14.0))
        .py(px(6.0))
        .rounded_full()
        .border_1()
        .border_color(theme.warning)
        .bg(theme.popup_surface)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            Icon::new(IconName::Shield)
                .size(px(14.0))
                .text_color(theme.warning),
        )
        .child("远端处于安全桌面 (UAC)，需安装并启用系统服务以继续控制")
        .into_any_element()
}

/// 渲染会话窗口内危险电源操作（重启/关机）二次确认弹层，确认后才向远端下发真实指令。
///
/// 严禁点击背景遮罩误关闭弹窗，提供右上角 `X` 关闭按钮、`Escape` 键及明确「取消 / 确认」按钮。
pub fn render_power_confirm_overlay(
    view: &RemoteSessionView,
    action: RemotePowerAction,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let device_name = view.device_name.clone();
    let (title, body, confirm_label, sent_msg) = match action {
        RemotePowerAction::Restart => (
            "确认重启远端设备",
            format!(
                "即将向「{device_name}」下发系统重启指令，远端未保存的工作可能会丢失并暂时断开本次远控。"
            ),
            "确认重启",
            "已向远端发送重启指令，等待被控端确认…",
        ),
        RemotePowerAction::Shutdown => (
            "确认关闭远端设备",
            format!(
                "即将向「{device_name}」下发关机指令，关机后需物理开机或通过局域网唤醒 (WoL) 重新连接。"
            ),
            "确认关机",
            "已向远端发送关机指令，等待被控端确认…",
        ),
        RemotePowerAction::LockScreen => (
            "确认锁定远端屏幕",
            format!("即将锁定「{device_name}」的操作系统桌面。"),
            "确认锁屏",
            "已向远端发送锁屏指令，等待被控端确认…",
        ),
        RemotePowerAction::SignOut => (
            "确认注销远端会话",
            format!("即将注销「{device_name}」当前操作系统登录会话，未保存的应用数据可能丢失。"),
            "确认注销",
            "已向远端发送注销指令，等待被控端确认…",
        ),
        RemotePowerAction::SendCtrlAltDel => (
            "确认发送 Ctrl+Alt+Del",
            format!("即将向「{device_name}」发送安全组合键 Ctrl+Alt+Del。"),
            "确认发送",
            "已发送 Ctrl+Alt+Del 安全组合键，等待被控端确认…",
        ),
    };

    div()
        .id("session-power-confirm-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id("session-power-confirm-card")
                .occlude()
                .w(px(388.0))
                .p(px(18.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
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
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .small()
                                        .text_color(theme.danger),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_heading)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title),
                                ),
                        )
                        .child(
                            div()
                                .id("session-power-close-btn")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(theme.radius_ctrl)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(theme.muted)
                                .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                                .tooltip(|window, cx| Tooltip::new("关闭").build(window, cx))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.sync_local_cursor_visibility();
                                    window.focus(&view.focus_handle, cx);
                                    view.sync_os_input_hooks(window);
                                    cx.notify();
                                    cx.stop_propagation();
                                }))
                                .child(Icon::new(IconName::X).size(px(14.0))),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(body),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-power-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.sync_local_cursor_visibility();
                                    window.focus(&view.focus_handle, cx);
                                    view.sync_os_input_hooks(window);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("session-power-confirm")
                                .danger()
                                .small()
                                .label(confirm_label)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.execute_confirmed_power_action(
                                        action, sent_msg, window, cx,
                                    );
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染多阶段建链居中轻卡片（寻址 → P2P 打洞 → 鉴权 → 协商画面），附带真实取消入口。
fn render_connecting_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let stage_text = match view.snapshot.phase {
        SessionPhase::ResolvingPeer => "正在解析对端节点地址…",
        SessionPhase::ConnectingTransport => "正在执行 P2P 打洞直连（失败自动回退加密中继）…",
        SessionPhase::Authenticating => "正在校验身份凭据与访问权限…",
        SessionPhase::NegotiatingStream => "正在协商显示器拓扑与硬件编解码参数…",
        _ => "",
    };

    div()
        .id("session-connecting-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w(px(360.0))
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("正在连接 {}", view.device_name)),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(stage_text),
                )
                .child(
                    div().flex().justify_end().pt(px(4.0)).child(
                        Button::new("session-connect-cancel")
                            .small()
                            .label("取消")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.disconnect_session("用户取消连接", cx);
                            })),
                    ),
                ),
        )
        .into_any_element()
}

/// 渲染断线重连中顶缘非破坏胶囊（由父级顶缘垂直容器统一定位，不与 UAC 提示或全屏悬浮栏重叠）。
pub fn render_reconnecting_bar(
    attempt: u32,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .id("session-reconnecting-bar")
        .occlude()
        .px(px(14.0))
        .py(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(theme.warning)
        .bg(theme.popup_surface)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(format!(
            "连接中断，正在第 {attempt} 次重连（已保留最后一帧）"
        ))
        .child(
            Button::new("session-reconnect-now")
                .xsmall()
                .label("立即重试")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.trigger_reconnect_from_overlay(cx);
                })),
        )
        .child(
            Button::new("session-reconnect-exit")
                .xsmall()
                .ghost()
                .label("退出")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.disconnect_session("用户在重连期间退出", cx);
                })),
        )
        .into_any_element()
}

/// 渲染认证失败、远端拒绝接入或异常关闭后的明确中文错误与重试/退出卡片（限高防小窗按钮裁切）。
fn render_failed_card(
    view: &RemoteSessionView,
    title: &'static str,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let reason = view
        .snapshot
        .last_error
        .clone()
        .unwrap_or_else(|| "远端拒绝接入或认证失败，请检查 PIN/密码后重试".to_owned());
    let is_auth_error = reason.contains("鉴权")
        || reason.contains("PIN")
        || reason.contains("密码")
        || reason.contains("验证码");
    let retrying = view.reconnect_in_flight;

    div()
        .id("session-failed-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w(px(380.0))
                .max_w_full()
                .max_h(px(300.0))
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.danger)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).small())
                        .child(title),
                )
                .child(
                    div()
                        .id("session-failed-reason-scroll")
                        .max_h(px(120.0))
                        .overflow_y_scroll()
                        .text_size(theme.text_sm)
                        .text_color(theme.foreground)
                        .child(reason),
                )
                .when(is_auth_error, |card| {
                    card.child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child("提示：如需更换临时验证码或无人值守密码，请点击退出后在主控台重新发起连接。"),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-failed-close")
                                .small()
                                .label("退出")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.disconnect_session("关闭失败会话", cx);
                                })),
                        )
                        .child(
                            Button::new("session-failed-retry")
                                .primary()
                                .small()
                                .disabled(retrying)
                                .label(if retrying {
                                    "正在重试…"
                                } else {
                                    "重试连接"
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.trigger_reconnect_from_overlay(cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}
