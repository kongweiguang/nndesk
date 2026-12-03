//! 「快速启动应用管理」模态弹窗视图：远端已安装应用挑选、手动路径录入与已添加应用移除列表。
//!
//! 拆分自 `quick_apps.rs` 以维持单文件职责清晰且篇幅精炼。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{DeviceId, QuickLaunchApp};

use crate::{
    bridge::InstalledAppDescriptor,
    console::{
        MainConsoleView,
        quick_apps::{icon_for_name_or_path, icon_for_quick_app},
    },
    theme::{
        ThemeTokens,
        ui_popup::popup_surface,
        ui_surface::{panel_card, soft_tag},
    },
};

/// 渲染「快速启动应用管理」模态卡片内容：远端枚举精选、手动路径录入与已添加应用移除列表。
///
/// 正文滚动区最大高度随窗口视口高度动态钳制在 `200px..=440px`，确保 `520px` 最小高控制台下顶部 `X` 与底部 `完成` 永不裁切。
pub(crate) fn render_quick_app_manager_modal(
    view: &MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let body_max_h = (f32::from(window.viewport_size().height) - 160.0).clamp(200.0, 440.0);
    let quick_apps: Vec<QuickLaunchApp> = view
        .devices
        .iter()
        .find(|item| item.id == device_id)
        .map(|device| device.quick_apps.clone())
        .unwrap_or_default();
    let remote_apps = if view.remote_installed_apps_device == Some(device_id) {
        view.remote_installed_apps.clone()
    } else {
        Vec::new()
    };
    let loading =
        view.remote_installed_apps_loading && view.remote_installed_apps_device == Some(device_id);
    let remote_err = if view.remote_installed_apps_device == Some(device_id) {
        view.remote_installed_apps_error.clone()
    } else {
        None
    };

    popup_surface(theme, px(520.0))
        .p(px(18.0))
        .gap(px(14.0))
        .child(render_manager_header(theme, cx))
        .child(
            div()
                .id("quick-app-manager-body")
                .max_h(px(body_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_remote_apps_panel(
                    device_id,
                    &remote_apps,
                    &quick_apps,
                    loading,
                    remote_err,
                    theme,
                    cx,
                ))
                .child(render_manual_add_panel(view, device_id, theme, cx))
                .child(render_added_apps_panel(device_id, &quick_apps, theme, cx)),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .pt(px(2.0))
                .child(
                    Button::new("modal-quick-app-done")
                        .primary()
                        .small()
                        .label("完成")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染快速启动应用管理弹层顶部标题行与右上角 `X` 关闭按钮。
fn render_manager_header(theme: ThemeTokens, cx: &mut Context<MainConsoleView>) -> AnyElement {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(Icon::new(IconName::Rocket).small().text_color(theme.accent))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("快速启动应用管理"),
                ),
        )
        .child(
            Button::new("modal-quick-app-close")
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_modal(cx);
                })),
        )
        .into_any_element()
}

/// 渲染区块 1：从远端选择常用应用（带非阻塞「刷新列表」与一键 `+ 添加`）。
fn render_remote_apps_panel(
    device_id: DeviceId,
    remote_apps: &[InstalledAppDescriptor],
    quick_apps: &[QuickLaunchApp],
    loading: bool,
    remote_err: Option<String>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut card = panel_card(theme)
        .flex_shrink_0()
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
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("从远端选择常用应用"),
                )
                .child(
                    Button::new("quick-app-refresh-remote")
                        .ghost()
                        .xsmall()
                        .disabled(loading)
                        .icon(IconName::RefreshCw)
                        .label(if loading {
                            "刷新中…"
                        } else {
                            "刷新列表"
                        })
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.refresh_remote_installed_apps(device_id, window, cx);
                        })),
                ),
        );

    if loading {
        card = card.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("正在获取远端已安装应用列表…"),
        );
    } else if remote_apps.is_empty() {
        match remote_err {
            Some(err) if is_unconnected_session_hint(&err) => {
                card = card.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(err),
                );
            }
            Some(err) => {
                card = card
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child("连接该设备后可自动获取已安装应用，或在下方手动填写路径"),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    );
            }
            None => {
                card = card.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("连接该设备后可自动获取已安装应用，或在下方手动填写路径"),
                );
            }
        }
    } else {
        let mut list = div()
            .id("quick-app-remote-list")
            .max_h(px(148.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(6.0));
        for (idx, desc) in remote_apps.iter().enumerate() {
            let already_added = quick_apps.iter().any(|existing| {
                existing
                    .executable_path
                    .eq_ignore_ascii_case(&desc.executable_path)
            });
            let desc_clone = desc.clone();
            let icon =
                icon_for_name_or_path(desc.icon_key.as_deref(), &desc.name, &desc.executable_path);
            let trailing = if already_added {
                soft_tag(theme, "已添加").into_any_element()
            } else {
                Button::new(SharedString::from(format!("quick-app-remote-add-{idx}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .label("添加")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.add_quick_app_from_descriptor(device_id, desc_clone.clone(), cx);
                    }))
                    .into_any_element()
            };
            list = list.child(render_app_row(
                SharedString::from(format!("quick-app-remote-item-{idx}")),
                icon,
                &desc.name,
                &desc.executable_path,
                trailing,
                theme,
            ));
        }
        card = card.child(list);
    }

    card.into_any_element()
}

/// 渲染区块 2：手动填写应用名称与远端可执行路径的录入表单。
fn render_manual_add_panel(
    view: &MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.quick_app_error.clone();
    panel_card(theme)
        .flex_shrink_0()
        .p(px(12.0))
        .gap(px(8.0))
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child("手动添加应用"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(140.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.muted)
                                .child("应用名称"),
                        )
                        .child(Input::new(&view.quick_app_name_input)),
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
                                .text_size(px(11.0))
                                .text_color(theme.muted)
                                .child("可执行路径 / 命令"),
                        )
                        .child(Input::new(&view.quick_app_path_input)),
                )
                .child(
                    Button::new("quick-app-manual-add-submit")
                        .primary()
                        .small()
                        .icon(IconName::Plus)
                        .label("添加")
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.submit_manual_quick_app(device_id, window, cx);
                        })),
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
        .into_any_element()
}

/// 渲染区块 3：已添加快速启动应用清单与一键「移除」按钮。
fn render_added_apps_panel(
    device_id: DeviceId,
    quick_apps: &[QuickLaunchApp],
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut card = panel_card(theme)
        .flex_shrink_0()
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
                        .child("已添加应用"),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(format!("{} 项", quick_apps.len())),
                ),
        );

    if quick_apps.is_empty() {
        card = card.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("尚未添加快速启动应用，可从上方列表一键添加或手动填写路径。"),
        );
    } else {
        let mut list = div().flex().flex_col().gap(px(6.0));
        for app in quick_apps {
            let app_id = app.id;
            let trailing = Button::new(SharedString::from(format!("quick-app-remove-{app_id}")))
                .ghost()
                .xsmall()
                .icon(IconName::Trash)
                .label("移除")
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.remove_quick_app(device_id, app_id, cx);
                }))
                .into_any_element();
            list = list.child(render_app_row(
                SharedString::from(format!("quick-app-added-{app_id}")),
                icon_for_quick_app(app),
                &app.name,
                &app.executable_path,
                trailing,
                theme,
            ));
        }
        card = card.child(list);
    }

    card.into_any_element()
}

/// 渲染管理弹层中的单条紧凑应用行（图标 + 名称 + 截断等宽路径 + 右侧操作槽位）。
fn render_app_row(
    id: SharedString,
    icon: IconName,
    name: &str,
    path: &str,
    trailing: AnyElement,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(6.0))
        .rounded(theme.radius_ctrl)
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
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
                .flex_1()
                .child(Icon::new(icon).small().text_color(theme.accent))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(name.to_owned()),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(ThemeTokens::mono_font_family())
                                .text_color(theme.subtle)
                                .truncate()
                                .child(path.to_owned()),
                        ),
                ),
        )
        .child(trailing)
        .into_any_element()
}

/// 判断远端已安装应用列表错误是否属于正常的「尚未建立远程桌面会话」提示态，以柔和次级灰而非告警红展示。
fn is_unconnected_session_hint(message: &str) -> bool {
    message.contains("远程桌面会话") || message.contains("尚未连接")
}
