//! 本机协助凭证卡交互动作：复制守卫、剪贴板写入、权限跳转、开关持久化与 PIN 异步刷新。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Focusable as _, Window,
};

use crate::console::{
        ConsoleNav, MainConsoleView, NoticeKind,
        quick_assist::format_pin,
        settings_view::SettingsTab,
    };

use super::model::*;

/// 在点击复制或刷新凭证前从桥接读取最新系统服务状态并执行门禁，阻止委派离线/断开/同步期分发陈旧缓存。
fn guard_copy_ready(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) -> bool {
    let latest_host_service = view.bridge.host_service_status();
    view.host_service_status = latest_host_service.clone();
    let allow_incoming = view.settings_draft.access_policy.allow_incoming;
    if let Some(reason) = copy_guard_rejection_notice(allow_incoming, &latest_host_service) {
        view.show_notice(NoticeKind::Info, reason, cx);
        return false;
    }
    true
}

/// 仅用实时委派服务状态守卫票据复制，避免暂停外部接入时误拦离线寻址，同时拒绝陈旧缓存。
fn guard_ticket_copy_ready(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) -> bool {
    let latest_host_service = view.bridge.host_service_status();
    view.host_service_status = latest_host_service.clone();
    if let Some(reason) = ticket_copy_guard_rejection_notice(&latest_host_service) {
        view.show_notice(NoticeKind::Info, reason, cx);
        return false;
    }
    true
}

/// 校验委派服务与本机协助票据有效性后写入剪贴板，避免未就绪或陈旧缓存文本误复制。
pub(super) fn copy_verified_ticket(
    view: &mut MainConsoleView,
    success_message: &'static str,
    cx: &mut Context<MainConsoleView>,
) {
    if !guard_ticket_copy_ready(view, cx) {
        return;
    }
    let latest = view.bridge.local_share_ticket();
    view.share_ticket = latest.clone();
    if !is_valid_share_ticket(&latest) {
        view.show_notice(
            NoticeKind::Info,
            crate::i18n::t("console.assist_local.credential_not_ready"),
            cx,
        );
        return;
    }
    let success_message = if view.settings_draft.access_policy.allow_incoming {
        success_message
    } else {
        crate::i18n::t("console.assist_local.paused_ticket_copy_success")
    };
    view.copy_text(&latest, success_message, cx);
}

/// 校验委派服务与 6 位临时验证码有效性后写入剪贴板，防止服务离线或端点拒绝时复制旧验证码。
pub(super) fn copy_verified_pin(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if !guard_copy_ready(view, cx) {
        return;
    }
    let latest_pin = view.bridge.local_temporary_pin();
    view.temporary_pin = latest_pin.clone();
    if !is_valid_temporary_pin(&latest_pin) {
        view.show_notice(
            NoticeKind::Info,
            crate::i18n::t("console.assist_local.credential_not_ready"),
            cx,
        );
        return;
    }
    view.copy_text(
        &latest_pin,
        crate::i18n::t("console.assist_local.copied_pin_notice"),
        cx,
    );
}

/// 校验委派服务与票据/临时验证码均就绪后组合复制分享口令，杜绝陈旧凭证混入剪贴板。
pub(super) fn copy_verified_share_bundle(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if !guard_copy_ready(view, cx) {
        return;
    }
    let latest = view.bridge.local_share_ticket();
    view.share_ticket = latest.clone();
    let latest_pin = view.bridge.local_temporary_pin();
    view.temporary_pin = latest_pin.clone();
    if !is_valid_share_ticket(&latest) || !is_valid_temporary_pin(&latest_pin) {
        view.show_notice(
            NoticeKind::Info,
            crate::i18n::t("console.assist_local.credential_not_ready"),
            cx,
        );
        return;
    }
    let bundle = crate::i18n::tf(
        "console.assist_local.share_bundle_text",
        &[("ticket", &latest), ("pin", &format_pin(&latest_pin))],
    );
    view.copy_text(
        &bundle,
        crate::i18n::t("console.assist_local.copied_share_bundle_notice"),
        cx,
    );
}

/// 打开缺失系统权限对应的系统设置面板，并立即刷新本机权限巡检快照。
pub(super) fn open_permission_settings(
    view: &mut MainConsoleView,
    primary_perm: &str,
    cx: &mut Context<MainConsoleView>,
) {
    match view.bridge.open_permission_settings(primary_perm) {
        Ok(()) => {
            view.permission_state = view.bridge.platform_permission_state();
            view.show_notice(NoticeKind::Info, permission_settings_opened_notice(), cx);
        }
        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
    }
}

/// 从左卡「本机协助凭证」直达「设置 → 安全」分页，同步安全分页快照并在需要时聚焦无人值守密码输入框。
pub(super) fn open_security_settings_tab(
    view: &mut MainConsoleView,
    focus_password_input: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    view.active_modal = None;
    view.pending_root_focus = !focus_password_input;
    view.update_status = view.bridge.update_status();
    view.settings_tab = SettingsTab::Security;
    view.select_nav(ConsoleNav::Settings, cx);
    view.sync_security_tab_snapshot();
    if focus_password_input {
        let input_focus = view.unattended_password_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
    }
}

/// 切换「允许外部接入」并落盘；保存失败时自动回滚至持久化值并反馈错误。
pub(super) fn toggle_allow_incoming_assist(
    view: &mut MainConsoleView,
    next: bool,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.commit_settings_change(
        |draft| draft.access_policy.allow_incoming = next,
        window,
        cx,
    ) {
        let msg = if next {
            crate::i18n::t("console.assist_local.incoming_enabled_notice")
        } else {
            crate::i18n::t("console.assist_local.incoming_paused_notice")
        };
        view.show_notice(NoticeKind::Info, msg, cx);
    } else {
        let err = view
            .last_settings_error()
            .unwrap_or(crate::i18n::t("console.assist_local.save_settings_failed"))
            .to_owned();
        view.settings_draft.access_policy.allow_incoming =
            view.bridge.settings().access_policy.allow_incoming;
        view.show_notice(
            NoticeKind::Error,
            crate::i18n::tf("console.assist_local.toggle_failed", &[("err", &err)]),
            cx,
        );
    }
}

/// 在后台线程刷新 6 位临时验证码，内置防重入与委派就绪度守卫避免无效请求或状态撕裂。
pub(super) fn refresh_temporary_pin_async(view: &mut MainConsoleView, cx: &mut Context<MainConsoleView>) {
    if view.pin_refresh_busy || !guard_copy_ready(view, cx) {
        return;
    }
    view.pin_refresh_busy = true;
    cx.notify();
    let bridge = std::sync::Arc::clone(&view.bridge);
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_executor()
            .spawn(async move { bridge.refresh_temporary_pin() })
            .await;
        let _ = this.update(cx, |view, cx| {
            view.pin_refresh_busy = false;
            match res {
                Ok(pin) => {
                    view.temporary_pin = pin;
                    view.show_notice(
                        NoticeKind::Success,
                        crate::i18n::t("console.assist_local.pin_refreshed_notice"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            }
        });
    })
    .detach();
}
