//! 侧栏「更多」只读设备信息页：仅展示本机与未配对移动端/浏览器/桌面主控端的静态身份与在线状态，
//! 严格不提供远程控制、文件传输、终端、端口映射、电源、重命名或删除入口。
//!
//! 纯数据归一化、文案映射与瞬态 UI 状态拆离至 `device_info_model.rs`，
//! 平台徽标与身份头卡拆离至 `device_info_header.rs`，本文件专注对齐一致的详情卡片与直连地址列表。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Div, FontWeight, SharedString, TestSupportExt as _, assets::IconName,
    component::button::Button, div, prelude::*, px,
};
use nndesk_domain::{DeviceInfoItem, EndpointIdentity};

#[path = "device_info_header.rs"]
pub(super) mod header;

pub(crate) use header::platform_badge;
use header::{render_header_card, status_dot_color, style_copy_button};

pub use crate::console::device_info_model::{
    DEVICE_INFO_COPY_FEEDBACK_DURATION, DEVICE_INFO_EMPTY_TITLE, DEVICE_INFO_READ_ONLY_NOTICE,
    DIRECT_ADDRS_COLLAPSED_LIMIT, DeviceInfoUiState, DirectAddrFamily, classify_direct_addr_family,
    display_device_name, format_device_info_summary, format_last_seen, kind_label,
    normalize_platform, normalized_direct_addrs, platform_label, role_label, status_label,
};
use crate::{
    console::MainConsoleView,
    i18n::t,
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, panel_card, selectable_text},
    },
};

/// 渲染分组小标题，区分基本信息与网络标识两组字段。
fn section_heading(theme: ThemeTokens, title: &'static str) -> Div {
    div()
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted)
        .pb(px(4.0))
        .child(title)
}

/// 构造统一对齐脊线的元数据行外壳：固定 `96px` 标签列 + `16px` 间距，不使用 `justify_between`。
///
/// 多行直连地址行采用顶部对齐并将标签微调 `7px`，使标签文字中心对齐首条带边框地址胶囊文本基线。
pub(super) fn meta_row_shell(
    theme: ThemeTokens,
    label: &'static str,
    first: bool,
    top_align: bool,
) -> Div {
    let row = div()
        .flex()
        .gap(px(16.0))
        .min_w_0()
        .py(px(8.0))
        .when(!first, |row| row.border_t_1().border_color(theme.border));
    let row = if top_align {
        row.items_start()
    } else {
        row.items_center()
    };
    row.child(
        div()
            .w(px(96.0))
            .flex_shrink_0()
            .when(top_align, |el| el.pt(px(7.0)))
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(label),
    )
}

/// 渲染带可选稳定槽位 ID 的可划选文本行，供「基本信息」与单行网络标识共用。
fn value_slot(
    slot_id: Option<&'static str>,
    text_id: String,
    value: impl Into<SharedString>,
    mono: bool,
    theme: ThemeTokens,
    order: u64,
) -> AnyElement {
    let text = selectable_text(text_id, value, theme, mono, order);
    match slot_id {
        Some(id) => div()
            .id(id)
            .test_support()
            .flex_1()
            .min_w_0()
            .child(text)
            .into_any_element(),
        None => text.flex_1().into_any_element(),
    }
}

/// 渲染结构化详情卡片：上半「基本信息」，下半「网络与标识」，全部值支持原生划选与零截断换行。
fn render_metadata_card(
    view: &MainConsoleView,
    item: &DeviceInfoItem,
    theme: ThemeTokens,
    next_order: &mut impl FnMut() -> u64,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ep = item.endpoint_id.as_str();
    let mut basic = div()
        .flex()
        .flex_col()
        .child(section_heading(
            theme,
            t("console.device_info.section_basic"),
        ))
        .child(
            meta_row_shell(theme, t("console.device_info.field_platform"), true, false).child(
                value_slot(
                    Some("device-info-val-platform"),
                    format!("device-info-{ep}-val-platform"),
                    platform_label(&item.platform),
                    false,
                    theme,
                    next_order(),
                ),
            ),
        )
        .child(
            meta_row_shell(theme, t("console.device_info.field_type"), false, false).child(
                value_slot(
                    Some("device-info-val-type"),
                    format!("device-info-{ep}-val-type"),
                    kind_label(item.kind),
                    false,
                    theme,
                    next_order(),
                ),
            ),
        )
        .child(
            meta_row_shell(theme, t("console.device_info.field_status"), false, false).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(status_dot_color(theme, item.online)),
                    )
                    .child(
                        selectable_text(
                            format!("device-info-{ep}-val-status"),
                            status_label(item.online),
                            theme,
                            false,
                            next_order(),
                        )
                        .flex_1(),
                    ),
            ),
        );
    if let Some(ts) = item.last_seen_at {
        basic = basic.child(
            meta_row_shell(
                theme,
                t("console.device_info.field_last_seen"),
                false,
                false,
            )
            .child(value_slot(
                None,
                format!("device-info-{ep}-val-last-seen"),
                format_last_seen(ts),
                false,
                theme,
                next_order(),
            )),
        );
    }
    if let Some(mode) = item
        .service_mode_summary
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        basic = basic.child(
            meta_row_shell(theme, t("console.device_info.field_mode"), false, false).child(
                value_slot(
                    None,
                    format!("device-info-{ep}-val-mode"),
                    mode.to_string(),
                    false,
                    theme,
                    next_order(),
                ),
            ),
        );
    }

    let endpoint_for_copy = ep.to_string();
    let endpoint_btn = style_copy_button(
        Button::new("device-info-copy-endpoint"),
        theme,
        view.device_info_ui.is_copied("endpoint"),
        Some(t("console.device_info.copy")),
        Some(t("console.device_info.tooltip_copy_endpoint")),
        false,
    )
    .on_click(cx.listener(move |view, _, _, cx| {
        view.copy_device_info_text(
            "endpoint".into(),
            &endpoint_for_copy,
            t("console.device_info.copied_endpoint"),
            cx,
        );
    }));
    let mut network = div()
        .flex()
        .flex_col()
        .pt(px(14.0))
        .mt(px(6.0))
        .border_t_1()
        .border_color(theme.border)
        .child(section_heading(
            theme,
            t("console.device_info.section_network"),
        ))
        .child(
            meta_row_shell(theme, "EndpointId", true, false)
                .child(value_slot(
                    Some("device-info-val-endpoint"),
                    format!("device-info-{ep}-val-endpoint"),
                    ep.to_string(),
                    true,
                    theme,
                    next_order(),
                ))
                .child(div().flex_shrink_0().child(endpoint_btn)),
        );

    if let Some(relay) = item
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        let relay_for_copy = relay.to_string();
        let relay_btn = style_copy_button(
            Button::new("device-info-copy-relay"),
            theme,
            view.device_info_ui.is_copied("relay"),
            Some(t("console.device_info.copy")),
            Some(t("console.device_info.tooltip_copy_relay")),
            false,
        )
        .on_click(cx.listener(move |view, _, _, cx| {
            view.copy_device_info_text(
                "relay".into(),
                &relay_for_copy,
                t("console.device_info.copied_relay"),
                cx,
            );
        }));
        network = network.child(
            meta_row_shell(theme, t("console.device_info.field_relay"), false, false)
                .child(value_slot(
                    Some("device-info-val-relay"),
                    format!("device-info-{ep}-val-relay"),
                    relay.to_string(),
                    true,
                    theme,
                    next_order(),
                ))
                .child(div().flex_shrink_0().child(relay_btn)),
        );
    }

    let addrs = normalized_direct_addrs(&item.direct_addrs);
    if !addrs.is_empty() {
        network = network.child(super::device_info_addrs::render_direct_addrs_section(
            view, item, addrs, theme, next_order, cx,
        ));
    }

    panel_card(theme)
        .bg(theme.surface)
        .gap(px(0.0))
        .child(basic)
        .child(network)
        .into_any_element()
}

/// 渲染侧栏「更多」选中的只读设备信息页；条目失效时显示清晰空态而非伪造数据。
pub fn render(
    view: &MainConsoleView,
    endpoint_id: &EndpointIdentity,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut order: u64 = 0;
    let mut next_order = || {
        order += 1;
        order
    };
    let content = match view
        .more_devices
        .iter()
        .find(|item| &item.endpoint_id == endpoint_id)
    {
        Some(item) => div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(render_header_card(view, item, theme, &mut next_order, cx))
            .child(render_metadata_card(view, item, theme, &mut next_order, cx)),
        None => div().flex().flex_col().child(empty_state(
            theme,
            IconName::Info,
            t("console.device_info.empty_title"),
            Some(SharedString::from(t("console.device_info.empty_desc"))),
        )),
    };

    div()
        .id("console-pane-device-info")
        .test_support()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .child(content)
        .into_any_element()
}
