//! 远程桌面会话窗口 `36px` 超薄多 Tab 顶栏：2B 品牌小标、设备名、「安全状态」盾牌快捷入口、
//! 显示器型号页签 + `[+]` 新建虚拟屏、三格信号格 + 计时器 + `🔗 N` 活跃端口映射胶囊角标、
//! 以及右侧严格按序排列的 `[🎙 麦克风快捷开关]`、`[🔊 本地静音快捷开关]`、`[控制中心]` 与窗口控制。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, Window, WindowControlArea,
    anchored,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, TransportPathKind};

use crate::{
    session::{
        DEFERRED_PRIORITY_TOPBAR_POPOVER, RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        input_bridge::current_local_os,
        topbar_tabs::render_display_tabs_cluster,
    },
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, native_window_controls, session_topbar_budget, soft_tag,
            titlebar_separator, visible_window_control_count,
        },
    },
};

pub use crate::session::{
    topbar_popovers::{
        render_display_picker_popover, render_mic_toggle_button, render_security_popover,
    },
    topbar_tabs::{display_tab_label, effective_display_tabs, format_display_tab_title},
};

/// 渲染 `36px` 超薄远程会话顶栏，让 95% 以上窗口面积留给远端画面。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let height = theme.metrics.session_topbar_height;
    let budget = session_topbar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );
    let elapsed_text = view.formatted_elapsed();
    let net_tooltip = SharedString::from(network_tooltip(&view.snapshot.telemetry));
    let signal_level = compute_signal_bars(&view.snapshot.telemetry);
    let signal_color = match view.snapshot.telemetry.path_kind {
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => theme.success_dot,
        TransportPathKind::Relay => theme.warning,
        TransportPathKind::Connecting => theme.subtle,
    };
    let active_pf_count = view.bridge.active_port_forward_count();
    let audio_enabled = view.snapshot.profile.audio_enabled && view.audio_volume > 0.0;
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let mic_enabled = view.control_ack.mic_passthrough_enabled;
    let mic_pending = view.control_ack.pending_mic_passthrough.is_some();
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let cc_open = view.control_center.open;
    let security_open = view.security_popover_open;
    let security_protected = view.control_ack.privacy_screen_enabled || view.lock_on_disconnect;
    let view_only = view.snapshot.access_mode == AccessMode::ViewOnly;

    div()
        .id("session-topbar")
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.sidebar)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .h_full()
                .gap(px(6.0))
                .child(brand_mark(20.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .max_w(px(120.0))
                        .child(view.device_name.clone()),
                )
                .child(
                    div()
                        .relative()
                        .mr(px(2.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("session-security-status-trigger")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(theme.radius_ctrl)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(if security_protected {
                                    theme.success
                                } else {
                                    theme.warning
                                })
                                .when(security_open, |btn| btn.bg(theme.selected))
                                .hover(move |style| style.bg(theme.hover))
                                .when(!security_open, |btn| {
                                    btn.tooltip(|window, cx| {
                                        Tooltip::new("安全状态").build(window, cx)
                                    })
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.toggle_security_popover(window, cx);
                                    cx.stop_propagation();
                                }))
                                .child(Icon::new(IconName::Shield).size(px(14.0))),
                        )
                        .when(security_open, |anchor_host| {
                            anchor_host.child(
                                div().absolute().top_full().left_0().child(
                                    deferred(
                                        anchored()
                                            .anchor(Anchor::TopLeft)
                                            .snap_to_window_with_margin(px(8.0))
                                            .child(render_security_popover(view, theme, cx)),
                                    )
                                    .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                                ),
                            )
                        }),
                )
                .child(render_display_tabs_cluster(view, theme, cx))
                .child(
                    div()
                        .id("session-net-indicator")
                        .ml(px(6.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .tooltip(move |window, cx| {
                            Tooltip::new(net_tooltip.clone()).build(window, cx)
                        })
                        .child(render_signal_bars(signal_level, signal_color, theme))
                        .child(elapsed_text),
                )
                .when(active_pf_count > 0, |left| {
                    let pf_tip = SharedString::from(format!(
                        "当前有 {active_pf_count} 条活跃端口映射隧道（点击管理）"
                    ));
                    left.child(
                        div()
                            .id("session-topbar-pf-badge")
                            .h(px(20.0))
                            .px(px(7.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .cursor_pointer()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .hover(move |s| s.bg(theme.selected))
                            .tooltip(move |window, cx| {
                                Tooltip::new(pf_tip.clone()).build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|view, _, _, cx| {
                                match view.bridge.open_port_forward() {
                                    Ok(()) => view.show_banner_note("已打开端口映射面板", cx),
                                    Err(err) => view.show_error_banner(err, cx),
                                }
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::Link).size(px(11.0)))
                            .child(format!("{active_pf_count}")),
                    )
                })
                .when(view_only, |left| left.child(soft_tag(theme, "观看模式")))
                .child(
                    div()
                        .id("session-topbar-drag-space")
                        .flex_1()
                        .min_w(px(16.0))
                        .h_full()
                        .window_control_area(WindowControlArea::Drag),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(4.0))
                // 1. 🎙 麦克风快捷开关
                .child(render_mic_toggle_button(
                    mic_cap.enabled,
                    mic_enabled,
                    mic_pending,
                    mic_cap.disabled_reason,
                    theme,
                    cx,
                ))
                // 2. 🔊 本地静音快捷开关
                .child({
                    let audio_supported = audio_cap.enabled;
                    let disabled_reason = audio_cap
                        .disabled_reason
                        .unwrap_or_else(|| "被控端暂不支持系统音频采集".to_owned());
                    let audio_tip = SharedString::from(if !audio_supported {
                        disabled_reason.clone()
                    } else if audio_enabled {
                        "本地播放声音（点击静音）".to_owned()
                    } else {
                        "本地已静音（点击开启声音）".to_owned()
                    });
                    div()
                        .id("session-audio-toggle")
                        .w(px(30.0))
                        .h(px(26.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(audio_supported, |btn| btn.cursor_pointer())
                        .when(!audio_supported, |btn| {
                            btn.opacity(0.45).cursor_not_allowed()
                        })
                        .text_color(if audio_supported && audio_enabled {
                            theme.accent
                        } else {
                            theme.muted
                        })
                        .when(audio_supported && audio_enabled, |btn| {
                            btn.bg(theme.accent_soft)
                        })
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(move |window, cx| {
                            Tooltip::new(audio_tip.clone()).build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            if audio_supported {
                                view.toggle_audio_mute_quick(Some(window), cx);
                            } else {
                                view.show_banner_with_tone(
                                    BannerTone::Info,
                                    disabled_reason.clone(),
                                    cx,
                                );
                            }
                            cx.stop_propagation();
                        }))
                        .child(
                            Icon::new(if audio_supported && audio_enabled {
                                IconName::Volume2
                            } else {
                                IconName::VolumeX
                            })
                            .size(px(15.0)),
                        )
                })
                // 3. 控制中心按钮
                .child(
                    div()
                        .id("session-control-center-trigger")
                        .h(px(26.0))
                        .px(px(10.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if cc_open {
                            theme.border
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .bg(if cc_open {
                            theme.hover
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .hover(move |style| style.bg(theme.hover).border_color(theme.border))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_control_center(Some(window), cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::SlidersHorizontal).size(px(14.0)))
                        .child("控制中心"),
                )
                // 4. 窗口控制按钮
                .when(budget.show_right_window_controls, |right| {
                    right
                        .child(titlebar_separator(theme))
                        .child(native_window_controls(
                            "session-win-ctrl",
                            height,
                            window,
                            theme,
                        ))
                }),
        )
        .into_any_element()
}

/// 渲染三格信号强度条，低于当前质量等级的格以弱灰显式呈现，禁止恒满格假象。
fn render_signal_bars(level: u8, active_color: gpui_kit::Hsla, theme: ThemeTokens) -> AnyElement {
    let inactive = theme.border_strong;
    div()
        .flex()
        .items_end()
        .gap(px(2.0))
        .h(px(11.0))
        .child(
            div()
                .w(px(2.5))
                .h(px(4.0))
                .rounded(px(1.0))
                .bg(if level >= 1 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(7.0))
                .rounded(px(1.0))
                .bg(if level >= 2 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(10.0))
                .rounded(px(1.0))
                .bg(if level >= 3 { active_color } else { inactive }),
        )
        .into_any_element()
}

/// 按真实延迟、丢包与直连/中继状态计算 1..=3 格信号强度。
fn compute_signal_bars(telemetry: &nndesk_domain::TelemetrySnapshot) -> u8 {
    if telemetry.path_kind == TransportPathKind::Connecting {
        return 0;
    }
    if telemetry.packet_loss_pct >= 3.0 || telemetry.rtt_ms >= 120 {
        1
    } else if telemetry.path_kind == TransportPathKind::Relay
        || telemetry.packet_loss_pct >= 0.5
        || telemetry.rtt_ms >= 45
    {
        2
    } else {
        3
    }
}

/// 构造信号格悬停提示文本，如实反映传输路径、RTT 与丢包率。
fn network_tooltip(telemetry: &nndesk_domain::TelemetrySnapshot) -> String {
    let path = match telemetry.path_kind {
        TransportPathKind::DirectLan => "UDP P2P Direct (LAN)",
        TransportPathKind::DirectWan => "UDP P2P Direct (WAN)",
        TransportPathKind::Relay => "Relay (端到端加密中继)",
        TransportPathKind::Connecting => "正在建立传输路径",
    };
    format!(
        "传输路径：{path} · RTT {} ms · 丢包 {:.1}%",
        telemetry.rtt_ms, telemetry.packet_loss_pct
    )
}
