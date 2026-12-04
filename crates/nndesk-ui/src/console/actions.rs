//! 主控制台业务动作与状态协调方法：导航切换、快照刷新、设置与界面偏好自动保存、会话发起与文件传输操作。
//!
//! 拆分自 `console/mod.rs` 以保持视图定义与业务编排清晰高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{Context, Window};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{AccessMode, Device, DeviceId, StreamProfile, TransferId};

use crate::{
    bridge::{SessionLaunchRequest, UiExtraPreferences},
    console::{ConsoleNav, ConsoleNotice, MainConsoleView, NoticeKind},
    theme::apply_theme_preference,
};

impl MainConsoleView {
    /// 静默刷新设备、mDNS 发现、系统权限状态、最新本机协助票据/PIN、设置修订号、账号、应用更新与文件传输快照，遵循无抖动原则绝不插入临时加载占位。
    pub fn refresh_snapshots(&mut self, cx: &mut Context<Self>) {
        self.node_status = self.bridge.local_node_status();
        self.permission_state = self.bridge.platform_permission_state();
        self.share_ticket = self.bridge.local_share_ticket();
        self.temporary_pin = self.bridge.local_temporary_pin();
        let persisted_settings = self.bridge.settings();
        if persisted_settings.revision != self.settings_committed_revision {
            self.settings_committed_revision = persisted_settings.revision;
            self.allow_remote_assist = persisted_settings.access_policy.allow_incoming;
            self.settings_draft = persisted_settings;
        }
        self.devices = self.bridge.devices();
        self.lan_peers = self.bridge.discovered_lan_peers();
        self.transfers = self.bridge.transfers();
        self.port_forward_rules = self.bridge.port_forward_rules();
        self.account_snapshot = self.bridge.account_snapshot();
        self.update_status = self.bridge.update_status();
        if let ConsoleNav::Device(id) = self.active_nav
            && !self.devices.iter().any(|item| item.id == id)
        {
            self.active_nav = self
                .devices
                .first()
                .map(|device| ConsoleNav::Device(device.id))
                .unwrap_or(ConsoleNav::QuickAssist);
        }
        cx.notify();
    }

    /// 切换导航目标并收起残留的设备上下文浮层与右侧抽屉；进入账号或设置前记住原页面便于顶部按钮二次切回。
    pub(crate) fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
        let is_top_panel = matches!(nav, ConsoleNav::Settings | ConsoleNav::Account);
        if !is_top_panel {
            self.last_non_settings_nav = nav;
        } else if !matches!(self.active_nav, ConsoleNav::Settings | ConsoleNav::Account) {
            self.last_non_settings_nav = self.active_nav;
        }
        self.active_nav = nav;
        if nav == ConsoleNav::QuickAssist {
            self.permission_state = self.bridge.platform_permission_state();
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.file_drawer_open = false;
        self.port_forward_drawer_open = false;
        cx.notify();
    }

    /// 顶部账号图标切换：非账号页时进入「账号与同步」，已在账号页时切回先前页面。
    pub(crate) fn toggle_account_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Account {
            let fallback = self.last_non_settings_nav;
            self.select_nav(fallback, cx);
        } else {
            self.account_snapshot = self.bridge.account_snapshot();
            self.select_nav(ConsoleNav::Account, cx);
        }
    }

    /// 顶部设置图标切换：非设置页时进入 4 分页设置并同步更新状态快照，已在设置页时切回先前页面。
    pub(crate) fn toggle_settings_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Settings {
            let fallback = self.last_non_settings_nav;
            self.select_nav(fallback, cx);
        } else {
            self.update_status = self.bridge.update_status();
            self.select_nav(ConsoleNav::Settings, cx);
        }
    }

    /// 记录最近一次手动发起远程协助的目标并去重截断（最多保留 6 条），同步调用桥接持久化。
    pub(crate) fn record_recent_assist_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_assist_targets
            .retain(|item| !item.eq_ignore_ascii_case(trimmed));
        self.recent_assist_targets.insert(0, trimmed.to_owned());
        self.recent_assist_targets.truncate(6);
        self.persist_recent_assist_targets();
    }

    /// 将当前最近协助记录同步写入桥接持久化端口。
    pub(crate) fn persist_recent_assist_targets(&self) {
        let _ = self
            .bridge
            .save_recent_assist_targets(self.recent_assist_targets.clone());
    }

    /// 返回当前选中的设备引用；当未停留在单设备页时返回 `None`。
    pub(crate) fn selected_device(&self) -> Option<&Device> {
        match self.active_nav {
            ConsoleNav::Device(id) => self.devices.iter().find(|item| item.id == id),
            _ => None,
        }
    }

    /// 展示底部自动淡出的轻提示条，每次展示递增代次防止旧定时器误清后续消息。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some(ConsoleNotice {
            generation,
            kind,
            text: text.into(),
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2800))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .notice
                    .as_ref()
                    .is_some_and(|item| item.generation == generation)
                {
                    view.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 复制文本到剪贴板并反馈结果，不伪造复制成功态。
    pub(crate) fn copy_text(
        &mut self,
        text: &str,
        success_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.copy_to_clipboard(text) {
            Ok(()) => self.show_notice(NoticeKind::Success, success_message, cx),
            Err(err) => self.show_notice(NoticeKind::Error, format!("复制失败：{err}"), cx),
        }
    }

    /// 按设备与指定模式/画质发起远程桌面连接。
    pub(crate) fn launch_device_session(
        &mut self,
        device_id: DeviceId,
        access_mode: AccessMode,
        profile: StreamProfile,
        preferred_display_id: Option<u16>,
        cx: &mut Context<Self>,
    ) {
        let Some(device) = self
            .devices
            .iter()
            .find(|item| item.id == device_id)
            .cloned()
        else {
            self.show_notice(NoticeKind::Error, "未找到目标设备", cx);
            return;
        };
        let req = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode,
            profile,
            preferred_display_id,
        };
        match self.bridge.open_session(req) {
            Ok(()) => {
                let mode_text = match access_mode {
                    AccessMode::FullControl => "远控会话",
                    AccessMode::ViewOnly => "观看模式会话",
                };
                self.show_notice(
                    NoticeKind::Success,
                    format!("正在打开 {} 的{}", device.name, mode_text),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 优先拉起独立双栏文件传输窗口；仅当桥接层尚未接入独立窗口时回退到右侧文件传输抽屉。
    pub(crate) fn open_file_transfer_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.device_menu_open = false;
        self.more_actions_open = false;
        match self.bridge.open_file_transfer_window(device_id) {
            Ok(()) => {
                cx.notify();
            }
            Err(err) if err.contains("尚未接入独立文件传输窗口") => {
                self.open_file_drawer(device_id, cx);
            }
            Err(err) => {
                self.show_notice(NoticeKind::Error, err, cx);
            }
        }
    }

    /// 打开指定设备对应的右侧文件传输抽屉并同步最新任务快照（与端口映射抽屉互斥）。
    pub(crate) fn open_file_drawer(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.open_file_drawer_for(Some(device_id), cx);
    }

    /// 供组合根（如远控会话窗跨窗跳转）或控制台内打开文件传输抽屉，可选指定目标设备。
    pub fn open_file_drawer_for(&mut self, device_id: Option<DeviceId>, cx: &mut Context<Self>) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.port_forward_drawer_open = false;
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.file_drawer_device_id = resolved;
        self.file_drawer_open = true;
        self.pending_root_focus = true;
        self.transfers = self.bridge.transfers();
        cx.notify();
    }

    /// 关闭文件传输抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_file_drawer(&mut self, cx: &mut Context<Self>) {
        self.file_drawer_open = false;
        self.pending_root_focus = true;
        cx.notify();
    }

    /// 供组合根（如远控会话窗跨窗跳转）或控制台内打开端口映射管理抽屉，可选指定目标设备。
    pub fn open_port_forward_drawer_for(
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
        self.port_forward_drawer_open = true;
        self.pending_root_focus = true;
        self.port_forward_error = None;
        self.port_forward_rules = self.bridge.port_forward_rules();
        cx.notify();
    }

    /// 关闭端口映射管理抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_port_forward_drawer(&mut self, cx: &mut Context<Self>) {
        self.port_forward_drawer_open = false;
        self.port_forward_error = None;
        self.pending_root_focus = true;
        cx.notify();
    }

    /// 取消进行中的文件传输并刷新任务列表。
    pub(crate) fn cancel_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        match self.bridge.cancel_transfer(transfer_id) {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(NoticeKind::Info, "已取消文件传输任务", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 在后台线程重试失败或取消的文件传输任务并刷新任务列表，避免远端拨号与 RPC 阻塞 GPUI 主渲染线程。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, "正在重试传输…", cx);

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .retry_transfer(transfer_id)
                        .map(|_| bridge.transfers())
                })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(transfers) => {
                    view.transfers = transfers;
                    view.show_notice(NoticeKind::Success, "已重新加入传输队列", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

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

    /// 将持久化后的 `AppSettings` 同步回草稿、修订号与自定义中继输入框（确保登录自动切中继后界面立刻一致）。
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
