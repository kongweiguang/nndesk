//! 主控制台 `228px` 极简左侧导航栏：纯粹聚焦`我的设备`与`远程协助`（设置已上移至顶栏右侧）。
//!
//! 去除设备行多余 `LAN`/`P2P` 文字杂标；仅当设备处于活跃远控中时于行尾展示精致的会话数小角标 `[N]`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{Icon, Sizable as _},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceStatus};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    theme::{
        ThemeTokens,
        ui_surface::{os_badge, status_dot},
    },
};

/// 渲染 `228px` 极简左侧导航栏，无底部设置栏，聚焦设备与远程协助两大分组。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let my_devices_expanded = view.my_devices_expanded;
    let assist_expanded = view.assist_group_expanded;

    let mut device_group = div().flex().flex_col().mb(px(16.0)).child(group_header(
        "sidebar-group-devices",
        IconName::Monitor,
        "我的设备",
        my_devices_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.my_devices_expanded = !view.my_devices_expanded;
            cx.notify();
        }),
    ));

    if my_devices_expanded {
        for device in &view.devices {
            let selected = view.active_nav == ConsoleNav::Device(device.id);
            let active_sessions = view.bridge.active_session_count(&device.id);
            device_group = device_group.child(device_nav_item(
                device,
                selected,
                active_sessions,
                theme,
                cx,
            ));
        }
        device_group = device_group.child(static_nav_item(
            "sidebar-nav-all-devices",
            IconName::LayoutGrid,
            "全部设备",
            view.active_nav == ConsoleNav::AllDevices,
            theme,
            cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::AllDevices, cx)),
        ));
    }

    let mut assist_group = div().flex().flex_col().mb(px(16.0)).child(group_header(
        "sidebar-group-assist",
        IconName::Users,
        "远程协助",
        assist_expanded,
        theme,
        cx.listener(|view, _, _, cx| {
            view.assist_group_expanded = !view.assist_group_expanded;
            cx.notify();
        }),
    ));

    if assist_expanded {
        assist_group = assist_group
            .child(static_nav_item(
                "sidebar-nav-quick-assist",
                IconName::Link2,
                "开始协助",
                view.active_nav == ConsoleNav::QuickAssist,
                theme,
                cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::QuickAssist, cx)),
            ))
            .child(static_nav_item(
                "sidebar-nav-favorites",
                IconName::Star,
                "收藏设备",
                view.active_nav == ConsoleNav::Favorites,
                theme,
                cx.listener(|view, _, _, cx| view.select_nav(ConsoleNav::Favorites, cx)),
            ));
    }

    div()
        .id("console-sidebar")
        .w(theme.metrics.sidebar_width)
        .h_full()
        .flex_shrink_0()
        .bg(theme.sidebar)
        .border_r_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .child(
            div()
                .id("console-sidebar-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(10.0))
                .py(px(12.0))
                .child(device_group)
                .child(assist_group),
        )
        .into_any_element()
}

/// 渲染侧栏可折叠分组标题行。
fn group_header(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    expanded: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(8.0))
        .pt(px(4.0))
        .pb(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted)
        .on_click(on_click)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(Icon::new(icon).size(theme.metrics.icon_size_sm))
                .child(title),
        )
        .child(
            Icon::new(if expanded {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            })
            .size(px(12.0)),
        )
        .into_any_element()
}

/// 渲染单台设备侧栏导航项：在线/离线点、原创几何 OS 图标、设备名、左侧 3px 强调条，以及仅在远控活跃时出现的连接角标。
fn device_nav_item(
    device: &Device,
    selected: bool,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let online = device.status == DeviceStatus::Online;
    let label = SharedString::from(device.name.clone());
    let stable_id = SharedString::from(format!("sidebar-device-{}", device.id));

    div()
        .id(stable_id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .mb(px(2.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .text_color(if online {
            theme.foreground
        } else {
            theme.subtle
        })
        .when(selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .on_click(cx.listener(move |view, _, _, cx| {
            view.select_nav(ConsoleNav::Device(device_id), cx);
        }))
        .child(status_dot(theme, online))
        .child(os_badge(theme, device.os, online))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when(active_sessions > 0, |item| {
            item.child(
                div()
                    .min_w(px(18.0))
                    .h(px(18.0))
                    .px(px(5.0))
                    .flex_shrink_0()
                    .rounded(px(5.0))
                    .bg(theme.accent_soft)
                    .text_color(theme.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(active_sessions.to_string()),
            )
        })
        .into_any_element()
}

/// 渲染固定功能导航项（如`全部设备`、`开始协助`、`收藏设备`）。
fn static_nav_item(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .relative()
        .h(theme.metrics.nav_item_height)
        .mb(px(2.0))
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .gap(px(9.0))
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
        .when(selected, |item| {
            item.bg(theme.selected).font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |item| {
            item.hover(move |style| style.bg(theme.hover))
        })
        .on_click(on_click)
        .child(Icon::new(icon).small().text_color(theme.accent))
        .child(div().flex_1().min_w_0().truncate().child(title))
        .into_any_element()
}
