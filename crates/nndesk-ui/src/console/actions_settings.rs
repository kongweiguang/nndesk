//! 主控制台设置与自定义中继自动保存动作：乐观 revision 保存、扩展界面偏好同步与一键自建中继切换。
//!
//! 拆离自 `console/actions.rs` 以保持单文件 `<500` 行且职责单一。
//!
//! @author kongweiguang

#[path = "actions_hw_codec.rs"]
mod hw_codec;
#[path = "actions_sync_error.rs"]
mod sync_error;

use std::sync::Arc;

use gpui_kit::{Context, Focusable as _, Window};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{DeviceId, TransferId};

use crate::{
    bridge::UiExtraPreferences,
    console::{
        MainConsoleView, NoticeKind, modals::ConsoleModal,
    },
    i18n::{apply_language_preference, t, tf},
    theme::apply_theme_preference,
};

impl MainConsoleView {
    /// 修改核心设置草稿后立即触发乐观 revision 自动保存；返回是否落盘成功。
    ///
    /// 设计约束：仅在持久化返回 `Ok(saved)` 后才调用 `apply_theme_preference` 更新全局主题，
    /// 彻底杜绝保存失败时界面外观已漂移却伴随错误告警的视觉/状态分裂。
    pub(crate) fn commit_settings_change(
        &mut self,
        mutator: impl FnOnce(&mut AppSettings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut next = self.settings_draft.clone();
        mutator(&mut next);
        self.settings_draft = next.clone();
        let ok = match self
            .bridge
            .save_settings(next, self.settings_committed_revision)
        {
            Ok(saved) => {
                self.settings_committed_revision = saved.revision;
                self.settings_draft = saved;
                apply_theme_preference(
                    self.settings_draft.theme,
                    self.settings_draft.reduce_motion,
                    window.appearance(),
                    cx,
                );
                apply_language_preference(self.settings_draft.language);
                self.node_status = self.bridge.local_node_status();
                self.share_ticket = self.bridge.local_share_ticket();
                self.settings_save_error = None;
                let rev = self.settings_committed_revision.to_string();
                self.settings_status_note = Some(tf(
                    "settings.status.auto_saved_revision",
                    &[("rev", rev.as_str())],
                ));
                true
            }
            Err(err) => {
                if is_delegated_service_sync_error(&err) {
                    self.set_settings_sync_error_for_config(err);
                } else {
                    self.settings_save_error = Some(err);
                }
                self.settings_status_note = None;
                false
            }
        };
        cx.notify();
        ok
    }

    /// 修改扩展界面偏好后立即保存至桥接；返回是否落盘成功，失败时回滚至权威持久化快照并反馈真实原因。
    ///
    /// 成功后重新从桥接读取 `ui_preferences()`，确保本地 UI 不会在硬件开关后台落盘途中因旧快照覆盖而回退。
    pub(crate) fn commit_ui_prefs_change(
        &mut self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
        cx: &mut Context<Self>,
    ) -> bool {
        let mut next = self.bridge.ui_preferences();
        mutator(&mut next);
        let ok = match self.bridge.save_ui_preferences(next) {
            Ok(()) => {
                self.ui_prefs = self.bridge.ui_preferences();
                self.settings_save_error = None;
                self.settings_status_note = Some(t("settings.status.prefs_auto_saved").to_owned());
                true
            }
            Err(err) => {
                self.ui_prefs = self.bridge.ui_preferences();
                self.settings_status_note = None;
                if is_delegated_service_sync_error(&err) {
                    self.set_settings_sync_error_for_config(err);
                } else {
                    self.settings_save_error = Some(err);
                }
                false
            }
        };
        cx.notify();
        ok
    }

    /// 将外部配置修订同步至窗口外观主题与自定义中继输入框（由 `render` 消费 `settings_ui_sync_dirty` 触发）。
    pub(crate) fn sync_settings_ui_with_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        apply_theme_preference(
            self.settings_draft.theme,
            self.settings_draft.reduce_motion,
            window.appearance(),
            cx,
        );
        apply_language_preference(self.settings_draft.language);
        match &self.settings_draft.relay_policy {
            RelayPolicy::Custom(urls) => {
                self.editing_custom_relay = true;
                let joined = urls.join(", ");
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(joined, window, cx);
                });
            }
            _ => {
                self.editing_custom_relay = false;
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
            }
        }
    }

    /// 将持久化后的 `AppSettings` 同步回草稿、修订号与自定义中继输入框。
    pub(crate) fn sync_settings_from_saved(
        &mut self,
        saved: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_committed_revision = saved.revision;
        match &saved.relay_policy {
            RelayPolicy::Custom(urls) => {
                self.editing_custom_relay = true;
                let joined = urls.join(", ");
                self.custom_relay_input.update(cx, |state, cx| {
                    state.set_value(joined, window, cx);
                });
            }
            _ => {
                self.editing_custom_relay = false;
            }
        }
        self.settings_draft = saved;
        apply_language_preference(self.settings_draft.language);
        self.node_status = self.bridge.local_node_status();
        self.share_ticket = self.bridge.local_share_ticket();
        self.settings_save_error = None;
        cx.notify();
    }

    /// 非阻塞一键切换至自建私有中继：在后台线程调用桥接并同步刷新设置草稿与自定义中继输入框。
    pub(crate) fn apply_custom_relay_async(
        &mut self,
        relay_url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = relay_url.trim().to_owned();
        if trimmed.is_empty() || self.relay_switch_busy {
            return;
        }
        self.relay_switch_busy = true;
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        let target_for_bg = trimmed.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.apply_custom_relay(&target_for_bg) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.relay_switch_busy = false;
                match result {
                    Ok(saved) => {
                        view.sync_settings_from_saved(saved, window, cx);
                        let rev = view.settings_committed_revision.to_string();
                        view.settings_status_note = Some(tf(
                            "settings.network.switched_relay_note",
                            &[("rev", rev.as_str())],
                        ));
                        view.show_notice(
                            NoticeKind::Success,
                            tf(
                                "settings.network.switched_relay_notice",
                                &[("url", trimmed.as_str())],
                            ),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        if is_delegated_service_sync_error(&err) {
                            view.set_settings_sync_error_for_config(err.clone());
                        } else {
                            view.settings_save_error = Some(err.clone());
                        }
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程执行启用 Windows 后台系统服务（受控 UAC 提权，避免阻塞 GPUI 渲染线程）。
    pub(crate) fn open_rename_local_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_local_busy {
            return;
        }
        let initial = self.settings_draft.device_name.clone();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        self.rename_error = None;
        self.active_modal = Some(ConsoleModal::RenameLocalDevice);
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 在后台执行器校验并提交修改本机名称请求；仅服务端成功后才关闭弹层、同步修订号并刷新快照，失败保留输入与内联错误。
    pub(crate) fn submit_rename_local_device(&mut self, cx: &mut Context<Self>) {
        if self.rename_local_busy {
            return;
        }
        let next_name = self.rename_device_input.read(cx).value().trim().to_string();
        if next_name.is_empty() {
            self.rename_error = Some(t("settings.general.rename_empty_error").to_owned());
            cx.notify();
            return;
        }
        self.rename_local_busy = true;
        self.rename_error = None;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.rename_local_device(next_name) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.rename_local_busy = false;
                let same_modal = matches!(
                    view.active_modal.as_ref(),
                    Some(ConsoleModal::RenameLocalDevice)
                );
                match result {
                    Ok(updated) => {
                        view.settings_committed_revision = updated.revision;
                        view.settings_draft = updated.clone();
                        if same_modal {
                            view.close_modal(cx);
                        }
                        view.refresh_snapshots(cx);
                        view.show_notice(
                            NoticeKind::Success,
                            tf(
                                "settings.general.rename_success_notice",
                                &[("name", updated.device_name.as_str())],
                            ),
                            cx,
                        );
                    }
                    Err(err) => {
                        if same_modal {
                            view.rename_error = Some(err);
                            cx.notify();
                        } else {
                            view.show_notice(NoticeKind::Error, err, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// 供组合根或控制台内打开居中端口映射管理模态框，按设备严格加载映射规则（保留旧方法名完全兼容）。
    pub fn open_port_forward_drawer_for(
        &mut self,
        device_id: Option<DeviceId>,
        cx: &mut Context<Self>,
    ) {
        self.open_port_forward_modal_for(device_id, cx);
    }

    /// 打开指定设备的居中端口映射管理模态框并同步刷新规则列表。
    pub fn open_port_forward_modal_for(
        &mut self,
        device_id: Option<DeviceId>,
        cx: &mut Context<Self>,
    ) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.file_drawer_open = false;
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.port_forward_drawer_device_id = resolved;
        self.active_modal = Some(ConsoleModal::PortForward {
            device_id: resolved,
        });
        self.defer_port_forward_modal_focus();
        self.port_forward_error = None;
        self.refresh_port_forward_rules_for(resolved);
        cx.notify();
    }

    /// 在后台线程取消进行中的文件传输并刷新任务列表。
    pub(crate) fn cancel_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.confirming_cancel_transfer = None;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .cancel_transfer(transfer_id)
                        .map(|()| bridge.transfers())
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(transfers) => {
                    view.transfers = transfers;
                    view.show_notice(
                        NoticeKind::Info,
                        t("settings.transfer.cancelled_notice"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程重试失败或取消的文件传输任务并刷新任务列表。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, t("settings.transfer.retrying_notice"), cx);
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .retry_transfer(transfer_id)
                        .map(|_| bridge.transfers())
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(transfers) => {
                    view.transfers = transfers;
                    view.show_notice(
                        NoticeKind::Success,
                        t("settings.transfer.requeued_notice"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }
}

/// 判断错误文本是否属于用户主动取消 UAC 提权（兼容中英文）。
pub(super) fn is_user_cancelled_message(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    err.contains("取消") || lower.contains("cancelled") || lower.contains("canceled")
}

/// 判断错误是否属于委派后台系统服务同步/连接失败而非本地偏好落盘失败（兼容中英文）。
fn is_delegated_service_sync_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    err.contains("系统服务")
        || err.starts_with("同步「")
        || lower.contains("system service")
        || lower.starts_with("failed to sync ")
}

/// 判断当前中继策略是否已启用指定自建中继地址（忽略首尾空白与末尾斜杠及大小写差异）。
pub fn relay_policy_matches_url(policy: &RelayPolicy, relay_url: &str) -> bool {
    let target = relay_url.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    match policy {
        RelayPolicy::Custom(urls) => urls.iter().any(|item| {
            item.trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(target)
        }),
        RelayPolicy::DefaultN0 | RelayPolicy::Disabled => false,
    }
}
