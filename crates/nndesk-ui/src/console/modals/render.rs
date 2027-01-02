//! 主控制台模态弹层渲染实现：合并远端/本机重命名重复壳并复用共享 `action_button` 与 `popup_surface`。
//!
//! 遮罩层强制挂载 `.occlude()` 拦截鼠标事件，杜绝点击穿透到底层 Hero 预览卡。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, Window, div, prelude::*, px};

use super::{
    ConsoleModal,
    confirm::{
        ConfirmModalSpec, RenameModalSpec, power_action_copy, render_confirm_modal,
        render_rename_modal, spawn_delete_device, spawn_power_action,
    },
    focus::modal_focus_policy,
};
use crate::{
    console::{
        MainConsoleView, port_forward_drawer, quick_apps_manage, quick_apps_picker,
        quick_assist_lan_connect, wol_modal,
    },
    i18n::{t, tf},
    theme::ThemeTokens,
};

/// 渲染主控制台居中模态弹层；遮罩层严格拦截鼠标按下与点击，防止误关或穿透至底层 Hero 预览卡。
pub fn render_console_modal(
    view: &MainConsoleView,
    modal: &ConsoleModal,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let card: AnyElement = match modal {
        ConsoleModal::RenameDevice { device_id, .. } => {
            let target_id = *device_id;
            render_rename_modal(
                view,
                theme,
                RenameModalSpec {
                    title: t("console.modal.rename_title").into(),
                    hint: t("console.modal.rename_hint"),
                    id_prefix: "modal-rename",
                    busy: view.rename_busy,
                },
                cx.listener(move |view, _, _, cx| view.submit_rename_device(target_id, cx)),
                cx,
            )
        }
        ConsoleModal::RenameLocalDevice => render_rename_modal(
            view,
            theme,
            RenameModalSpec {
                title: t("console.modal.rename_local_title").into(),
                hint: t("console.modal.rename_local_hint"),
                id_prefix: "modal-rename-local",
                busy: view.rename_local_busy,
            },
            cx.listener(|view, _, _, cx| view.submit_rename_local_device(cx)),
            cx,
        ),
        ConsoleModal::ConfirmDeleteDevice {
            device_id,
            device_name,
            context,
        } => {
            let target_id = *device_id;
            let display_name = device_name.clone();
            let delete_busy = view.delete_busy;
            let body = if context.signed_in && context.account_scope.is_some() {
                tf(
                    "console.modal.delete_cloud_body",
                    &[("name", &display_name)],
                )
            } else {
                tf(
                    "console.modal.delete_local_body",
                    &[("name", &display_name)],
                )
            };
            let title = tf("console.modal.delete_title", &[("name", &display_name)]);
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.danger,
                    title: title.into(),
                    body: body.into(),
                    close_id: "modal-del-close",
                    cancel_id: "modal-del-cancel",
                    confirm_id: "modal-del-confirm",
                    confirm_label: if delete_busy {
                        t("console.modal.deleting")
                    } else {
                        t("console.modal.delete_confirm")
                    },
                    confirm_disabled: delete_busy,
                },
                cx.listener(move |view, _, _, cx| {
                    spawn_delete_device(view, target_id, display_name.clone(), cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmPowerAction {
            device_id,
            device_name,
            action,
        } => {
            let target_id = *device_id;
            let power_action = *action;
            let (title, body, confirm_label, done_msg) =
                power_action_copy(power_action, device_name);
            let power_busy = view.power_busy;
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(392.0),
                    icon_color: theme.danger,
                    title: title.into(),
                    body: body.into(),
                    close_id: "modal-power-close",
                    cancel_id: "modal-power-cancel",
                    confirm_id: "modal-power-confirm",
                    confirm_label,
                    confirm_disabled: power_busy,
                },
                cx.listener(move |view, _, _, cx| {
                    spawn_power_action(view, target_id, power_action, done_msg, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConnectLanPeer {
            peer_name,
            peer_address_label,
            peer_os,
            ..
        } => quick_assist_lan_connect::render_lan_connect_modal(
            view,
            peer_name,
            peer_address_label,
            *peer_os,
            theme,
            cx,
        ),
        ConsoleModal::PromptPeerPassword {
            peer_name, peer_os, ..
        } => crate::console::peer_password_modal::render_peer_password_modal(
            view, peer_name, *peer_os, theme, cx,
        ),
        ConsoleModal::ConfigureWol { device_id, .. } => {
            wol_modal::render_wol_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::QuickAppManager { device_id } => {
            quick_apps_manage::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::QuickAppPicker { device_id } => {
            quick_apps_picker::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::PortForward { device_id } => {
            port_forward_drawer::render_port_forward_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::ConfirmDisableHostService => {
            let body = if view.host_service_status.delegated_active {
                t("console.modal.disable_service_body_delegated")
            } else {
                t("console.modal.disable_service_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.warning,
                    title: t("console.modal.disable_service_title").into(),
                    body: body.into(),
                    close_id: "modal-disable-service-close",
                    cancel_id: "modal-disable-service-cancel",
                    confirm_id: "modal-disable-service-confirm",
                    confirm_label: t("console.modal.disable_service_confirm"),
                    confirm_disabled: view.host_service_busy.is_some(),
                },
                cx.listener(|view, _, window, cx| {
                    view.close_modal(cx);
                    view.disable_host_service_async(window, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmClearUnattendedPassword {
            fallback_to_pin_only,
        } => {
            let fallback = *fallback_to_pin_only;
            let body = if fallback {
                t("console.modal.clear_unattended_body_fallback")
            } else {
                t("console.modal.clear_unattended_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.warning,
                    title: t("console.modal.clear_unattended_title").into(),
                    body: body.into(),
                    close_id: "modal-clear-unattended-close",
                    cancel_id: "modal-clear-unattended-cancel",
                    confirm_id: "modal-clear-unattended-confirm",
                    confirm_label: t("console.modal.clear_unattended_confirm"),
                    confirm_disabled: view.unattended_password_pending.is_some(),
                },
                cx.listener(move |view, _, window, cx| {
                    view.close_modal(cx);
                    view.clear_unattended_password_operation(fallback, window, cx);
                }),
                cx,
            )
        }
    };

    let focus_policy = modal_focus_policy(modal);
    div()
        .id("console-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("console-modal-card-wrapper")
                .occlude()
                .when(focus_policy.dialog_focus_containment, |wrapper| {
                    wrapper
                        .track_focus(&view.app_modal_focus)
                        .tab_group()
                        .role(gpui_kit::Role::Dialog)
                })
                .child(card)
                .when(focus_policy.wrapper_mounts_end_sentinel, |wrapper| {
                    wrapper.child(div().absolute().track_focus(&view.app_modal_end))
                }),
        )
        .into_any_element()
}
