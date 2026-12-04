//! 主控制台业务动作与状态协调方法：导航切换、快照刷新、无阻塞终端/文件传输/端口映射调度。
//!
//! 设置自动保存与自定义中继切换拆分至 `console/actions_settings.rs`，保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::Context;
use nndesk_domain::{AccessMode, Device, DeviceId, StreamProfile, TransferId};
use uuid::Uuid;

pub use super::actions_settings::relay_policy_matches_url;
use crate::{
    bridge::SessionLaunchRequest,
    console::{ConsoleNav, ConsoleNotice, MainConsoleView, NoticeKind},
};

impl MainConsoleView {
    /// 静默刷新设备、mDNS 发现、权限状态、协助票据/PIN、设置修订号、账号、更新与文件/端口快照。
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
        let pf_target = self
            .port_forward_drawer_device_id
            .or_else(|| self.selected_device().map(|d| d.id));
        self.refresh_port_forward_rules_for(pf_target);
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

    /// 按指定设备 ID 刷新端口映射规则列表（未指定时回退全局规则列表）。
    pub(crate) fn refresh_port_forward_rules_for(&mut self, device_id: Option<DeviceId>) {
        self.port_forward_rules = match device_id {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
    }

    /// 切换导航目标并收起残留的设备上下文浮层与右侧抽屉；进入账号或设置前记住原页面便于二次切回。
    pub fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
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
        self.confirming_cancel_transfer = None;
        cx.notify();
    }

    /// 供会话控制中心「配置快捷键」跨窗直达主控台「设置 → 键盘」分页。
    pub fn open_keyboard_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.settings_tab = crate::console::settings_view::SettingsTab::Keyboard;
        self.select_nav(ConsoleNav::Settings, cx);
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

    /// 在后台线程拉起指定设备的独立原生远程终端窗口（未建链时自动按需建立轻量 Plane 0+3 会话，绝不阻塞 UI）。
    pub(crate) fn open_terminal_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.terminal_opening_for.is_some() {
            return;
        }
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.terminal_opening_for = Some(device_id);
        let target_name = self
            .devices
            .iter()
            .find(|d| d.id == device_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "远端设备".to_owned());
        self.show_notice(
            NoticeKind::Info,
            format!("正在连接 {target_name} 的远程持久化终端…"),
            cx,
        );

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_terminal(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.terminal_opening_for = None;
                match result {
                    Ok(()) => view.show_notice(
                        NoticeKind::Success,
                        format!("已打开 {target_name} 的远程终端窗口"),
                        cx,
                    ),
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 优先异步拉起独立双栏文件传输窗口；仅当桥接层尚未接入独立窗口时回退到右侧文件传输抽屉。
    pub(crate) fn open_file_transfer_for(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.device_menu_open = false;
        self.more_actions_open = false;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.open_file_transfer_window(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(()) => cx.notify(),
                Err(err) if err.contains("尚未接入独立文件传输窗口") => {
                    view.open_file_drawer(device_id, cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 打开指定设备对应的右侧文件传输抽屉并启动进度刷新轮询。
    pub(crate) fn open_file_drawer(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        self.open_file_drawer_for(Some(device_id), cx);
    }

    /// 供组合根或控制台内打开文件传输抽屉，可选指定目标设备并在打开期间刷新流式进度。
    pub fn open_file_drawer_for(&mut self, device_id: Option<DeviceId>, cx: &mut Context<Self>) {
        let resolved = device_id
            .or_else(|| self.selected_device().map(|device| device.id))
            .or_else(|| self.devices.first().map(|device| device.id));
        self.port_forward_drawer_open = false;
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.confirming_cancel_transfer = None;
        self.file_drawer_device_id = resolved;
        let was_open = self.file_drawer_open;
        self.file_drawer_open = true;
        self.pending_root_focus = true;
        self.transfers = self.bridge.transfers();
        if !was_open {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(450))
                        .await;
                    let keep_polling = this
                        .update(cx, |view, cx| {
                            if !view.file_drawer_open {
                                return false;
                            }
                            let next = view.bridge.transfers();
                            if next != view.transfers {
                                view.transfers = next;
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep_polling {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// 关闭文件传输抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_file_drawer(&mut self, cx: &mut Context<Self>) {
        self.file_drawer_open = false;
        self.confirming_cancel_transfer = None;
        self.pending_root_focus = true;
        cx.notify();
    }

    /// 供组合根或控制台内打开端口映射管理抽屉，按设备严格加载映射规则。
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
        self.refresh_port_forward_rules_for(resolved);
        cx.notify();
    }

    /// 关闭端口映射管理抽屉并将键盘焦点安全交还控制台根节点。
    pub(crate) fn close_port_forward_drawer(&mut self, cx: &mut Context<Self>) {
        self.port_forward_drawer_open = false;
        self.port_forward_error = None;
        self.pending_root_focus = true;
        cx.notify();
    }

    /// 在后台线程启停指定端口映射规则，避免远端隧道启停阻塞 UI。
    pub(crate) fn toggle_port_forward_rule_async(
        &mut self,
        device_id: DeviceId,
        rule_id: Uuid,
        next_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge.toggle_port_forward_rule(device_id, rule_id, next_enabled)?;
                    Ok::<_, String>(bridge.port_forward_rules_for(device_id))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok(rules) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.show_notice(
                            NoticeKind::Info,
                            if next_enabled {
                                "端口映射隧道已启动"
                            } else {
                                "端口映射隧道已停止"
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程移除指定端口映射规则。
    pub(crate) fn remove_port_forward_rule_async(
        &mut self,
        device_id: Option<DeviceId>,
        rule_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge.remove_port_forward_rule(rule_id)?;
                    Ok::<_, String>(match device_id {
                        Some(id) => bridge.port_forward_rules_for(id),
                        None => bridge.port_forward_rules(),
                    })
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok(rules) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.show_notice(NoticeKind::Info, "已移除端口映射规则", cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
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
                    view.show_notice(NoticeKind::Info, "已取消文件传输任务", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程重试失败或取消的文件传输任务并刷新任务列表。
    pub(crate) fn retry_transfer(&mut self, transfer_id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, "正在重试传输…", cx);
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
                    view.show_notice(NoticeKind::Success, "已重新加入传输队列", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }
}
