//! 设备详情页主视图：极简状态行、`⋮` 干净三项设备操作菜单与舒展的一体化 Hero 卡。
//!
//! 去除设备头冗余技术徽标与下方快捷场景卡片，让 Hero 预览卡与 4 格动作条成为主视图舒展克制的绝对主角。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, anchored,
    assets::IconName,
    component::{Icon, Sizable as _},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{AccessMode, Device, DeviceId, DeviceStatus, StreamProfile};

use crate::{
    console::{
        MainConsoleView, NoticeKind, device_hero::render_hero_card, modals::ConsoleModal,
        quick_apps::render_quick_apps_section,
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{empty_state, status_pill},
    },
};

pub use crate::console::device_grid::render_device_grid;

/// 渲染单台选中设备的极简详情主内容区（仅含状态行 + 一体化 Hero 预览卡与 4 格动作条）。
pub fn render_device_detail(
    view: &MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let Some(device) = view.devices.iter().find(|item| item.id == device_id) else {
        return div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(theme.metrics.main_padding_x)
            .py(theme.metrics.main_padding_y)
            .child(empty_state(
                theme,
                IconName::Monitor,
                "尚未选择设备",
                Some(SharedString::from(
                    "请在左侧选择一台已配对设备，或前往“开始协助”通过 P2P 票据直连",
                )),
            ))
            .into_any_element();
    };

    let online = device.status == DeviceStatus::Online;
    let active_sessions = view.bridge.active_session_count(&device.id);
    let default_profile = device.default_profile.clone();

    div()
        .id("console-pane-device-detail")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
        .on_click(cx.listener(|view, _, _, cx| {
            if view.device_menu_open || view.more_actions_open {
                view.device_menu_open = false;
                view.more_actions_open = false;
                cx.notify();
            }
        }))
        .child(render_device_header(
            view,
            device,
            online,
            active_sessions,
            theme,
            cx,
        ))
        .child(render_hero_card(
            view,
            device,
            online,
            active_sessions,
            default_profile,
            theme,
            cx,
        ))
        .child(render_quick_apps_section(view, device, theme, cx))
        .into_any_element()
}

/// 渲染设备顶部极简状态行：在线/离线状态胶囊 + 设备名 + `⋮` 上下文菜单触发器，右侧彻底留白保持呼吸感。
fn render_device_header(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let device_name = device.name.clone();
    let menu_device_name = device_name.clone();

    div()
        .relative()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(status_pill(
                    theme,
                    online,
                    if online { "在线" } else { "离线" },
                ))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(device_name),
                )
                .child(
                    div()
                        .relative()
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("device-more-menu-trigger")
                                .w(px(30.0))
                                .h(px(30.0))
                                .rounded(theme.radius_ctrl)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(theme.muted)
                                .when(view.device_menu_open, |btn| btn.bg(theme.hover))
                                .hover(move |style| {
                                    style.bg(theme.hover).text_color(theme.foreground)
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
                        .when(view.device_menu_open, |anchor_host| {
                            anchor_host.child(
                                div().absolute().top_full().left_0().child(
                                    deferred(
                                        anchored()
                                            .anchor(Anchor::TopLeft)
                                            .snap_to_window_with_margin(px(8.0))
                                            .child(render_device_context_menu(
                                                device_id,
                                                menu_device_name,
                                                active_sessions,
                                                theme,
                                                cx,
                                            )),
                                    )
                                    .with_priority(1),
                                ),
                            )
                        }),
                ),
        )
        .into_any_element()
}

/// 渲染紧贴设备标题旁 `⋮` 按钮的干净三项弹出菜单（经 `deferred + anchored` 置于最顶层）：`刷新` / `重命名` / `删除设备`。
fn render_device_context_menu(
    device_id: DeviceId,
    device_name: String,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let delete_disabled = active_sessions > 0;
    let rename_name = device_name.clone();

    div()
        .id("device-context-menu-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(176.0))
                .child(
                    menu_item_row(
                        "dev-menu-refresh",
                        theme,
                        IconName::RefreshCw,
                        "刷新",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.device_menu_open = false;
                        view.refresh_snapshots(cx);
                        view.show_notice(NoticeKind::Info, "已刷新设备与局域网列表", cx);
                    })),
                )
                .child(
                    menu_item_row(
                        "dev-menu-rename",
                        theme,
                        IconName::Pencil,
                        "重命名",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.device_menu_open = false;
                        view.open_rename_modal(device_id, &rename_name, window, cx);
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "dev-menu-remove",
                        theme,
                        IconName::Trash,
                        if delete_disabled {
                            "删除设备（远控中）"
                        } else {
                            "删除设备"
                        },
                        None,
                        false,
                        !delete_disabled,
                    )
                    .when(delete_disabled, |row| row.opacity(0.45))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.device_menu_open = false;
                        if delete_disabled {
                            view.show_notice(
                                NoticeKind::Info,
                                "该设备正在远控中，请先断开远控后再删除",
                                cx,
                            );
                        } else {
                            view.active_modal = Some(ConsoleModal::ConfirmDeleteDevice {
                                device_id,
                                device_name: device_name.clone(),
                            });
                            window.focus(&view.focus_handle, cx);
                            cx.notify();
                        }
                    })),
                ),
        )
        .into_any_element()
}

/// 渲染 Hero 第 4 格 `⊞ 更多` 实用设备操作菜单；重启/关机危险操作必经二次确认浮层后才执行。
pub(crate) fn render_more_actions_popover(
    device_id: DeviceId,
    device_name: String,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let restart_name = device_name.clone();

    div()
        .id("hero-more-menu-popover")
        .occlude()
        .pb(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(216.0))
                .child(
                    menu_item_row(
                        "hero-more-files",
                        theme,
                        IconName::FolderOpen,
                        "文件传输",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        view.open_file_transfer_for(device_id, cx);
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-viewonly",
                        theme,
                        IconName::Eye,
                        "观看模式",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        view.launch_device_session(
                            device_id,
                            AccessMode::ViewOnly,
                            default_profile.clone(),
                            None,
                            cx,
                        );
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-port",
                        theme,
                        IconName::Network,
                        "端口映射",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        view.open_port_forward_drawer_for(Some(device_id), cx);
                    })),
                )
                .child(popup_divider(theme))
                .child(
                    menu_item_row(
                        "hero-more-wol",
                        theme,
                        IconName::Wifi,
                        "远程开机 (WoL)",
                        None,
                        false,
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.more_actions_open = false;
                        match view.bridge.wake_device(device_id) {
                            Ok(()) => {
                                view.show_notice(NoticeKind::Success, "已发送局域网唤醒魔术包", cx)
                            }
                            Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                        }
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-restart",
                        theme,
                        IconName::RotateCw,
                        "重启远端设备…",
                        None,
                        false,
                        true,
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.more_actions_open = false;
                        view.active_modal = Some(ConsoleModal::ConfirmPowerAction {
                            device_id,
                            device_name: restart_name.clone(),
                            action: RemotePowerAction::Restart,
                        });
                        window.focus(&view.focus_handle, cx);
                        cx.notify();
                    })),
                )
                .child(
                    menu_item_row(
                        "hero-more-shutdown",
                        theme,
                        IconName::Power,
                        "关闭远端设备…",
                        None,
                        false,
                        true,
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.more_actions_open = false;
                        view.active_modal = Some(ConsoleModal::ConfirmPowerAction {
                            device_id,
                            device_name: device_name.clone(),
                            action: RemotePowerAction::Shutdown,
                        });
                        window.focus(&view.focus_handle, cx);
                        cx.notify();
                    })),
                ),
        )
        .into_any_element()
}
