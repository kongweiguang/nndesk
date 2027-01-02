//! 主控制台视图初始化（`MainConsoleView::new`），自 `console/mod.rs` 拆离以保持单文件 `<= 500` 行。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    Context, Window,
    component::input::{InputEvent, InputState},
};
use nndesk_core::ports::storage::ThemePreference;

use crate::{
    bridge::{RegistrationMode, UiAppBridge},
    theme::apply_theme_preference,
};

use super::*;

impl MainConsoleView {
    pub fn new(bridge: Arc<dyn UiAppBridge>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let node_status = bridge.local_node_status();
        let permission_state = bridge.platform_permission_state();
        let share_ticket = bridge.local_share_ticket();
        let temporary_pin = bridge.local_temporary_pin();
        let devices = bridge.devices();
        let more_devices = bridge.more_devices();
        let lan_peers = bridge.discovered_lan_peers();
        let incoming_controllers = bridge.incoming_controllers();
        let transfers = bridge.transfers();
        let port_forward_rules = bridge.port_forward_rules();
        let settings = bridge.settings();
        let account_snapshot = bridge.account_snapshot();
        let update_status = bridge.update_status();
        let host_service_status = bridge.host_service_status();
        let hardware_codec_status = bridge.hardware_codec_status();
        let initial_fault =
            settings_hw_codec::take_new_hardware_codec_fault_notice(&hardware_codec_status, None);
        let last_hardware_codec_fault_notice_key =
            initial_fault.as_ref().map(|(key, _)| key.clone());
        let initial_fault_text = initial_fault.map(|(_, text)| text);
        let peripheral_drivers = bridge.peripheral_driver_snapshot();
        let ui_prefs = bridge.ui_preferences();
        let unattended_password_configured = bridge.unattended_password_configured();
        let committed_revision = settings.revision;

        apply_theme_preference(
            settings.theme,
            settings.reduce_motion,
            window.appearance(),
            cx,
        );

        let fallback_nav = devices
            .first()
            .map(|device| ConsoleNav::Device(device.id))
            .unwrap_or(ConsoleNav::QuickAssist);
        let initial_nav = if !incoming_controllers.is_empty() {
            ConsoleNav::BeingControlled
        } else {
            fallback_nav.clone()
        };

        let (assist_target_input, assist_credential_input, assist_subs) =
            quick_assist::init_assist_inputs(window, cx);
        let (lan_connect_credential_input, lan_connect_sub) =
            quick_assist_lan_connect::init_lan_connect_input(window, cx);

        let account_username_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.account.username_placeholder"))
        });
        let account_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.account.password_placeholder"))
                .masked(true)
        });
        let account_invite_code_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t(
                "console.account.invite_optional_placeholder",
            ))
        });
        let account_username_sub = cx.subscribe_in(
            &account_username_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if !view.account_busy.is_busy() => {
                    account_registration::bump_account_form_revision(view);
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );
        let account_pwd_sub = cx.subscribe_in(
            &account_password_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if !view.account_busy.is_busy() => {
                    account_registration::bump_account_form_revision(view);
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );
        let account_invite_sub = cx.subscribe_in(
            &account_invite_code_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if !view.account_busy.is_busy() {
                        account_registration::bump_account_form_revision(view);
                    }
                    if view.account_invite_error {
                        view.account_invite_error = false;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. }
                    if view.active_modal.is_none()
                        && !crate::is_ime_composing(input, window, cx) =>
                {
                    account_view::submit_account_auth(view, window, cx);
                }
                _ => {}
            },
        );

        let initial_server_url = if !ui_prefs.server_url.is_empty() {
            ui_prefs.server_url.clone()
        } else {
            account_snapshot.server_url.clone()
        };
        let server_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.account.server_url_placeholder"))
                .default_value(initial_server_url.clone())
        });
        let account_last_server_url = initial_server_url.trim().to_owned();
        let server_url_sub = cx.subscribe_in(
            &server_url_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let new_url = input.read(cx).value().trim().to_owned();
                    account_view::on_server_url_changed(view, new_url, window, cx);
                }
                InputEvent::Blur if view.account_register_mode => {
                    account_view::trigger_registration_policy_probe(view, 0, window, cx);
                }
                _ => {}
            },
        );
        let unattended_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(
                    settings_view::security_tab::unattended_password_placeholder(
                        unattended_password_configured,
                    ),
                )
                .masked(true)
        });
        let unattended_pwd_sub = cx.subscribe_in(
            &unattended_password_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && view.active_modal.is_none()
                    && view.unattended_password_pending.is_none()
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_unattended_password_from_input(window, cx);
                }
            },
        );

        let editing_custom_relay = matches!(
            settings.relay_policy,
            nndesk_core::ports::transport::RelayPolicy::Custom(_)
        );
        let custom_relay_default = match &settings.relay_policy {
            nndesk_core::ports::transport::RelayPolicy::Custom(urls) => urls.join(", "),
            _ => String::new(),
        };
        let custom_relay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.settings.custom_relay_placeholder"))
                .default_value(custom_relay_default)
        });

        let rename_device_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.modal.rename_placeholder"))
        });
        let wol_mac_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("AA:BB:CC:DD:EE:FF"));
        let wol_broadcast_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("255.255.255.255"));
        let wol_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("9"));
        let quick_app_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.quick_apps.name_placeholder"))
        });
        let quick_app_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.quick_apps.path_placeholder"))
        });
        let quick_app_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("console.quick_apps.search_placeholder"))
        });
        let quick_app_sub = cx.subscribe_in(
            &quick_app_search,
            window,
            |view, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change)
                    && matches!(
                        view.active_modal,
                        Some(modals::ConsoleModal::QuickAppPicker { .. })
                    )
                {
                    view.picker.filter(&input.read(cx).value());
                    view.picker_scroll
                        .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
                    cx.notify();
                }
            },
        );
        let actions_diagnostics::ConsolePortForwardInputs {
            rule_name: pf_rule_name_input,
            local_port: pf_local_port_input,
            remote_host: pf_remote_host_input,
            remote_port: pf_remote_port_input,
            subs: pf_subs,
        } = actions_diagnostics::init_port_forward_inputs(window, cx);
        let rename_sub = cx.subscribe_in(
            &rename_device_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    match view.active_modal {
                        Some(modals::ConsoleModal::RenameDevice { device_id, .. }) => {
                            view.submit_rename_device(device_id, cx);
                        }
                        Some(modals::ConsoleModal::RenameLocalDevice) => {
                            view.submit_rename_local_device(cx);
                        }
                        _ => {}
                    }
                }
            },
        );
        let mut input_subs = vec![
            account_username_sub,
            account_pwd_sub,
            account_invite_sub,
            server_url_sub,
            unattended_pwd_sub,
            rename_sub,
            quick_app_sub,
        ];
        input_subs.extend(assist_subs);
        input_subs.push(lan_connect_sub);
        input_subs.extend(pf_subs);

        let (display_driver_select, audio_driver_select, driver_select_subs) =
            settings_drivers_actions::init_driver_select_controls(
                &peripheral_drivers,
                &ui_prefs,
                window,
                cx,
            );
        input_subs.extend(driver_select_subs);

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

        let active_session_counts = devices
            .iter()
            .map(|d| (d.id, bridge.active_session_count(&d.id)))
            .collect();
        let recent_assist_targets = bridge.recent_assist_targets();
        let update_panel =
            update_panel::UpdatePanelUiState::from_initial_snapshot(&update_status, false);

        let mut view = Self {
            bridge,
            node_status,
            permission_state,
            share_ticket,
            temporary_pin,
            devices,
            more_devices,
            device_info_ui: Default::default(),
            active_session_counts,
            lan_peers,
            incoming_controllers,
            controlled_view_dismissed: false,
            transfers,
            port_forward_rules,
            account_snapshot,
            update_status,
            update_panel,
            update_action_gate: kong_gpui_primitives::RequestGate::new(),
            update_action_busy: false,
            host_service_status,
            host_service_busy: None,
            hardware_codec_status,
            hardware_codec_busy: None,
            last_hardware_codec_fault_notice_key,
            peripheral_drivers,
            peripheral_driver_busy: None,
            display_driver_select,
            audio_driver_select,
            driver_selects_dirty: false,
            pending_driver_silent_refresh: false,
            driver_silent_refresh_in_flight: false,
            driver_snapshot_generation: 0,
            account_register_mode: false,
            account_registration_mode: RegistrationMode::Unknown,
            account_policy_probe_generation: 0,
            account_form_revision: 0,
            account_submit_generation: 0,
            account_last_server_url,
            account_invite_error: false,
            account_busy: AccountBusyState::Idle,
            account_error: None,
            account_username_input,
            account_password_input,
            account_invite_code_input,
            settings_draft: settings,
            settings_committed_revision: committed_revision,
            settings_ui_sync_dirty: false,
            settings_save_error: None,
            settings_sync_error: None,
            settings_sync_error_operation: None,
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
            unattended_password_configured,
            unattended_password_pending: None,
            unattended_placeholder_dirty: false,
            next_unattended_password_operation: 1,
            active_nav: initial_nav,
            last_non_settings_nav: fallback_nav,
            my_devices_expanded: true,
            more_devices_expanded: false,
            rename_busy: false,
            rename_local_busy: false,
            delete_busy: false,
            power_busy: false,
            rebind_busy: false,
            wake_busy: None,
            wol_busy: false,
            wol_error: None,
            wol_mac_input,
            wol_broadcast_input,
            wol_port_input,
            favorite_pending: HashSet::new(),
            pin_visible: false,
            pin_refresh_busy: false,
            recent_assist_targets,
            hidden_finished_transfers: HashSet::new(),
            device_menu_open: false,
            more_actions_open: false,
            active_modal: None,
            rename_device_input,
            rename_error: None,
            quick_app_name_input,
            quick_app_path_input,
            quick_app_search,
            app_modal_focus: cx.focus_handle().tab_stop(false),
            app_modal_end: cx.focus_handle().tab_stop(false),
            app_return_focus: None,
            picker: Default::default(),
            picker_scroll: Default::default(),
            app_generation: 0,
            app_icons: Default::default(),
            tab_pending: None,
            file_drawer_open: false,
            file_drawer_device_id: None,
            file_upload_busy: false,
            confirming_cancel_transfer: None,
            session_launching_for: None,
            file_transfer_opening_for: None,
            terminal_opening_for: None,
            port_forward_drawer_device_id: None,
            port_forward_busy: false,
            pf_rule_name_input,
            pf_local_port_input,
            pf_conflict_cache: std::cell::RefCell::new(None),
            pf_remote_host_input,
            pf_remote_port_input,
            port_forward_error: None,
            assist_target_input,
            assist_credential_input,
            assist_remember_password: false,
            assist_error: None,
            lan_connect_credential_input,
            lan_connect_remember_password: false,
            lan_connect_error: None,
            custom_relay_input,
            editing_custom_relay,
            link_diag: crate::link_diagnostics_panel::LinkDiagViewState::default(),
            link_diag_has_remote: false,
            toast_host: kong_gpui_primitives::ToastHost::new(),
            notice: None,
            notice_generation: 0,
            last_locale: crate::i18n::current_locale(),
            focus_handle,
            pending_root_focus: false,
            _appearance_sub: appearance_sub,
            _input_subs: input_subs,
        };
        if let Some(text) = initial_fault_text {
            // 启动故障提示必须与普通提示共享同一代次感知 2.8s 过期计时，绝不永久滞留。
            view.show_notice(NoticeKind::Info, text, cx);
        }
        view
    }
}
