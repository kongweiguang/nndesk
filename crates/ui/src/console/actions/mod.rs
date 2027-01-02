//! 主控制台业务动作与状态协调方法：导航切换、快照刷新、无阻塞终端/文件传输/端口映射调度。
//!
//! 设置自动保存与自定义中继切换拆分至 `console/actions_settings.rs`，保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

mod launch;
mod refresh;

use gpui_kit::Context;
use nndesk_proto::{Device, DeviceId, DeviceInfoItem};

pub use super::actions_settings::relay_policy_matches_url;
use crate::console::{
    CONSOLE_NOTICE_DURATION, ConsoleNav, ConsoleNotice, MainConsoleView, NoticeKind,
    console_notice_should_expire, controlled_view::controlled_view_open_target,
};

/// 判断当前导航目标在最新设备与只读设备列表快照中是否仍然有效。
///
/// 账号切换、退出登录或设备解绑后可据此安全回退，避免停留在已消失的设备页上。
pub fn console_nav_target_exists(
    nav: &ConsoleNav,
    devices: &[Device],
    more_devices: &[DeviceInfoItem],
) -> bool {
    match nav {
        ConsoleNav::Device(id) => devices.iter().any(|device| device.id == *id),
        ConsoleNav::DeviceInfo(endpoint_id) => more_devices
            .iter()
            .any(|item| &item.endpoint_id == endpoint_id),
        _ => true,
    }
}

/// 解析退出设置/账号/被控页或目标失效时的安全回退页：优先保留仍有效的非设置页，
/// 其次回退首台可操作设备，再退到「快速连接」。
pub fn resolve_console_fallback_nav(
    last_non_settings_nav: &ConsoleNav,
    devices: &[Device],
    more_devices: &[DeviceInfoItem],
) -> ConsoleNav {
    match last_non_settings_nav {
        ConsoleNav::Device(id) if devices.iter().any(|device| device.id == *id) => {
            ConsoleNav::Device(*id)
        }
        ConsoleNav::DeviceInfo(endpoint_id)
            if more_devices
                .iter()
                .any(|item| &item.endpoint_id == endpoint_id) =>
        {
            ConsoleNav::DeviceInfo(endpoint_id.clone())
        }
        ConsoleNav::QuickAssist => ConsoleNav::QuickAssist,
        _ => devices
            .first()
            .map(|device| ConsoleNav::Device(device.id))
            .unwrap_or(ConsoleNav::QuickAssist),
    }
}

/// 统一清理主控台切换导航时必须关闭的全部瞬态模态弹层、设备菜单与抽屉标志（纯函数，供测试锁死防残留契约）。
pub fn clear_transient_overlays_for_nav<M>(
    active_modal: &mut Option<M>,
    device_menu_open: &mut bool,
    more_actions_open: &mut bool,
    file_drawer_open: &mut bool,
) {
    *active_modal = None;
    *device_menu_open = false;
    *more_actions_open = false;
    *file_drawer_open = false;
}

impl MainConsoleView {
    /// 解析退出「设置 / 账号 / 本机被控中」后的安全回退页面（设备或只读条目失效时自动回落首台设备或「快速连接」）。
    pub(crate) fn resolve_fallback_nav(&self) -> ConsoleNav {
        resolve_console_fallback_nav(
            &self.last_non_settings_nav,
            &self.devices,
            &self.more_devices,
        )
    }

    /// 静默刷新设备、mDNS 发现、入站被控会话、权限状态、协助票据/PIN、设置修订号、账号、更新与文件/端口快照。
    ///
    /// 设计约束：逐项做变更比对（diff-gate），仅当至少一项展示态数据发生实质变化时才调用 `cx.notify()`，
    /// 杜绝后台常驻主控台窗口在无变化轮询周期内反复触发 Metal/DX12 GPU 重绘。
    pub(crate) fn refresh_port_forward_rules_for(&mut self, device_id: Option<DeviceId>) {
        self.port_forward_rules = match device_id {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
    }

    /// 切换导航目标并收起残留的设备上下文浮层与右侧抽屉；进入账号、设置或被控页前记住原页面便于二次切回。
    pub fn select_nav(&mut self, nav: ConsoleNav, cx: &mut Context<Self>) {
        if self.active_nav != nav {
            self.device_info_ui.reset();
        }
        let is_transient = matches!(
            nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        );
        if !is_transient {
            self.last_non_settings_nav = nav.clone();
        } else if !matches!(
            self.active_nav,
            ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
        ) {
            self.last_non_settings_nav = self.active_nav.clone();
        }
        self.active_nav = nav;
        if self.active_nav == ConsoleNav::QuickAssist {
            self.permission_state = self.bridge.platform_permission_state();
        } else if self.active_nav == ConsoleNav::Settings {
            if self.settings_tab == crate::console::settings_view::SettingsTab::Security {
                self.sync_security_tab_snapshot();
            }
            if self.peripheral_driver_busy.is_none() {
                self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
                self.driver_selects_dirty = true;
                if self.settings_tab == crate::console::settings_view::SettingsTab::Drivers {
                    self.pending_driver_silent_refresh = true;
                }
            }
        }
        if self.is_viewing_about_settings() && self.update_panel.is_open() {
            self.update_panel.dismiss(&self.update_status);
        }
        clear_transient_overlays_for_nav(
            &mut self.active_modal,
            &mut self.device_menu_open,
            &mut self.more_actions_open,
            &mut self.file_drawer_open,
        );
        self.rename_error = None;
        self.wol_error = None;
        self.picker = Default::default();
        self.app_return_focus = None;
        self.port_forward_error = None;
        self.confirming_cancel_transfer = None;
        cx.notify();
    }

    /// 供会话控制中心「配置快捷键」跨窗直达主控台「设置 → 键盘」分页，同时收起残留弹窗并归还控制台焦点。
    pub fn open_keyboard_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.settings_tab = crate::console::settings_view::SettingsTab::Keyboard;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 从系统托盘或侧栏详情入口打开「本机被控中」页，并忽略会话已结束后的过期事件。
    pub fn open_being_controlled_view(&mut self, cx: &mut Context<Self>) {
        self.incoming_controllers = self.bridge.incoming_controllers();
        let fallback = self.resolve_fallback_nav();
        let target = controlled_view_open_target(
            !self.incoming_controllers.is_empty(),
            self.active_nav.clone(),
            fallback,
        );
        self.controlled_view_dismissed = false;
        if self.incoming_controllers.is_empty() {
            if let Some(nav) = target {
                self.select_nav(nav, cx);
            }
            self.show_notice(
                NoticeKind::Info,
                crate::i18n::t("console.actions.incoming_ended"),
                cx,
            );
            return;
        }

        self.active_modal = None;
        self.pending_root_focus = true;
        if let Some(nav) = target {
            self.select_nav(nav, cx);
        }
    }

    /// 顶部账号图标切换：非账号页时进入「账号与同步」，已在账号页时切回先前页面。
    pub(crate) fn toggle_account_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Account {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.account_snapshot = self.bridge.account_snapshot();
            self.select_nav(ConsoleNav::Account, cx);
        }
    }

    /// 顶部标题栏设置入口切换：非设置页时进入 6 分页设置并同步更新状态快照，已在设置页时切回先前页面。
    pub(crate) fn toggle_settings_nav(&mut self, cx: &mut Context<Self>) {
        if self.active_nav == ConsoleNav::Settings {
            let fallback = self.resolve_fallback_nav();
            self.select_nav(fallback, cx);
        } else {
            self.update_status = self.bridge.update_status();
            if self.peripheral_driver_busy.is_none() {
                self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
                self.driver_selects_dirty = true;
            }
            self.select_nav(ConsoleNav::Settings, cx);
        }
    }

    /// 判断当前主视图是否正停留在「设置 → 关于」完整更新卡片页（此时抑制右下角小浮层自动重复弹出）。
    pub(crate) fn is_viewing_about_settings(&self) -> bool {
        self.active_nav == ConsoleNav::Settings
            && self.settings_tab == crate::console::settings_view::SettingsTab::About
    }

    /// 响应标题栏按需「更新」图标点击：刷新更新快照并切换右下角非阻塞更新浮层的展开/收起。
    pub(crate) fn toggle_update_panel_from_titlebar(&mut self, cx: &mut Context<Self>) {
        self.update_status = self.bridge.update_status();
        self.update_panel.toggle_from_titlebar(&self.update_status);
        cx.notify();
    }

    /// 点击更新浮层「稍后 / 后台下载 / ×」或按 `Esc` 收起当前阶段浮层，保留顶栏更新图标以便随时再次点开。
    pub(crate) fn dismiss_update_panel(&mut self, cx: &mut Context<Self>) {
        self.update_panel.dismiss(&self.update_status);
        cx.notify();
    }

    /// 从轻量更新浮层点击「更新详情」直达主控台「设置 → 关于」完整应用更新卡片，并收起右下角浮层避免双卡片重叠。
    pub fn open_about_settings_tab(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.pending_root_focus = true;
        self.update_status = self.bridge.update_status();
        self.update_panel.dismiss(&self.update_status);
        self.settings_tab = crate::console::settings_view::SettingsTab::About;
        self.select_nav(ConsoleNav::Settings, cx);
    }

    /// 记录最近一次手动发起远程协助的目标并按对端 `EndpointIdentity` 保序去重（最多保留 6 条），同步持久化。
    pub(crate) fn record_recent_assist_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_key = extract_recent_endpoint_key(trimmed);
        self.recent_assist_targets.retain(|existing| {
            if let (Some(a), Some(b)) = (&target_key, extract_recent_endpoint_key(existing)) {
                a != &b
            } else {
                !existing.eq_ignore_ascii_case(trimmed)
            }
        });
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
        match &self.active_nav {
            ConsoleNav::Device(id) => self.devices.iter().find(|item| item.id == *id),
            _ => None,
        }
    }

    /// 供入站远控异步完成回执显示轻提示，供桌面编排层报告真实完成状态。
    pub fn show_incoming_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.show_notice(kind, text, cx);
    }

    /// 展示底部轻提示条：普通/成功提示按代次自动过期；错误提示通过 `ToastHost` 策略强制粘滞直到用户关闭。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        let severity = match kind {
            NoticeKind::Info => kong_gpui_primitives::ToastSeverity::Info,
            NoticeKind::Success => kong_gpui_primitives::ToastSeverity::Success,
            NoticeKind::Error => kong_gpui_primitives::ToastSeverity::Error,
        };
        let item = kong_gpui_primitives::ToastItem::new(severity, text.clone())
            .timeout(CONSOLE_NOTICE_DURATION);
        let should_autohide = item.effective_autohide();
        let _ = self.toast_host.register_dedupe(&item);
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some(ConsoleNotice {
            generation,
            kind,
            text,
        });
        if should_autohide {
            let delay = item
                .effective_timeout(CONSOLE_NOTICE_DURATION)
                .unwrap_or(CONSOLE_NOTICE_DURATION);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |view, cx| {
                    if console_notice_should_expire(view.notice.as_ref(), generation) {
                        view.notice = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// 手动关闭当前底部轻提示（尤其是粘滞错误提示）。
    pub(crate) fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        if self.notice.take().is_some() {
            self.toast_host.clear_keys();
            cx.notify();
        }
    }

    /// 复制只读设备信息页文本并在剪贴板真正成功后触发代次感知的短暂行内「已复制」反馈。
    pub(crate) fn copy_device_info_text(
        &mut self,
        target_key: String,
        text: &str,
        success_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.copy_text(text, success_message, cx) {
            return false;
        }
        let generation = self.device_info_ui.mark_copied(target_key);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(crate::console::device_info_model::DEVICE_INFO_COPY_FEEDBACK_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.device_info_ui.clear_copied_if(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    /// 复制文本到剪贴板并反馈结果，返回是否复制成功（严禁伪造成功态）。
    pub(crate) fn copy_text(
        &mut self,
        text: &str,
        success_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.bridge.copy_to_clipboard(text) {
            Ok(()) => {
                self.show_notice(NoticeKind::Success, success_message, cx);
                true
            }
            Err(err) => {
                self.show_notice(
                    NoticeKind::Error,
                    crate::i18n::tf("console.actions.copy_failed", &[("err", &err)]),
                    cx,
                );
                false
            }
        }
    }
}

/// 从 `nnd1:...` 分享票据或裸 `EndpointId` 提取归一化节点标识键，用于最近连接去重。
fn extract_recent_endpoint_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("nnd1:") {
        nndesk_core::ShareTicket::decode(trimmed)
            .ok()
            .map(|t| t.address.endpoint_id.as_str().to_ascii_lowercase())
    } else {
        nndesk_proto::EndpointIdentity::parse(trimmed)
            .ok()
            .map(|ep| ep.as_str().to_ascii_lowercase())
    }
}
