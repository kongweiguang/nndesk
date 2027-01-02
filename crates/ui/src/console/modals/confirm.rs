//! 主控制台模态弹层通用头、重命名/确认表单壳及危险动作提交辅助。
//!
//! 拆离自 `console/modals/render.rs` 以保持单文件 `<= 500` 行高内聚，
//! 统一复用 `action_button` 与 `popup_surface` 并维持字面量 `t`/`tf` 键供静态校验。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, Pixels, SharedString, TestSupportExt as _, Window,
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
use nndesk_core::RemotePowerAction;
use nndesk_proto::DeviceId;

use super::ConsoleModal;
use crate::{
    console::{MainConsoleView, NoticeKind},
    i18n::{t, tf},
    theme::{ActionButtonVariant, ThemeTokens, action_button, ui_popup::popup_surface},
};

/// 模态弹层 `X` 关闭按钮、重命名表单壳及 Danger 确认弹层（含 `.loading(busy)` 与关闭 tooltip）。
pub(in crate::console) fn render_modal_header(
    theme: ThemeTokens,
    icon: IconName,
    icon_color: Hsla,
    title: impl Into<SharedString>,
    close_id: &'static str,
    close_disabled: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let title: SharedString = title.into();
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
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                ),
        )
        .child(
            Button::new(close_id)
                .ghost()
                .xsmall()
                .disabled(close_disabled)
                .icon(IconName::X)
                .tooltip(t("console.quick_apps.close"))
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_modal_and_clear_lan_credential(window, cx);
                })),
        )
        .into_any_element()
}

/// 统一重命名弹层渲染参数，消除远端/本机重命名双套重复表单壳并保留字面量 i18n 键供静态校验。
pub(super) struct RenameModalSpec {
    pub(super) title: SharedString,
    pub(super) hint: &'static str,
    pub(super) id_prefix: &'static str,
    pub(super) busy: bool,
}

/// 统一渲染远端设备重命名与本机重命名弹层，消除两套逐行复制的表单壳与按钮样式。
pub(super) fn render_rename_modal(
    view: &MainConsoleView,
    theme: ThemeTokens,
    spec: RenameModalSpec,
    on_save: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let RenameModalSpec {
        title,
        hint,
        id_prefix,
        busy,
    } = spec;
    let error_note = view.rename_error.clone();
    let close_id = if id_prefix == "modal-rename" {
        "modal-rename-close"
    } else {
        "modal-rename-local-close"
    };
    let error_id = format!("{id_prefix}-error");
    let cancel_id = format!("{id_prefix}-cancel");
    let save_id = format!("{id_prefix}-save");
    popup_surface(theme, px(384.0))
        .padding(px(18.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    title,
                    close_id,
                    busy,
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(hint),
                )
                .child(
                    Input::new(&view.rename_device_input)
                        .id("rename_device_input")
                        .disabled(busy),
                )
                .when_some(error_note, |box_el, err| {
                    box_el.child(
                        div()
                            .id(error_id)
                            .test_support()
                            .role(gpui_kit::Role::Alert)
                            .aria_label(err.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(action_button(
                            cancel_id,
                            ActionButtonVariant::Secondary,
                            t("console.modal.cancel"),
                            None,
                            busy,
                            cx.listener(|view, _, _, cx| view.close_modal(cx)),
                        ))
                        .child(
                            action_button(
                                save_id,
                                ActionButtonVariant::Primary,
                                if busy {
                                    t("console.modal.saving")
                                } else {
                                    t("console.modal.save")
                                },
                                None,
                                busy,
                                on_save,
                            )
                            .loading(busy),
                        ),
                ),
        )
        .into_any_element()
}

/// 通用二次确认弹层渲染参数包，消除长位置参数列表并保持各危险操作弹层头部与动作栏一致。
pub(super) struct ConfirmModalSpec<'a> {
    pub(super) theme: ThemeTokens,
    pub(super) width: Pixels,
    pub(super) icon_color: Hsla,
    pub(super) title: SharedString,
    pub(super) body: SharedString,
    pub(super) close_id: &'static str,
    pub(super) cancel_id: &'static str,
    pub(super) confirm_id: &'static str,
    pub(super) confirm_label: &'a str,
    pub(super) confirm_disabled: bool,
}

/// 渲染通用二次确认弹层（删除设备、危险电源动作、停用服务、清除密码共用统一头部与动作栏）。
pub(super) fn render_confirm_modal(
    spec: ConfirmModalSpec<'_>,
    on_confirm: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ConfirmModalSpec {
        theme,
        width,
        icon_color,
        title,
        body,
        close_id,
        cancel_id,
        confirm_id,
        confirm_label,
        confirm_disabled,
    } = spec;
    popup_surface(theme, width)
        .padding(px(18.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::TriangleAlert,
                    icon_color,
                    title,
                    close_id,
                    confirm_disabled,
                    cx,
                ))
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
                        .child(action_button(
                            cancel_id,
                            ActionButtonVariant::Secondary,
                            t("console.modal.cancel"),
                            None,
                            confirm_disabled,
                            cx.listener(|view, _, _, cx| view.close_modal(cx)),
                        ))
                        .child(
                            action_button(
                                confirm_id,
                                ActionButtonVariant::Danger,
                                confirm_label.to_owned(),
                                None,
                                confirm_disabled,
                                on_confirm,
                            )
                            .loading(confirm_disabled),
                        ),
                ),
        )
        .into_any_element()
}

/// 在后台执行设备删除并在成功且当前仍是同一模态上下文时关闭弹层，避免迟到回执误关新弹窗。
pub(super) fn spawn_delete_device(
    view: &mut MainConsoleView,
    target_id: DeviceId,
    display_name: String,
    cx: &mut Context<MainConsoleView>,
) {
    if view.delete_busy {
        return;
    }
    if view.bridge.active_session_count(&target_id) > 0 {
        view.close_modal(cx);
        view.show_notice(
            NoticeKind::Info,
            t("console.device_detail.delete_in_session_notice"),
            cx,
        );
        return;
    }
    let context = match view.active_modal.as_ref() {
        Some(ConsoleModal::ConfirmDeleteDevice {
            device_id, context, ..
        }) if *device_id == target_id => context.clone(),
        _ => return,
    };
    view.delete_busy = true;
    cx.notify();
    let bridge = Arc::clone(&view.bridge);
    let submit_context = context.clone();
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.remove_device(target_id, submit_context) })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.delete_busy = false;
            let same_modal = matches!(
                view.active_modal.as_ref(),
                Some(ConsoleModal::ConfirmDeleteDevice { device_id, context: current, .. })
                    if *device_id == target_id && current == &context
            );
            match result {
                Ok(()) => {
                    if same_modal {
                        view.close_modal(cx);
                    }
                    view.refresh_snapshots(cx);
                    view.show_notice(
                        NoticeKind::Info,
                        tf("console.modal.deleted_notice", &[("name", &display_name)]),
                        cx,
                    );
                }
                Err(err) => {
                    if same_modal {
                        cx.notify();
                    }
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 在后台异步执行远端电源指令：等待真实控制帧发送确认后再关闭弹层并回显成功/失败提示。
pub(super) fn spawn_power_action(
    view: &mut MainConsoleView,
    target_id: DeviceId,
    power_action: RemotePowerAction,
    done_msg: &'static str,
    cx: &mut Context<MainConsoleView>,
) {
    if view.power_busy {
        return;
    }
    view.power_busy = true;
    cx.notify();
    let bridge = Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { bridge.send_power_action(target_id, power_action) })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.power_busy = false;
            let same_modal = matches!(
                view.active_modal.as_ref(),
                Some(ConsoleModal::ConfirmPowerAction { device_id, action, .. })
                    if *device_id == target_id && *action == power_action
            );
            match result {
                Ok(()) => {
                    if same_modal {
                        view.close_modal(cx);
                    }
                    view.show_notice(NoticeKind::Info, done_msg, cx);
                }
                Err(err) => {
                    if same_modal {
                        cx.notify();
                    }
                    view.show_notice(NoticeKind::Error, err, cx);
                }
            }
        });
    })
    .detach();
}

/// 将电源动作映射为标题、正文、确认文案与完成提示；直接调用字面量 `t`/`tf` 以便静态校验孤儿词条。
pub(super) fn power_action_copy(
    action: RemotePowerAction,
    device_name: &str,
) -> (&'static str, String, &'static str, &'static str) {
    match action {
        RemotePowerAction::Restart => (
            t("console.modal.power_restart_title"),
            tf("console.modal.power_restart_body", &[("name", device_name)]),
            t("console.modal.power_restart_confirm"),
            t("console.modal.power_restart_done"),
        ),
        RemotePowerAction::Shutdown => (
            t("console.modal.power_shutdown_title"),
            tf(
                "console.modal.power_shutdown_body",
                &[("name", device_name)],
            ),
            t("console.modal.power_shutdown_confirm"),
            t("console.modal.power_shutdown_done"),
        ),
        RemotePowerAction::LockScreen => (
            t("console.modal.power_lock_title"),
            tf("console.modal.power_lock_body", &[("name", device_name)]),
            t("console.modal.power_lock_confirm"),
            t("console.modal.power_lock_done"),
        ),
        RemotePowerAction::SignOut => (
            t("console.modal.power_signout_title"),
            tf("console.modal.power_signout_body", &[("name", device_name)]),
            t("console.modal.power_signout_confirm"),
            t("console.modal.power_signout_done"),
        ),
        RemotePowerAction::SendCtrlAltDel => (
            t("console.modal.power_cad_title"),
            tf("console.modal.power_cad_body", &[("name", device_name)]),
            t("console.modal.power_cad_confirm"),
            t("console.modal.power_cad_done"),
        ),
    }
}
