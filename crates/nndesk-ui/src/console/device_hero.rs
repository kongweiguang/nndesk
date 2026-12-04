//! 一体化 `270px` Hero 桌面预览卡与紧贴 5 格平衡动作条（`文件传输 | 观看模式 | 终端 | 端口映射 | ⊞`）。
//!
//! 严格维持单层圆角容器与极简无技术噪点视觉；设备活跃远控时展示柔和蓝色状态条、
//! `断开所有远控` 与居中 `已建立远程连接 / 显示远控窗口` 聚焦入口，杜绝重复新建会话。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, BoxShadow, Context, FontWeight, anchored,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    deferred, div, point,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, DeviceId, StreamProfile};

use crate::{
    console::{MainConsoleView, NoticeKind, device_detail::render_more_actions_popover},
    theme::ThemeTokens,
};

/// Hero 底部动作条固定动作枚举，用于测试与审查校验 1:1 对齐 UU 远程的 5 格顺序。
pub const HERO_ACTION_LABELS: [&str; 5] = ["文件传输", "观看模式", "终端", "端口映射", "⊞"];

/// 渲染一体化 Hero 桌面预览卡（含活跃远控状态条与居中聚焦态）及紧贴 5 格平衡动作条。
pub fn render_hero_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let device_name = device.name.clone();
    let connected = active_sessions > 0;
    let has_wol = device.wol.is_some();
    let profile_for_hero = default_profile.clone();
    let profile_for_view = default_profile;
    let preview_interactive = online || connected || has_wol;

    let cta_label = if online {
        "进入桌面"
    } else if has_wol {
        "设备离线 · 发送 WoL 唤醒"
    } else {
        "设备离线 · 未配置 WoL"
    };

    div()
        .relative()
        .flex_shrink_0()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .overflow_hidden()
        .flex()
        .flex_col()
        .when(connected, |card| {
            let status_text = if active_sessions > 1 {
                format!("本机正在控制此电脑（{active_sessions} 个远控窗口）")
            } else {
                "本机正在控制此电脑".to_owned()
            };
            card.child(
                div()
                    .id("device-hero-connected-bar")
                    .w_full()
                    .flex_shrink_0()
                    .px(px(16.0))
                    .py(px(9.0))
                    .rounded_t(px(9.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.accent_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(theme.text_sm)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .child(Icon::new(IconName::MonitorPlay).small())
                            .child(status_text),
                    )
                    .child(
                        Button::new("hero-disconnect-all")
                            .xsmall()
                            .label("断开所有远控")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                cx.stop_propagation();
                                match view.bridge.disconnect_device_sessions(&device_id) {
                                    Ok(()) => {
                                        view.refresh_snapshots(cx);
                                        view.show_notice(
                                            NoticeKind::Info,
                                            "已断开该设备的全部活跃远控会话",
                                            cx,
                                        );
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            })),
                    ),
            )
        })
        .child(
            div()
                .id("device-hero-preview")
                .relative()
                .h(theme.metrics.hero_preview_height)
                .w_full()
                .flex_shrink_0()
                .when(!connected, |preview| preview.rounded_t(px(9.0)))
                .overflow_hidden()
                .bg(if online || connected {
                    theme.hero_canvas_bg
                } else {
                    theme.hero_canvas_offline_bg
                })
                .flex()
                .items_center()
                .justify_center()
                .when(preview_interactive, |preview| {
                    preview.on_click(cx.listener(move |view, _, _, cx| {
                        if view.bridge.active_session_count(&device_id) > 0 {
                            match view.bridge.focus_device_session(&device_id) {
                                Ok(()) => {
                                    view.show_notice(NoticeKind::Info, "已前置显示远控窗口", cx)
                                }
                                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                            }
                        } else if online {
                            view.launch_device_session(
                                device_id,
                                AccessMode::FullControl,
                                profile_for_hero.clone(),
                                None,
                                cx,
                            );
                        } else if has_wol {
                            match view.bridge.wake_device(device_id) {
                                Ok(()) => view.show_notice(
                                    NoticeKind::Success,
                                    "已向离线设备发送 Wake-on-LAN 魔术包",
                                    cx,
                                ),
                                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                            }
                        }
                    }))
                })
                .when(online || connected, |preview| {
                    preview
                        .child(
                            div()
                                .absolute()
                                .w(px(340.0))
                                .h(px(340.0))
                                .rounded_full()
                                .bg(theme.hero_orb_outer)
                                .shadow(vec![BoxShadow {
                                    color: theme.hero_orb_glow,
                                    offset: point(px(0.0), px(0.0)),
                                    blur_radius: px(72.0),
                                    spread_radius: px(12.0),
                                    inset: false,
                                }]),
                        )
                        .child(
                            div()
                                .absolute()
                                .w(px(236.0))
                                .h(px(236.0))
                                .rounded_full()
                                .border_1()
                                .border_color(theme.hero_orb_border)
                                .bg(theme.hero_orb_fill)
                                .shadow(vec![
                                    BoxShadow {
                                        color: theme.hero_orb_glow,
                                        offset: point(px(0.0), px(0.0)),
                                        blur_radius: px(42.0),
                                        spread_radius: px(2.0),
                                        inset: false,
                                    },
                                    BoxShadow {
                                        color: theme.hero_orb_inner,
                                        offset: point(px(0.0), px(0.0)),
                                        blur_radius: px(32.0),
                                        spread_radius: px(0.0),
                                        inset: true,
                                    },
                                ]),
                        )
                        .child(
                            div()
                                .absolute()
                                .w(px(148.0))
                                .h(px(148.0))
                                .rounded_full()
                                .bg(theme.hero_orb_inner),
                        )
                })
                .child(if connected {
                    render_connected_center_cta(device_id, theme, cx)
                } else {
                    div()
                        .px(px(22.0))
                        .py(px(10.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.hero_cta_border)
                        .bg(theme.hero_cta_bg)
                        .shadow_md()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(15.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.primary_foreground)
                        .hover(move |style| {
                            if online {
                                style.bg(theme.accent)
                            } else {
                                style
                            }
                        })
                        .child(cta_label)
                        .when(online, |cta| {
                            cta.child(Icon::new(IconName::ArrowRight).small())
                        })
                        .into_any_element()
                }),
        )
        .child(
            div()
                .id("device-hero-action-bar")
                .w_full()
                .h(theme.metrics.hero_action_height)
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .flex_row()
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-files",
                        icon: IconName::FolderOpen,
                        label: Some("文件传输"),
                        border_right: true,
                        compact_width: false,
                        active: false,
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.open_file_transfer_for(device_id, cx);
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-viewonly",
                        icon: IconName::Eye,
                        label: Some("观看模式"),
                        border_right: true,
                        compact_width: false,
                        active: false,
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.launch_device_session(
                            device_id,
                            AccessMode::ViewOnly,
                            profile_for_view.clone(),
                            None,
                            cx,
                        );
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-terminal",
                        icon: IconName::SquareTerminal,
                        label: Some("终端"),
                        border_right: true,
                        compact_width: false,
                        active: view.terminal_opening_for == Some(device_id),
                        tip: Some("打开远程持久化终端"),
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.open_terminal_for(device_id, cx);
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-port-forward",
                        icon: IconName::Network,
                        label: Some("端口映射"),
                        border_right: true,
                        compact_width: false,
                        active: view.port_forward_drawer_open
                            && view.port_forward_drawer_device_id == Some(device_id),
                        tip: None,
                    },
                    theme,
                    cx.listener(move |view, _, _, cx| {
                        view.open_port_forward_drawer_for(Some(device_id), cx);
                    }),
                ))
                .child(hero_action_cell(
                    HeroActionCellSpec {
                        id: "hero-act-more",
                        icon: IconName::Grid2x2,
                        label: None,
                        border_right: false,
                        compact_width: true,
                        active: view.more_actions_open,
                        tip: Some("更多电源与唤醒操作"),
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.more_actions_open = !view.more_actions_open;
                        view.device_menu_open = false;
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )),
        )
        .when(view.more_actions_open, |card| {
            card.child(
                div()
                    .absolute()
                    .right(px(8.0))
                    .bottom(theme.metrics.hero_action_height)
                    .child(
                        deferred(
                            anchored()
                                .anchor(Anchor::BottomRight)
                                .snap_to_window_with_margin(px(8.0))
                                .child(render_more_actions_popover(
                                    device_id,
                                    device_name,
                                    theme,
                                    cx,
                                )),
                        )
                        .with_priority(1),
                    ),
            )
        })
        .into_any_element()
}

/// 渲染活跃远控连接态的 Hero 居中引导：连接图标 + `已建立远程连接` + 主按钮 `显示远控窗口`。
fn render_connected_center_cta(
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(12.0))
        .child(
            div()
                .w(px(46.0))
                .h(px(46.0))
                .rounded_full()
                .border_1()
                .border_color(theme.hero_cta_border)
                .bg(theme.hero_cta_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.primary_foreground)
                .child(Icon::new(IconName::MonitorPlay).size(px(22.0))),
        )
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.primary_foreground)
                .child("已建立远程连接"),
        )
        .child(
            Button::new("hero-focus-session")
                .primary()
                .label("显示远控窗口")
                .on_click(cx.listener(move |view, _, _, cx| {
                    cx.stop_propagation();
                    match view.bridge.focus_device_session(&device_id) {
                        Ok(()) => view.show_notice(NoticeKind::Info, "已前置显示远控窗口", cx),
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                })),
        )
        .into_any_element()
}

/// Hero 下方紧贴动作条单个等分格的布局与语义描述符。
struct HeroActionCellSpec {
    id: &'static str,
    icon: IconName,
    label: Option<&'static str>,
    border_right: bool,
    compact_width: bool,
    active: bool,
    tip: Option<&'static str>,
}

/// 渲染 Hero 下方紧贴动作条的单个等分格（前 4 格 `flex_1`，第 5 格固定 `52px` 容纳 `⊞`）。
fn hero_action_cell(
    spec: HeroActionCellSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(spec.id)
        .h_full()
        .cursor_pointer()
        .when(spec.compact_width, |cell| cell.w(px(52.0)).flex_shrink_0())
        .when(!spec.compact_width, |cell| cell.flex_1().min_w_0())
        .when(spec.border_right, |cell| {
            cell.border_r_1().border_color(theme.border)
        })
        .when(spec.active, |cell| cell.bg(theme.selected))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .px(px(6.0))
        .text_size(theme.text_sm)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .hover(move |style| style.bg(theme.hover))
        .when_some(spec.tip, |cell, text| {
            cell.tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(text).build(window, cx)
            })
        })
        .on_click(on_click)
        .child(Icon::new(spec.icon).small().text_color(if spec.active {
            theme.accent
        } else {
            theme.muted
        }))
        .when_some(spec.label, |cell, text| {
            cell.child(div().truncate().child(text))
        })
        .into_any_element()
}
