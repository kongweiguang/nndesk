//! nnDesk 主控制台窗口视图：负责左侧导航、极简设备详情、三段式远程协助、账号同步、6 分页设置与文件传输抽屉编排。
//!
//! 默认尺寸 `980 × 640`（最小 `780 × 520`），精确对齐 `design.md` §2.1 布局，所有色值仅取自 `ThemeTokens`。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    Context, Entity, FocusHandle, Subscription, Window,
    component::{input::InputState, select::SelectState},
    prelude::*,
};
use nndesk_core::ports::{
    storage::AppSettings, system::PlatformPermissionState, transport::DiscoveredLanPeer,
};
use nndesk_proto::{Device, DeviceId, DeviceInfoItem, EndpointIdentity, TransferId};

use crate::bridge::{
    AccountSessionSnapshot, IncomingControllerSession, LocalNodeStatus, PeripheralDriverSnapshot,
    PortForwardRuleView, RegistrationMode, TransferProgressItem, UiAppBridge, UiExtraPreferences,
    UpdateStatusSnapshot,
};

mod account_auth;
mod account_registration;
pub mod account_view;
mod account_view_cards;
pub mod actions;
mod actions_diagnostics;
mod actions_settings;
mod actions_settings_service;
mod actions_wol;
pub use actions_settings::relay_policy_matches_url;
pub mod controlled_view;
pub mod device_detail;
pub mod device_grid;
pub mod device_hero;
mod device_hero_cta;
mod device_info_addrs;
pub mod device_info_model;
pub mod device_info_view;
pub mod file_drawer;
mod init;
mod modals;
mod peer_password_modal;
pub mod port_forward_drawer;
mod port_forward_rules;
pub mod quick_apps;
mod quick_apps_actions;
mod quick_apps_icons;
mod quick_apps_manage;
mod quick_apps_picker;
mod quick_apps_state;
pub mod quick_assist;
mod quick_assist_lan;
mod quick_assist_lan_connect;
pub mod quick_assist_local;
mod quick_assist_recent;
mod render;
mod settings_about;
pub mod settings_drivers;
mod settings_drivers_actions;
mod settings_drivers_format;
mod settings_drivers_install;
mod settings_drivers_view;
pub mod settings_host_service;
pub mod settings_hw_codec;
mod settings_tabs;
mod settings_update;
pub mod settings_view;
pub mod sidebar;
pub mod titlebar;
pub mod update_panel;
mod wol_modal;

/// 主控制台当前激活的目标页签或设备。
///
/// `DeviceInfo` 携带不可共享的 `EndpointIdentity`，因此不再派生 `Copy`，
/// 以只读设备详情页与可操作远端 `Device` 明确区分。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConsoleNav {
    Device(DeviceId),
    DeviceInfo(EndpointIdentity),
    BeingControlled,
    QuickAssist,
    Account,
    Settings,
}

/// 账号页正在执行的后台请求分类，精确驱动对应按钮的加载文案与禁用态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum AccountBusyState {
    #[default]
    Idle,
    Submitting,
    Syncing,
    SigningOut,
}

impl AccountBusyState {
    /// 判断当前是否有任意账号网络请求在途。
    pub(crate) const fn is_busy(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// 控制台底部轻提示条语义级别，不阻塞操作也不引起正文重排。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

/// 控制台非破坏性轻反馈消息载体，带单调代次防止旧定时器提前清空新提示。
#[derive(Clone, Debug)]
pub struct ConsoleNotice {
    pub generation: u64,
    pub kind: NoticeKind,
    pub text: String,
}

/// 控制台轻提示自动消失时长：普通提示复用 2.8s 过期计时；错误提示强制粘滞（不自动消失）。
pub const CONSOLE_NOTICE_DURATION: Duration = Duration::from_millis(2800);

/// 右下角更新浮层显示时，底部轻提示右侧避让距离（等于浮层宽度 360 + 两侧间距 16 + 16）。
pub const CONSOLE_NOTICE_AVOID_UPDATE_PANEL_RIGHT_PX: f32 =
    update_panel::UPDATE_PANEL_WIDTH_PX + 32.0;

/// 判断到期定时器是否仍应清除当前轻提示：
/// 错误级别委托 `kong_gpui_primitives::ToastItem::effective_autohide()` 强制粘滞，绝不自动消失；
/// 其余级别仅当代次匹配时清除，防止旧定时器误清后续新提示。
pub fn console_notice_should_expire(current: Option<&ConsoleNotice>, generation: u64) -> bool {
    current.is_some_and(|item| {
        if item.generation != generation {
            return false;
        }
        let severity = match item.kind {
            NoticeKind::Info => kong_gpui_primitives::ToastSeverity::Info,
            NoticeKind::Success => kong_gpui_primitives::ToastSeverity::Success,
            NoticeKind::Error => kong_gpui_primitives::ToastSeverity::Error,
        };
        kong_gpui_primitives::ToastItem::new(severity, item.text.clone()).effective_autohide()
    })
}

/// 主控制台窗口根视图，面向 `UiAppBridge` 契约维护设备列表、账号状态、草稿与浮层状态。
/// 设置同步错误的操作标识；不同操作的成功回执只能清除自己的错误。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsSyncOperation {
    ConfigRevision(u64),
    EnableHostService,
    DisableHostService,
    RetryHostService,
    ReprobeHardwareCodecs,
}

/// 挂起中的无人值守密码操作元数据，用于区分保存/清除意图及回退策略。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingUnattendedPasswordOp {
    pub(crate) operation_id: u64,
    pub(crate) clearing: bool,
    pub(crate) fallback_to_pin_only: bool,
}

pub struct MainConsoleView {
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) node_status: LocalNodeStatus,
    pub(crate) permission_state: PlatformPermissionState,
    pub(crate) share_ticket: String,
    pub(crate) temporary_pin: String,
    pub(crate) devices: Vec<Device>,
    /// 侧栏「更多」只读设备信息快照（本机与未配对移动端/浏览器/桌面主控端）。
    pub(crate) more_devices: Vec<DeviceInfoItem>,
    /// 只读设备信息页的窗口内瞬态复制反馈与直连地址展开态。
    pub(crate) device_info_ui: device_info_model::DeviceInfoUiState,
    pub(crate) active_session_counts: HashMap<DeviceId, usize>,
    pub(crate) lan_peers: Vec<DiscoveredLanPeer>,
    pub(crate) incoming_controllers: Vec<IncomingControllerSession>,
    pub(crate) controlled_view_dismissed: bool,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) account_snapshot: AccountSessionSnapshot,
    pub(crate) update_status: UpdateStatusSnapshot,
    pub(crate) update_panel: update_panel::UpdatePanelUiState,
    /// 防双击更新请求闸门与在途标志：快照阶段切换或失败返回时自动复位。
    pub(crate) update_action_gate: kong_gpui_primitives::RequestGate,
    pub(crate) update_action_busy: bool,
    pub(crate) host_service_status: crate::bridge::HostServiceStatusSnapshot,
    pub(crate) host_service_busy: Option<settings_host_service::HostServiceActionKind>,
    pub(crate) hardware_codec_status: crate::bridge::HardwareCodecStatusSnapshot,
    pub(crate) hardware_codec_busy: Option<settings_hw_codec::HardwareCodecBusyKind>,
    pub(crate) last_hardware_codec_fault_notice_key:
        Option<settings_hw_codec::HardwareCodecFaultNoticeKey>,
    pub(crate) peripheral_drivers: PeripheralDriverSnapshot,
    pub(crate) peripheral_driver_busy: Option<settings_drivers::DriverBusyState>,
    pub(crate) display_driver_select: Entity<SelectState<Vec<settings_drivers::DriverSelectItem>>>,
    pub(crate) audio_driver_select: Entity<SelectState<Vec<settings_drivers::DriverSelectItem>>>,
    pub(crate) driver_selects_dirty: bool,
    pub(crate) pending_driver_silent_refresh: bool,
    pub(crate) driver_silent_refresh_in_flight: bool,
    pub(crate) driver_snapshot_generation: u64,
    pub(crate) account_register_mode: bool,
    pub(crate) account_registration_mode: RegistrationMode,
    pub(crate) account_policy_probe_generation: u64,
    /// 账号表单编辑修订号，健康探测与登录/注册回调共同使用。
    pub(crate) account_form_revision: u64,
    /// 登录/注册提交代次，旧响应不得清除新提交的 busy 状态。
    pub(crate) account_submit_generation: u64,
    pub(crate) account_last_server_url: String,
    pub(crate) account_invite_error: bool,
    pub(crate) account_busy: AccountBusyState,
    pub(crate) account_error: Option<String>,
    pub(crate) account_username_input: Entity<InputState>,
    pub(crate) account_password_input: Entity<InputState>,
    pub(crate) account_invite_code_input: Entity<InputState>,
    pub(crate) settings_draft: AppSettings,
    pub(crate) settings_committed_revision: u64,
    pub(crate) settings_ui_sync_dirty: bool,
    pub(crate) settings_save_error: Option<String>,
    /// 委派服务同步警告/错误（与本地自动保存失败分离，保存成功时不加「自动保存失败」前缀）。
    pub(crate) settings_sync_error: Option<String>,
    /// 该错误对应的操作标识；配置错误另受 revision 收敛门禁约束。
    pub(crate) settings_sync_error_operation: Option<SettingsSyncOperation>,
    pub(crate) settings_status_note: Option<String>,
    pub(crate) settings_tab: settings_view::SettingsTab,
    pub(crate) ui_prefs: UiExtraPreferences,
    pub(crate) server_url_input: Entity<InputState>,
    pub(crate) server_probe_busy: bool,
    pub(crate) server_probe_note: Option<(bool, String)>,
    pub(crate) probed_relay_url: Option<String>,
    pub(crate) probed_relay_quic_port: Option<u16>,
    pub(crate) relay_switch_busy: bool,
    pub(crate) unattended_password_input: Entity<InputState>,
    /// 本机是否已配置固定无人值守密码（0ms 快照投影，不返回密码明文）。
    pub(crate) unattended_password_configured: bool,
    /// 正在等待最终回执的操作元数据；`None` 表示没有挂起的密码操作。
    pub(crate) unattended_password_pending: Option<PendingUnattendedPasswordOp>,
    pub(crate) unattended_placeholder_dirty: bool,
    pub(crate) next_unattended_password_operation: u64,
    pub(crate) active_nav: ConsoleNav,
    pub(crate) last_non_settings_nav: ConsoleNav,
    pub(crate) my_devices_expanded: bool,
    /// 侧栏「更多」分组默认收起，展开状态仅保存在当前窗口会话内。
    pub(crate) more_devices_expanded: bool,
    /// 重命名/删除/重新绑定等后台提交在途标志，用于禁用重复提交并保持模态打开到服务端确认。
    pub(crate) rename_busy: bool,
    pub(crate) rename_local_busy: bool,
    pub(crate) delete_busy: bool,
    pub(crate) power_busy: bool,
    pub(crate) rebind_busy: bool,
    /// 正在发送 WoL 魔术包的设备，按钮据此禁用并展示真实等待态。
    pub(crate) wake_busy: Option<DeviceId>,
    /// WoL 配置弹层提交在途标志与内联错误，失败时保留草稿便于原地重试。
    pub(crate) wol_busy: bool,
    pub(crate) wol_error: Option<String>,
    pub(crate) wol_mac_input: Entity<InputState>,
    pub(crate) wol_broadcast_input: Entity<InputState>,
    pub(crate) wol_port_input: Entity<InputState>,
    /// 最近连接收藏切换在途的目标键集合，避免等待服务端回执期间乐观翻转或重复点击。
    pub(crate) favorite_pending: HashSet<String>,
    pub(crate) pin_visible: bool,
    pub(crate) pin_refresh_busy: bool,
    pub(crate) recent_assist_targets: Vec<String>,
    pub(crate) hidden_finished_transfers: HashSet<TransferId>,
    pub(crate) device_menu_open: bool,
    pub(crate) more_actions_open: bool,
    pub(crate) active_modal: Option<modals::ConsoleModal>,
    pub(crate) rename_device_input: Entity<InputState>,
    pub(crate) rename_error: Option<String>,
    pub(crate) quick_app_name_input: Entity<InputState>,
    pub(crate) quick_app_path_input: Entity<InputState>,
    quick_app_search: Entity<InputState>,
    app_modal_focus: FocusHandle,
    app_modal_end: FocusHandle,
    app_return_focus: Option<FocusHandle>,
    picker: quick_apps_state::Picker,
    picker_scroll: gpui_kit::UniformListScrollHandle,
    app_generation: u64,
    app_icons: quick_apps_icons::AppIcons,
    tab_pending: Option<(DeviceId, nndesk_proto::QuickAppLaunchMode)>,
    pub(crate) file_drawer_open: bool,
    pub(crate) file_drawer_device_id: Option<DeviceId>,
    pub(crate) file_upload_busy: bool,
    pub(crate) confirming_cancel_transfer: Option<TransferId>,
    pub(crate) session_launching_for: Option<DeviceId>,
    pub(crate) file_transfer_opening_for: Option<DeviceId>,
    pub(crate) terminal_opening_for: Option<DeviceId>,
    pub(crate) port_forward_drawer_device_id: Option<DeviceId>,
    pub(crate) port_forward_busy: bool,
    pub(crate) pf_rule_name_input: Entity<InputState>,
    pub(crate) pf_local_port_input: Entity<InputState>,
    /// 缓存最近一次端口冲突探测结果（键为输入文本与规则数/监听状态签名），避免 `Render::render` 每帧执行 `TcpListener::bind`。
    pub(crate) pf_conflict_cache: std::cell::RefCell<
        Option<(
            String,
            u64,
            Option<port_forward_drawer::LocalPortConflictAdvice>,
        )>,
    >,
    pub(crate) pf_remote_host_input: Entity<InputState>,
    pub(crate) pf_remote_port_input: Entity<InputState>,
    pub(crate) port_forward_error: Option<String>,
    pub(crate) assist_target_input: Entity<InputState>,
    pub(crate) assist_credential_input: Entity<InputState>,
    /// 「快速连接」可选记住无人值守密码勾选态（默认 `false`，仅握手 `AuthResult { accepted: true }` 后落盘 Vault）。
    pub(crate) assist_remember_password: bool,
    pub(crate) assist_error: Option<String>,
    /// 仅在 LAN 连接模态存活期间保存临时凭据，关闭后立即清空且不持久化。
    pub(crate) lan_connect_credential_input: Entity<InputState>,
    /// 局域网/设备密码模态中的「记住密码」勾选态（默认 `false`，关闭即清零）。
    pub(crate) lan_connect_remember_password: bool,
    pub(crate) lan_connect_error: Option<String>,
    pub(crate) custom_relay_input: Entity<InputState>,
    pub(crate) editing_custom_relay: bool,
    pub(crate) link_diag: crate::link_diagnostics_panel::LinkDiagViewState,
    pub(crate) link_diag_has_remote: bool,
    pub(crate) toast_host: kong_gpui_primitives::ToastHost,
    pub(crate) notice: Option<ConsoleNotice>,
    pub(crate) notice_generation: u64,
    pub(crate) last_locale: crate::i18n::Locale,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) pending_root_focus: bool,
    pub(super) _appearance_sub: Subscription,
    pub(super) _input_subs: Vec<Subscription>,
}

/// 创建主控制台视图并应用初始三态外观偏好，自动聚焦根焦点句柄并监听系统外观变更与输入框事件。
impl MainConsoleView {
    pub(crate) fn sync_security_tab_snapshot(&mut self) {
        self.ui_prefs = self.bridge.ui_preferences();
        self.unattended_password_configured = self.bridge.unattended_password_configured();
        self.unattended_placeholder_dirty = true;
    }

    /// 界面语言切换后即时刷新全部活跃 `InputState` 的本地化占位提示，无需重建窗口或丢失草稿。
    pub(crate) fn refresh_input_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let invite_placeholder =
            account_registration::registration_policy_presentation(self.account_registration_mode)
                .invite_placeholder;
        let updates = [
            (
                &self.account_username_input,
                crate::i18n::t("console.account.username_placeholder"),
            ),
            (
                &self.account_password_input,
                crate::i18n::t("console.account.password_placeholder"),
            ),
            (&self.account_invite_code_input, invite_placeholder),
            (
                &self.server_url_input,
                crate::i18n::t("console.account.server_url_placeholder"),
            ),
            (
                &self.custom_relay_input,
                crate::i18n::t("console.settings.custom_relay_placeholder"),
            ),
            (
                &self.rename_device_input,
                crate::i18n::t("console.modal.rename_placeholder"),
            ),
            (
                &self.quick_app_name_input,
                crate::i18n::t("console.quick_apps.name_placeholder"),
            ),
            (
                &self.quick_app_path_input,
                crate::i18n::t("console.quick_apps.path_placeholder"),
            ),
            (
                &self.quick_app_search,
                crate::i18n::t("console.quick_apps.search_placeholder"),
            ),
            (
                &self.pf_rule_name_input,
                crate::i18n::t("console.port_forward.rule_name_placeholder"),
            ),
            (
                &self.assist_target_input,
                crate::i18n::t("console.quick_assist.target_placeholder"),
            ),
            (
                &self.assist_credential_input,
                crate::i18n::t("console.quick_assist.credential_placeholder"),
            ),
            (
                &self.lan_connect_credential_input,
                crate::i18n::t("console.lan_connect.credential_placeholder"),
            ),
        ];
        for (entity, placeholder) in updates {
            entity.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx);
            });
        }
        settings_view::security_tab::sync_unattended_password_placeholder(self, window, cx);
    }
}

#[cfg(test)]
#[path = "../../tests/suites/wave_b2_internal.rs"]
mod wave_b2_internal_tests;
