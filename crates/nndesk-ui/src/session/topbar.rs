//! 远程桌面会话窗口 `36px` 超薄多 Tab 顶栏：2B 品牌小标、设备名、「安全状态」盾牌快捷入口、
//! 舒展浏览器式显示器 Tab + `+` 新增/切换按钮、三格信号格、计时器、远端声音开关、`控制中心`与原生窗口控制。
//!
//! 所有顶栏可点击元素均在 `MouseDown` 阶段截断冒泡，彻底防止 Windows `HTTOP`/`HTCAPTION` 或画布外释放吞掉点击；
//! 盾牌安全卡片与 `+` 显示器选择器均经 `deferred + anchored` 紧贴触发按钮定位，展开时自动关闭按钮 Tooltip 防遮挡。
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
use nndesk_application::DisplayDescriptor;
use nndesk_domain::{AccessMode, TransportPathKind};

use crate::{
    session::{RemoteSessionView, input_bridge::current_local_os},
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, native_window_controls, session_topbar_budget, soft_tag,
            titlebar_separator, visible_window_control_count,
        },
    },
};

pub use crate::session::topbar_popovers::{
    render_display_picker_popover, render_mic_toggle_button, render_security_popover,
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
    let displays = effective_display_tabs(&view.snapshot.displays);
    let active_display_id = view.snapshot.active_display_id.unwrap_or(0);
    let elapsed_text = view.formatted_elapsed();
    let net_tooltip = SharedString::from(network_tooltip(&view.snapshot.telemetry));
    let signal_level = compute_signal_bars(&view.snapshot.telemetry);
    let signal_color = match view.snapshot.telemetry.path_kind {
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => theme.success_dot,
        TransportPathKind::Relay => theme.warning,
        TransportPathKind::Connecting => theme.subtle,
    };
    let audio_enabled = view.snapshot.profile.audio_enabled;
    let audio_cap =
        view.feature_capability(crate::session::capabilities::SessionFeature::SystemAudio);
    let mic_enabled = view.control_ack.mic_passthrough_enabled;
    let mic_pending = view.control_ack.pending_mic_passthrough.is_some();
    let mic_cap =
        view.feature_capability(crate::session::capabilities::SessionFeature::MicPassthrough);
    let cc_open = view.control_center.open;
    let picker_open = view.display_picker_open;
    let security_open = view.security_popover_open;
    let security_protected = view.control_ack.privacy_screen_enabled || view.lock_on_disconnect;
    let view_only = view.snapshot.access_mode == AccessMode::ViewOnly;

    let mut tabs_row = div()
        .flex()
        .items_end()
        .h_full()
        .min_w_0()
        .flex_shrink(1.0)
        .gap(px(4.0))
        .pt(px(5.0));

    for display in displays {
        let is_active = display.id == active_display_id;
        let display_id = display.id;
        let label = display_tab_label(&display);
        let tip = SharedString::from(format!(
            "{}（{}×{} @ {}Hz）",
            display.name, display.width, display.height, display.refresh_hz
        ));
        let stable_id = SharedString::from(format!("session-display-tab-{display_id}"));
        let tab_icon = if display.is_virtual {
            IconName::MonitorPlay
        } else {
            IconName::Monitor
        };

        let is_virtual = display.is_virtual;
        let close_btn_id = SharedString::from(format!("session-display-tab-close-{display_id}"));

        tabs_row = tabs_row.child(
            div()
                .id(stable_id)
                .min_w(px(64.0))
                .h(px(30.0))
                .px(px(10.0))
                .rounded_t(px(7.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(theme.text_xs)
                .when(is_active, |tab| {
                    tab.border_1()
                        .border_b_0()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .text_color(theme.foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!is_active, |tab| {
                    tab.text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.display_picker_open = false;
                    view.select_display(display_id, cx);
                }))
                .child(div().flex_shrink_0().child(
                    Icon::new(tab_icon).size(px(13.0)).text_color(if is_active {
                        theme.accent
                    } else {
                        theme.muted
                    }),
                ))
                .child(div().min_w_0().truncate().child(label))
                .when(is_virtual, |tab| {
                    tab.child(
                        div()
                            .id(close_btn_id)
                            .ml(px(2.0))
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex_shrink_0()
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_color(theme.muted)
                            .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                            .tooltip(|window, cx| Tooltip::new("关闭虚拟屏").build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.display_picker_open = false;
                                view.restore_physical_displays(window, cx);
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::X).size(px(11.0))),
                    )
                }),
        );
    }

    tabs_row = tabs_row.child(
        div()
            .relative()
            .mb(px(2.0))
            .flex_shrink_0()
            .child(
                div()
                    .id("session-display-add-trigger")
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(theme.radius_ctrl)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(if picker_open {
                        theme.accent
                    } else {
                        theme.muted
                    })
                    .when(picker_open, |btn| btn.bg(theme.selected))
                    .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                    .when(!picker_open, |btn| {
                        btn.tooltip(|window, cx| {
                            Tooltip::new("切换显示器或启用超级屏").build(window, cx)
                        })
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.display_picker_open = !view.display_picker_open;
                        if view.display_picker_open {
                            view.security_popover_open = false;
                            view.close_control_center(cx);
                            view.sync_os_input_hooks(window);
                        } else {
                            window.focus(&view.focus_handle, cx);
                            view.sync_os_input_hooks(window);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }))
                    .child(Icon::new(IconName::Plus).size(px(14.0))),
            )
            .when(picker_open, |anchor_host| {
                anchor_host.child(
                    div().absolute().top_full().left_0().child(
                        deferred(
                            anchored()
                                .anchor(Anchor::TopLeft)
                                .snap_to_window_with_margin(px(8.0))
                                .child(render_display_picker_popover(view, theme, cx)),
                        )
                        .with_priority(1),
                    ),
                )
            }),
    );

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
                        .mr(px(4.0))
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
                                    view.security_popover_open = !view.security_popover_open;
                                    if view.security_popover_open {
                                        view.display_picker_open = false;
                                        view.close_control_center(cx);
                                        view.sync_os_input_hooks(window);
                                    } else {
                                        window.focus(&view.focus_handle, cx);
                                        view.sync_os_input_hooks(window);
                                        cx.notify();
                                    }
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
                                    .with_priority(1),
                                ),
                            )
                        }),
                )
                .child(tabs_row)
                .child(
                    div()
                        .id("session-net-indicator")
                        .ml(px(8.0))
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
                .child({
                    let audio_supported = audio_cap.enabled;
                    let audio_tip = SharedString::from(if !audio_supported {
                        audio_cap
                            .disabled_reason
                            .clone()
                            .unwrap_or_else(|| "被控端暂不支持系统音频采集".to_owned())
                    } else if audio_enabled {
                        "远端声音（已开启）".to_owned()
                    } else {
                        "远端声音（已静音）".to_owned()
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
                        .when(audio_supported, |btn| {
                            btn.hover(move |style| {
                                style.bg(theme.hover).text_color(theme.foreground)
                            })
                        })
                        .tooltip(move |window, cx| {
                            Tooltip::new(audio_tip.clone()).build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(audio_supported, |btn| {
                            btn.on_click(cx.listener(|view, _, _, cx| {
                                view.toggle_remote_audio(cx);
                                cx.stop_propagation();
                            }))
                        })
                        .child(
                            Icon::new(if audio_supported && audio_enabled {
                                IconName::Volume2
                            } else {
                                IconName::VolumeX
                            })
                            .size(px(15.0)),
                        )
                })
                .child(render_mic_toggle_button(
                    mic_cap.enabled,
                    mic_enabled,
                    mic_pending,
                    mic_cap.disabled_reason,
                    theme,
                    cx,
                ))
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
        TransportPathKind::DirectLan => "Iroh P2P Direct (LAN)",
        TransportPathKind::DirectWan => "Iroh P2P Direct (WAN)",
        TransportPathKind::Relay => "Iroh Relay (端到端加密中继)",
        TransportPathKind::Connecting => "正在建立传输路径",
    };
    format!(
        "传输路径：{path} · RTT {} ms · 丢包 {:.1}%",
        telemetry.rtt_ms, telemetry.packet_loss_pct
    )
}

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor {
        id: 0,
        name: "显示屏 1".to_owned(),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
    }]
}

/// 格式化顶栏显示器标签：虚拟屏显示`超级屏`，Win32 内核路径 `\\.\DISPLAY<N>` 转为友好标签 `显示屏 <N>`。
///
/// 原始系统设备名与分辨率刷新率继续保留在悬停 Tooltip 中供排障查看。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        return "超级屏".to_owned();
    }
    let trimmed = display.name.trim();
    if trimmed.is_empty() {
        return format!("显示屏 {}", display.id.saturating_add(1));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix(r"\\.\display")
        .or_else(|| lower.strip_prefix(r"\\?\display"))
    {
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return format!("显示屏 {digits}");
        }
        return format!("显示屏 {}", display.id.saturating_add(1));
    }
    trimmed.to_owned()
}
