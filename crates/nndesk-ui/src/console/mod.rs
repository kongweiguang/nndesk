//! nnDesk 主控制台窗口视图：负责左侧导航、极简设备详情、三段式远程协助、账号同步、4 分页设置与文件传输抽屉编排。
//!
//! 默认尺寸 `980 × 640`（最小 `780 × 520`），精确对齐 `design.md` §2.1 布局，所有色值仅取自 `ThemeTokens`。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    Context, Entity, FocusHandle, IntoElement, KeyDownEvent, Render, Subscription, Window,
    component::input::{InputEvent, InputState},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::{
    storage::{AppSettings, ThemePreference},
    system::PlatformPermissionState,
    transport::DiscoveredLanPeer,
};
use nndesk_domain::{Device, DeviceId, TransferId};

use crate::{
    bridge::{
        AccountSessionSnapshot, InstalledAppDescriptor, LocalNodeStatus, PortForwardRuleView,
        TransferProgressItem, UiAppBridge, UiExtraPreferences, UpdateStatusSnapshot,
    },
    theme::{ThemeTokens, apply_theme_preference},
};

pub mod account_view;
mod actions;
pub use actions::relay_policy_matches_url;
pub mod device_detail;
pub mod device_grid;
pub mod device_hero;
pub mod file_drawer;
mod modals;
pub mod port_forward_drawer;
pub mod quick_apps;
mod quick_apps_modal;
pub mod quick_assist;
mod quick_assist_lan;
pub mod quick_assist_local;
mod settings_tabs;
mod settings_update;
pub mod settings_view;
pub mod sidebar;
pub mod titlebar;

/// 主控制台当前激活的目标页签或设备。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleNav {
    Device(DeviceId),
    AllDevices,
    QuickAssist,
    Favorites,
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

/// 主控制台窗口根视图，面向 `UiAppBridge` 契约维护设备列表、账号状态、草稿与浮层状态。
pub struct MainConsoleView {
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) node_status: LocalNodeStatus,
    pub(crate) permission_state: PlatformPermissionState,
    pub(crate) share_ticket: String,
    pub(crate) temporary_pin: String,
    pub(crate) devices: Vec<Device>,
    pub(crate) lan_peers: Vec<DiscoveredLanPeer>,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) account_snapshot: AccountSessionSnapshot,
    pub(crate) update_status: UpdateStatusSnapshot,
    pub(crate) account_register_mode: bool,
    pub(crate) account_busy: AccountBusyState,
    pub(crate) account_error: Option<String>,
    pub(crate) account_username_input: Entity<InputState>,
    pub(crate) account_password_input: Entity<InputState>,
    pub(crate) settings_draft: AppSettings,
    pub(crate) settings_committed_revision: u64,
    pub(crate) settings_save_error: Option<String>,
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
    pub(crate) active_nav: ConsoleNav,
    pub(crate) last_non_settings_nav: ConsoleNav,
    pub(crate) my_devices_expanded: bool,
    pub(crate) assist_group_expanded: bool,
    pub(crate) allow_remote_assist: bool,
    pub(crate) pin_visible: bool,
    pub(crate) recent_assist_targets: Vec<String>,
    pub(crate) starred_recent_targets: HashSet<String>,
    pub(crate) hidden_finished_transfers: HashSet<TransferId>,
    pub(crate) device_menu_open: bool,
    pub(crate) more_actions_open: bool,
    pub(crate) active_modal: Option<modals::ConsoleModal>,
    pub(crate) rename_device_input: Entity<InputState>,
    pub(crate) rename_error: Option<String>,
    pub(crate) quick_app_name_input: Entity<InputState>,
    pub(crate) quick_app_path_input: Entity<InputState>,
    pub(crate) quick_app_error: Option<String>,
    pub(crate) remote_installed_apps: Vec<InstalledAppDescriptor>,
    pub(crate) remote_installed_apps_device: Option<DeviceId>,
    pub(crate) remote_installed_apps_loading: bool,
    pub(crate) remote_installed_apps_error: Option<String>,
    pub(crate) file_drawer_open: bool,
    pub(crate) file_drawer_device_id: Option<DeviceId>,
    pub(crate) port_forward_drawer_open: bool,
    pub(crate) port_forward_drawer_device_id: Option<DeviceId>,
    pub(crate) pf_local_port_input: Entity<InputState>,
    pub(crate) pf_remote_host_input: Entity<InputState>,
    pub(crate) pf_remote_port_input: Entity<InputState>,
    pub(crate) port_forward_error: Option<String>,
    pub(crate) assist_target_input: Entity<InputState>,
    pub(crate) assist_credential_input: Entity<InputState>,
    pub(crate) assist_error: Option<String>,
    pub(crate) custom_relay_input: Entity<InputState>,
    pub(crate) editing_custom_relay: bool,
    pub(crate) notice: Option<ConsoleNotice>,
    pub(crate) notice_generation: u64,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) pending_root_focus: bool,
    _appearance_sub: Subscription,
    _input_subs: Vec<Subscription>,
}

impl MainConsoleView {
    /// 创建主控制台视图并应用初始三态外观偏好，自动聚焦根焦点句柄并监听系统外观变更与输入框事件。
    pub fn new(bridge: Arc<dyn UiAppBridge>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let node_status = bridge.local_node_status();
        let permission_state = bridge.platform_permission_state();
        let share_ticket = bridge.local_share_ticket();
        let temporary_pin = bridge.local_temporary_pin();
        let devices = bridge.devices();
        let lan_peers = bridge.discovered_lan_peers();
        let transfers = bridge.transfers();
        let port_forward_rules = bridge.port_forward_rules();
        let settings = bridge.settings();
        let account_snapshot = bridge.account_snapshot();
        let update_status = bridge.update_status();
        let ui_prefs = bridge.ui_preferences();
        let committed_revision = settings.revision;

        apply_theme_preference(
            settings.theme,
            settings.reduce_motion,
            window.appearance(),
            cx,
        );

        let initial_nav = devices
            .first()
            .map(|device| ConsoleNav::Device(device.id))
            .unwrap_or(ConsoleNav::QuickAssist);

        let assist_target_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("粘贴对端设备票据 / EndpointId / 完整分享口令")
        });
        let assist_credential_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("验证码 / PIN")
                .masked(true)
        });
        let target_sub = cx.subscribe_in(
            &assist_target_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if view.ui_prefs.clipboard_assist_auto_detect => {
                    let raw = input.read(cx).value().to_string();
                    let (parsed_target, parsed_pin) = quick_assist::parse_assist_share_input(&raw);
                    if let Some(pin) = parsed_pin
                        && parsed_target != raw.trim()
                    {
                        view.assist_target_input.update(cx, |state, cx| {
                            state.set_value(parsed_target, window, cx);
                        });
                        view.assist_credential_input.update(cx, |state, cx| {
                            state.set_value(pin, window, cx);
                        });
                        view.assist_error = None;
                        view.show_notice(
                            NoticeKind::Info,
                            "已自动识别分享口令中的票据与验证码",
                            cx,
                        );
                    }
                }
                InputEvent::PressEnter { .. } => {
                    quick_assist::submit_assist_connection(view, window, cx);
                }
                _ => {}
            },
        );
        let cred_sub = cx.subscribe_in(
            &assist_credential_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    quick_assist::submit_assist_connection(view, window, cx);
                }
            },
        );

        let account_username_input = cx.new(|cx| InputState::new(window, cx).placeholder("用户名"));
        let account_password_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("密码").masked(true));
        let account_pwd_sub = cx.subscribe_in(
            &account_password_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    account_view::submit_account_auth(view, window, cx);
                }
            },
        );

        let initial_server_url = if !ui_prefs.server_url.is_empty() {
            ui_prefs.server_url.clone()
        } else {
            account_snapshot.server_url.clone()
        };
        let server_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://nndesk.example.com 或 192.168.1.10:8787")
                .default_value(initial_server_url)
        });
        let unattended_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输入 6 位以上固定无人值守密码")
                .masked(true)
        });

        let editing_custom_relay = matches!(
            settings.relay_policy,
            nndesk_application::ports::transport::RelayPolicy::Custom(_)
        );
        let custom_relay_default = match &settings.relay_policy {
            nndesk_application::ports::transport::RelayPolicy::Custom(urls) => urls.join(", "),
            _ => String::new(),
        };
        let custom_relay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://relay.example.com（多个地址以逗号分隔）")
                .default_value(custom_relay_default)
        });

        let rename_device_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入新的设备显示名称"));
        let quick_app_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：VS Code / Edge"));
        let quick_app_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(r"C:\Program Files\... 或 msedge.exe")
        });
        let quick_app_sub = cx.subscribe_in(
            &quick_app_path_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(modals::ConsoleModal::QuickAppManager { device_id }) =
                        view.active_modal
                {
                    view.submit_manual_quick_app(device_id, window, cx);
                }
            },
        );
        let pf_local_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("15432"));
        let pf_remote_host_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value("127.0.0.1")
        });
        let pf_remote_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("5432"));
        let pf_port_sub = cx.subscribe_in(
            &pf_remote_port_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let target = view
                        .port_forward_drawer_device_id
                        .or_else(|| view.selected_device().map(|d| d.id))
                        .or_else(|| view.devices.first().map(|d| d.id));
                    port_forward_drawer::submit_add_port_forward(view, target, window, cx);
                }
            },
        );
        let rename_sub = cx.subscribe_in(
            &rename_device_input,
            window,
            |view, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(modals::ConsoleModal::RenameDevice { device_id }) =
                        view.active_modal
                {
                    view.submit_rename_device(device_id, cx);
                }
            },
        );

        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.settings_draft.theme == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.settings_draft.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });

        let allow_remote_assist = settings.access_policy.allow_incoming;
        let recent_assist_targets = bridge.recent_assist_targets();

        Self {
            bridge,
            node_status,
            permission_state,
            share_ticket,
            temporary_pin,
            devices,
            lan_peers,
            transfers,
            port_forward_rules,
            account_snapshot,
            update_status,
            account_register_mode: false,
            account_busy: AccountBusyState::Idle,
            account_error: None,
            account_username_input,
            account_password_input,
            settings_draft: settings,
            settings_committed_revision: committed_revision,
            settings_save_error: None,
            settings_status_note: None,
            settings_tab: settings_view::SettingsTab::General,
            ui_prefs,
            server_url_input,
            server_probe_busy: false,
            server_probe_note: None,
            probed_relay_url: None,
            probed_relay_quic_port: None,
            relay_switch_busy: false,
            unattended_password_input,
            active_nav: initial_nav,
            last_non_settings_nav: initial_nav,
            my_devices_expanded: true,
            assist_group_expanded: true,
            allow_remote_assist,
            pin_visible: false,
            recent_assist_targets,
            starred_recent_targets: HashSet::new(),
            hidden_finished_transfers: HashSet::new(),
            device_menu_open: false,
            more_actions_open: false,
            active_modal: None,
            rename_device_input,
            rename_error: None,
            quick_app_name_input,
            quick_app_path_input,
            quick_app_error: None,
            remote_installed_apps: Vec::new(),
            remote_installed_apps_device: None,
            remote_installed_apps_loading: false,
            remote_installed_apps_error: None,
            file_drawer_open: false,
            file_drawer_device_id: None,
            port_forward_drawer_open: false,
            port_forward_drawer_device_id: None,
            pf_local_port_input,
            pf_remote_host_input,
            pf_remote_port_input,
            port_forward_error: None,
            assist_target_input,
            assist_credential_input,
            assist_error: None,
            custom_relay_input,
            editing_custom_relay,
            notice: None,
            notice_generation: 0,
            focus_handle,
            pending_root_focus: false,
            _appearance_sub: appearance_sub,
            _input_subs: vec![
                target_sub,
                cred_sub,
                account_pwd_sub,
                rename_sub,
                quick_app_sub,
                pf_port_sub,
            ],
        }
    }
}

impl Render for MainConsoleView {
    /// 组装无框极简标题栏、固定侧栏、主内容区、右侧文件传输抽屉、确认弹层与底部轻提示。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_root_focus {
            self.pending_root_focus = false;
            window.focus(&self.focus_handle, cx);
        }
        let theme = ThemeTokens::current(window, cx);
        let main_pane = match self.active_nav {
            ConsoleNav::Device(id) => device_detail::render_device_detail(self, id, theme, cx),
            ConsoleNav::AllDevices => device_detail::render_device_grid(self, false, theme, cx),
            ConsoleNav::Favorites => device_detail::render_device_grid(self, true, theme, cx),
            ConsoleNav::QuickAssist => quick_assist::render(self, theme, cx),
            ConsoleNav::Account => account_view::render(self, theme, cx),
            ConsoleNav::Settings => settings_view::render(self, theme, cx),
        };

        div()
            .id("nndesk-console-window")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                if matches!(key.as_str(), "escape" | "esc") {
                    let mut handled = false;
                    if view.active_modal.is_some() {
                        view.close_modal(cx);
                        handled = true;
                    } else if view.file_drawer_open {
                        view.close_file_drawer(cx);
                        handled = true;
                    } else if view.port_forward_drawer_open {
                        view.close_port_forward_drawer(cx);
                        handled = true;
                    } else if view.device_menu_open || view.more_actions_open {
                        view.device_menu_open = false;
                        view.more_actions_open = false;
                        cx.notify();
                        handled = true;
                    }
                    if handled {
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }
            }))
            .child(titlebar::render(self, theme, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(sidebar::render(self, theme, cx))
                    .child(main_pane),
            )
            .when(self.file_drawer_open, |root| {
                root.child(file_drawer::render(self, theme, cx))
            })
            .when(self.port_forward_drawer_open, |root| {
                root.child(port_forward_drawer::render(self, theme, cx))
            })
            .when_some(self.active_modal.clone(), |root, modal| {
                root.child(modals::render_console_modal(
                    self, &modal, theme, window, cx,
                ))
            })
            .when_some(self.notice.clone(), |root, notice| {
                let (icon, bg, fg, border) = match notice.kind {
                    NoticeKind::Success => (
                        gpui_kit::assets::IconName::CircleCheck,
                        theme.success_pill_bg,
                        theme.primary_foreground,
                        theme.success_pill_border,
                    ),
                    NoticeKind::Error => (
                        gpui_kit::assets::IconName::CircleAlert,
                        theme.danger,
                        theme.foreground_on(theme.danger),
                        theme.danger,
                    ),
                    NoticeKind::Info => (
                        gpui_kit::assets::IconName::Info,
                        theme.popup_surface,
                        theme.foreground,
                        theme.border_strong,
                    ),
                };
                root.child(
                    div()
                        .absolute()
                        .bottom(px(20.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(crate::theme::ui_surface::toast_pill(
                            theme,
                            icon,
                            bg,
                            fg,
                            border,
                            notice.text,
                        )),
                )
            })
    }
}
