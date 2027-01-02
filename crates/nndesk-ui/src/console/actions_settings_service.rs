//! 主控制台后台系统服务异步启停与重连（自 `actions_settings.rs` 拆离）。
//!
//! @author kongweiguang

use super::SettingsSyncOperation;
use super::actions_settings::is_user_cancelled_message;
use super::settings_host_service::HostServiceActionKind;
use std::sync::Arc;

use gpui_kit::{Context, Window};

use crate::{
    console::{MainConsoleView, NoticeKind},
    i18n::t,
};

impl MainConsoleView {
    pub(crate) fn enable_host_service_async(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_host_service_async(
            HostServiceActionKind::Enable,
            SettingsSyncOperation::EnableHostService,
            window,
            cx,
        );
    }

    /// 在后台线程执行停用并卸载 Windows 后台系统服务（受控 UAC 提权，完成后切回普通单进程模式）。
    pub(crate) fn disable_host_service_async(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_host_service_async(
            HostServiceActionKind::Disable,
            SettingsSyncOperation::DisableHostService,
            window,
            cx,
        );
    }

    /// 启用/停用 Windows 后台系统服务的共用后台调度：用户取消 UAC 仅展示温和提示而不写入持久化同步横幅。
    fn toggle_host_service_async(
        &mut self,
        action_kind: HostServiceActionKind,
        sync_operation: SettingsSyncOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_service_busy.is_some() {
            return;
        }
        self.host_service_busy = Some(action_kind);
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match action_kind {
                        HostServiceActionKind::Enable => bridge.enable_host_service(),
                        HostServiceActionKind::Disable => bridge.disable_host_service(),
                        HostServiceActionKind::RetryConnect => {
                            Err(t("settings.host_service.err_invalid_action").to_owned())
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let restarting =
                    matches!(&result, Ok(msg) if is_host_service_restarting_message(msg));
                if !restarting {
                    view.host_service_busy = None;
                }
                view.host_service_status = view.bridge.host_service_status();
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match result {
                    Ok(msg) => {
                        view.settings_save_error = None;
                        view.complete_settings_sync_operation(sync_operation);
                        view.settings_status_note = Some(msg.clone());
                        view.show_notice(NoticeKind::Success, msg, cx);
                    }
                    Err(err) if is_user_cancelled_message(&err) => {
                        view.show_notice(NoticeKind::Info, err, cx);
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(err.clone(), sync_operation);
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 在后台线程重试后台系统服务 IPC 连接并刷新状态与硬件编解码快照。
    pub(crate) fn retry_host_service_connection_async(&mut self, cx: &mut Context<Self>) {
        if self.host_service_busy.is_some() {
            return;
        }
        self.host_service_busy = Some(HostServiceActionKind::RetryConnect);
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.retry_host_service_connection() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.host_service_busy = None;
                view.host_service_status = view.bridge.host_service_status();
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match result {
                    Ok(_) if view.host_service_status.ipc_online => {
                        view.settings_save_error = None;
                        view.complete_settings_sync_operation(
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.settings_status_note =
                            Some(t("settings.host_service.reconnected_notice").to_owned());
                        view.show_notice(
                            NoticeKind::Success,
                            t("settings.host_service.reconnected_notice"),
                            cx,
                        );
                    }
                    Ok(_) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(
                            t("settings.host_service.not_connected_error").to_owned(),
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.show_notice(
                            NoticeKind::Info,
                            t("settings.host_service.not_connected_notice"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(
                            err.clone(),
                            SettingsSyncOperation::RetryHostService,
                        );
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// 判断启用系统服务成功提示是否表明应用正在重启切换至服务模式（兼容中英文）。
fn is_host_service_restarting_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("正在重启") || lower.contains("restarting")
}

