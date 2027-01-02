//! 只读设备详情页直连地址列表行与展开区（自 `device_info_view.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, TestSupportExt as _,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceInfoItem;

use super::device_info_view::header::style_copy_button;

pub use crate::console::device_info_model::{
    DIRECT_ADDRS_COLLAPSED_LIMIT, DirectAddrFamily, classify_direct_addr_family,
};
use crate::{
    console::MainConsoleView,
    i18n::{t, tf},
    theme::{
        ThemeTokens,
        ui_surface::selectable_text,
    },
};

use super::device_info_view::meta_row_shell;

/// 渲染单条可划选直连地址行：可选协议族标签、完整不截断等宽文本与行内复制图标按钮。
///
/// 复制反馈键按地址值本身（`direct:{addr}`）而非下标绑定，防止后台轮询重排时勾号错位到其他地址。
fn render_direct_addr_row(
    view: &MainConsoleView,
    ep: &str,
    index: usize,
    addr: String,
    theme: ThemeTokens,
    next_order: &mut impl FnMut() -> u64,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let family_badge = match classify_direct_addr_family(&addr) {
        DirectAddrFamily::Ipv4 => Some("IPv4"),
        DirectAddrFamily::Ipv6 => Some("IPv6"),
        DirectAddrFamily::Other => None,
    };
    let copy_key = format!("direct:{addr}");
    let copied = view.device_info_ui.is_copied(&copy_key);
    let tip = t("console.device_info.tooltip_copy_direct_addr");
    let addr_for_copy = addr.clone();
    let copy_btn = style_copy_button(
        Button::new(format!("device-info-copy-direct-{index}")),
        theme,
        copied,
        None,
        Some(tip),
        false,
    )
    .accessibility_label(tip)
    .on_click(cx.listener(move |view, _, _, cx| {
        view.copy_device_info_text(
            copy_key.clone(),
            &addr_for_copy,
            t("console.device_info.copied_direct_addr"),
            cx,
        );
    }));

    div()
        .id(format!("device-info-direct-row-{index}"))
        .test_support()
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .hover(move |style| style.bg(theme.hover))
        .px(px(10.0))
        .py(px(5.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .when_some(family_badge, |row, tag| {
            row.child(
                div()
                    .px(px(5.0))
                    .py(px(1.0))
                    .flex_shrink_0()
                    .rounded(theme.radius_sm)
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted)
                    .child(tag),
            )
        })
        .child(
            selectable_text(
                format!("device-info-{ep}-direct-{index}"),
                addr,
                theme,
                true,
                next_order(),
            )
            .flex_1(),
        )
        .child(div().flex_shrink_0().child(copy_btn))
        .into_any_element()
}

/// 渲染直连地址列表区：地址胶囊独占全部值列宽度，将「展开/收起 / 计数」与「复制全部」收敛到底部页脚栏，
/// 避免右侧外置按钮挤压长 IPv6 地址宽度并消除双重并排复制控件的视觉噪音。
pub(super) fn render_direct_addrs_section(
    view: &MainConsoleView,
    item: &DeviceInfoItem,
    addrs: Vec<String>,
    theme: ThemeTokens,
    next_order: &mut impl FnMut() -> u64,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ep = item.endpoint_id.as_str();
    let total = addrs.len();
    let expanded = view
        .device_info_ui
        .is_direct_addrs_expanded(&item.endpoint_id);
    let visible_count = if expanded || total <= DIRECT_ADDRS_COLLAPSED_LIMIT {
        total
    } else {
        DIRECT_ADDRS_COLLAPSED_LIMIT
    };

    let mut addr_list = div()
        .id("device-info-val-direct-addrs")
        .test_support()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.0));
    for (index, addr) in addrs.iter().take(visible_count).cloned().enumerate() {
        addr_list = addr_list.child(render_direct_addr_row(
            view, ep, index, addr, theme, next_order, cx,
        ));
    }

    if total > 1 {
        let left_slot: AnyElement = if total > DIRECT_ADDRS_COLLAPSED_LIMIT {
            let toggle_ep = item.endpoint_id.clone();
            let hidden = total - DIRECT_ADDRS_COLLAPSED_LIMIT;
            let label = if expanded {
                t("console.device_info.direct_addrs_collapse").to_string()
            } else {
                tf(
                    "console.device_info.direct_addrs_expand",
                    &[("count", &hidden.to_string())],
                )
            };
            Button::new("device-info-toggle-direct-addrs")
                .ghost()
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.device_info_ui.toggle_direct_addrs_expanded(&toggle_ep);
                    cx.notify();
                }))
                .into_any_element()
        } else {
            div()
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child(tf(
                    "console.device_info.direct_addrs_count",
                    &[("count", &total.to_string())],
                ))
                .into_any_element()
        };
        let all_joined = addrs.join("\n");
        let copy_all_btn = style_copy_button(
            Button::new("device-info-copy-direct-all"),
            theme,
            view.device_info_ui.is_copied("direct_all"),
            Some(t("console.device_info.copy_all")),
            None,
            false,
        )
        .on_click(cx.listener(move |view, _, _, cx| {
            view.copy_device_info_text(
                "direct_all".into(),
                &all_joined,
                t("console.device_info.copied_direct_addrs_all"),
                cx,
            );
        }));
        addr_list = addr_list.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(2.0))
                .child(left_slot)
                .child(div().flex_shrink_0().child(copy_all_btn)),
        );
    }

    meta_row_shell(
        theme,
        t("console.device_info.field_direct_addrs"),
        false,
        true,
    )
    .child(addr_list)
    .into_any_element()
}

