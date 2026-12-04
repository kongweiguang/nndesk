//! 主控制台设置与自定义中继自动保存动作：乐观 revision 保存、扩展界面偏好同步与一键自建中继切换。
//!
//! 拆离自 `console/actions.rs` 以保持单文件 `<500` 行且职责单一。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, Window};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};

use crate::{
    bridge::UiExtraPreferences,
    console::{MainConsoleView, NoticeKind},
    theme::apply_theme_preference,
};

impl MainConsoleView {
    /// 修改核心设置草稿后立即触发乐观 revision 自动保存；失败时保留草稿并在固定提示区告警。
    pub(crate) fn commit_settings_change(
        &mut self,
        mutator: impl FnOnce(&mut AppSettings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.settings_draft.clone();
        mutator(&mut next);
        self.settings_draft = next.clone();
        apply_theme_preference(
            self.settings_draft.theme,
            self.settings_draft.reduce_motion,
            window.appearance(),
            cx,
        );
        match self
            .bridge
            .save_settings(next, self.settings_committed_revision)
        {
            Ok(saved) => {
                self.settings_committed_revision = saved.revision;
                self.settings_draft = saved;
                self.node_status = self.bridge.local_node_status();
                self.share_ticket = self.bridge.local_share_ticket();
                self.settings_save_error = None;
                self.settings_status_note = Some(format!(
                    "已自动保存（修订号 #{}）",
                    self.settings_committed_revision
                ));
            }
            Err(err) => {
                self.settings_save_error = Some(err);
                self.settings_status_note = None;
            }
        }
        cx.notify();
    }

    /// 修改扩展界面偏好后立即保存至桥接，失败时回滚至持久化快照并反馈真实原因。
    pub(crate) fn commit_ui_prefs_change(
        &mut self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
        cx: &mut Context<Self>,
    ) {
        let previous = self.ui_prefs.clone();
        let mut next = previous.clone();
        mutator(&mut next);
        match self.bridge.save_ui_preferences(next.clone()) {
            Ok(()) => {
                self.ui_prefs = next;
                self.settings_save_error = None;
                self.settings_status_note = Some("已自动保存偏好设置".to_owned());
            }
            Err(err) => {
                self.ui_prefs = previous;
                self.settings_save_error = Some(err);
                self.settings_status_note = None;
            }
        }
        cx.notify();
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
                        view.settings_status_note = Some(format!(
                            "已切换至自建中继（修订号 #{}）",
                            view.settings_committed_revision
                        ));
                        view.show_notice(
                            NoticeKind::Success,
                            format!("已切换并启用自建中继：{trimmed}"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.settings_save_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }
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
