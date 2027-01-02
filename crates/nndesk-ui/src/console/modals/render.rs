//! 主控制台模态弹层渲染实现：合并远端/本机重命名重复壳并复用共享 `action_button` 与 `popup_surface`。
//!
//! 遮罩层强制挂载 `.occlude()` 拦截鼠标事件，杜绝点击穿透到底层 Hero 预览卡。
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
use nndesk_application::RemotePowerAction;
use nndesk_domain::DeviceId;

use super::{ConsoleModal, focus::modal_focus_policy};
use crate::{
    console::{
        MainConsoleView, NoticeKind, port_forward_drawer, quick_apps_manage, quick_apps_picker,
        quick_assist_lan_connect, wol_modal,
    },
    i18n::{t, tf},
    theme::{ActionButtonVariant, ThemeTokens, action_button, ui_popup::popup_surface},
};

/// 渲染模态弹层统一标题行（左侧语义图标 + 标题，右侧固定 `X` 关闭按钮）。
pub(in crate::console) fn render_modal_header(
    theme: ThemeTokens,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    close_id: &'static str,
    close_disabled: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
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
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_modal_and_clear_lan_credential(window, cx);
                })),
        )
        .into_any_element()
}

/// 统一重命名弹层渲染参数，消除远端/本机重命名双套重复表单壳并保留字面量 i18n 键供静态校验。
struct RenameModalSpec {
    title: &'static str,
    hint: &'static str,
    id_prefix: &'static str,
    busy: bool,
}

/// 统一渲染远端设备重命名与本机重命名弹层，消除两套逐行复制的表单壳与按钮样式。
fn render_rename_modal(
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
        .p(px(18.0))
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
                .child(action_button(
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
                )),
        )
        .into_any_element()
}

/// 通用二次确认弹层渲染参数包，消除长位置参数列表并保持各危险操作弹层头部与动作栏一致。
struct ConfirmModalSpec<'a> {
    theme: ThemeTokens,
    width: Pixels,
    icon_color: Hsla,
    title: &'static str,
    body: SharedString,
    close_id: &'static str,
    cancel_id: &'static str,
    confirm_id: &'static str,
    confirm_label: &'a str,
    confirm_disabled: bool,
}

/// 渲染通用二次确认弹层（删除设备、危险电源动作、停用服务、清除密码共用统一头部与动作栏）。
fn render_confirm_modal(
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
        .p(px(18.0))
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
                .child(action_button(
                    confirm_id,
                    ActionButtonVariant::Danger,
                    confirm_label.to_owned(),
                    None,
                    confirm_disabled,
                    on_confirm,
                )),
        )
        .into_any_element()
}

/// 在后台执行设备删除并在成功且当前仍是同一模态上下文时关闭弹层，避免迟到回执误关新弹窗。
fn spawn_delete_device(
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

/// 将电源动作映射为标题、正文、确认文案与完成提示；直接调用字面量 `t`/`tf` 以便静态校验孤儿词条。
fn power_action_copy(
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
                    title: t("console.modal.rename_title"),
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
                title: t("console.modal.rename_local_title"),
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
                t("console.modal.delete_cloud_body")
            } else {
                t("console.modal.delete_local_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.danger,
                    title: t("console.modal.delete_title"),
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
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(392.0),
                    icon_color: theme.danger,
                    title,
                    body: body.into(),
                    close_id: "modal-power-close",
                    cancel_id: "modal-power-cancel",
                    confirm_id: "modal-power-confirm",
                    confirm_label,
                    confirm_disabled: false,
                },
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    match view.bridge.send_power_action(target_id, power_action) {
                        Ok(()) => view.show_notice(NoticeKind::Info, done_msg, cx),
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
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
                    title: t("console.modal.disable_service_title"),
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
                    title: t("console.modal.clear_unattended_title"),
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
