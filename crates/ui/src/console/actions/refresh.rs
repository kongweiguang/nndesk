//! 主控制台快照同步刷新逻辑（自 `console/actions.rs` 拆离）。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::Context;
use nndesk_proto::DeviceId;

use crate::console::{
    ConsoleNav, MainConsoleView, NoticeKind, SettingsSyncOperation,
    controlled_view::reconcile_controlled_nav_transition, modals::ConsoleModal, settings_hw_codec,
};

/// 判断当前导航目标在最新设备与只读设备列表快照中是否仍然有效。
///
impl MainConsoleView {
    pub fn refresh_snapshots(&mut self, cx: &mut Context<Self>) {
        let mut ui_changed = false;

        let next_node_status = self.bridge.local_node_status();
        if next_node_status != self.node_status {
            self.node_status = next_node_status;
            ui_changed = true;
        }
        let next_perm = self.bridge.platform_permission_state();
        if next_perm != self.permission_state {
            self.permission_state = next_perm;
            ui_changed = true;
        }
        let next_ticket = self.bridge.local_share_ticket();
        if next_ticket != self.share_ticket {
            self.share_ticket = next_ticket;
            ui_changed = true;
        }
        let next_pin = self.bridge.local_temporary_pin();
        if next_pin != self.temporary_pin {
            self.temporary_pin = next_pin;
            ui_changed = true;
        }
        let persisted_settings = self.bridge.settings();
        if persisted_settings.revision != self.settings_committed_revision {
            self.settings_committed_revision = persisted_settings.revision;
            self.settings_draft = persisted_settings;
            self.settings_save_error = None;
            self.settings_status_note = None;
            self.settings_ui_sync_dirty = true;
            ui_changed = true;
        }
        let mut next_ui_prefs = self.bridge.ui_preferences();
        if self.hardware_codec_busy.is_some() {
            next_ui_prefs.hardware_codec_enabled = self.ui_prefs.hardware_codec_enabled;
        }
        if next_ui_prefs != self.ui_prefs {
            if next_ui_prefs.preferred_virtual_display_driver
                != self.ui_prefs.preferred_virtual_display_driver
                || next_ui_prefs.preferred_virtual_audio_driver
                    != self.ui_prefs.preferred_virtual_audio_driver
            {
                self.driver_selects_dirty = true;
            }
            self.ui_prefs = next_ui_prefs;
            ui_changed = true;
        }
        let next_unattended_configured = self.bridge.unattended_password_configured();
        if next_unattended_configured != self.unattended_password_configured {
            self.unattended_password_configured = next_unattended_configured;
            self.unattended_placeholder_dirty = true;
            ui_changed = true;
        }
        let next_devices = self.bridge.devices();
        if next_devices != self.devices {
            self.devices = next_devices;
            ui_changed = true;
        }
        let next_more_devices = self.bridge.more_devices();
        if next_more_devices != self.more_devices {
            self.more_devices = next_more_devices;
            ui_changed = true;
        }
        let next_active_counts: HashMap<DeviceId, usize> = self
            .devices
            .iter()
            .map(|device| (device.id, self.bridge.active_session_count(&device.id)))
            .collect();
        if next_active_counts != self.active_session_counts {
            self.active_session_counts = next_active_counts;
            ui_changed = true;
        }
        let next_lan_peers = self.bridge.discovered_lan_peers();
        if next_lan_peers != self.lan_peers {
            self.lan_peers = next_lan_peers;
            ui_changed = true;
        }
        let was_controllers_empty = self.incoming_controllers.is_empty();
        let next_controllers = self.bridge.incoming_controllers();
        let now_controllers_empty = next_controllers.is_empty();
        if next_controllers != self.incoming_controllers {
            self.incoming_controllers = next_controllers;
            ui_changed = true;
        }
        let next_transfers = self.bridge.transfers();
        if next_transfers != self.transfers {
            self.transfers = next_transfers;
            ui_changed = true;
        }
        let pf_target = match self.active_modal {
            Some(ConsoleModal::PortForward { device_id }) => device_id
                .or_else(|| self.selected_device().map(|d| d.id))
                .or_else(|| self.devices.first().map(|d| d.id)),
            _ => self
                .port_forward_drawer_device_id
                .or_else(|| self.selected_device().map(|d| d.id)),
        };
        let next_pf_rules = match pf_target {
            Some(id) => self.bridge.port_forward_rules_for(id),
            None => self.bridge.port_forward_rules(),
        };
        if next_pf_rules != self.port_forward_rules {
            self.port_forward_rules = next_pf_rules;
            ui_changed = true;
        }
        let next_account = self.bridge.account_snapshot();
        let next_context = next_account.device_action_context();
        if next_context != self.account_snapshot.device_action_context()
            && self.invalidate_device_action_modal_for_session_change(&next_context, cx)
        {
            self.show_notice(
                NoticeKind::Error,
                crate::i18n::t("console.actions.session_changed_reopen"),
                cx,
            );
            ui_changed = true;
        }
        if next_account != self.account_snapshot {
            self.account_snapshot = next_account;
            ui_changed = true;
        }
        let next_update = self.bridge.update_status();
        let update_changed = next_update != self.update_status;
        if update_changed {
            let phase_changed = std::mem::discriminant(&next_update.phase)
                != std::mem::discriminant(&self.update_status.phase);
            self.update_status = next_update;
            if phase_changed && self.update_action_busy {
                self.update_action_busy = false;
                self.update_action_gate.cancel();
            }
            ui_changed = true;
        }
        let suppress_update_panel = self.is_viewing_about_settings();
        let panel_was_open = self.update_panel.is_open();
        self.update_panel
            .sync_with_snapshot(&self.update_status, suppress_update_panel);
        if self.update_panel.is_open() != panel_was_open {
            ui_changed = true;
        }
        if self.update_panel.take_up_to_date_notice() {
            self.show_notice(
                NoticeKind::Success,
                crate::i18n::t("console.actions.already_latest"),
                cx,
            );
            ui_changed = true;
        }
        let next_host_service = self.bridge.host_service_status();
        if next_host_service != self.host_service_status {
            self.host_service_status = next_host_service;
            ui_changed = true;
        }
        let next_hardware_codec = self.bridge.hardware_codec_status();
        if next_hardware_codec != self.hardware_codec_status {
            self.hardware_codec_status = next_hardware_codec;
            ui_changed = true;
        }
        if self.settings_sync_error.is_some() {
            let should_clear = match self.settings_sync_error_operation {
                Some(SettingsSyncOperation::ConfigRevision(failed_revision)) => {
                    settings_hw_codec::settings_sync_error_recovered(
                        &self.host_service_status,
                        failed_revision,
                    )
                }
                Some(
                    SettingsSyncOperation::RetryHostService
                    | SettingsSyncOperation::EnableHostService,
                ) => self.host_service_status.ipc_online,
                Some(SettingsSyncOperation::DisableHostService) => {
                    !self.host_service_status.installed
                        && !self.host_service_status.delegated_active
                }
                Some(SettingsSyncOperation::ReprobeHardwareCodecs) | None => false,
            };
            if should_clear {
                self.clear_settings_sync_error();
                ui_changed = true;
            }
        }
        let new_fault_notice = settings_hw_codec::take_new_hardware_codec_fault_notice(
            &self.hardware_codec_status,
            self.last_hardware_codec_fault_notice_key.as_ref(),
        );
        if let Some((key, text)) = new_fault_notice {
            self.last_hardware_codec_fault_notice_key = Some(key);
            self.show_notice(NoticeKind::Info, text, cx);
        }
        if self.peripheral_driver_busy.is_none() {
            let mut next_drivers = self.bridge.peripheral_driver_snapshot();
            let preserve_error = next_drivers.last_error.is_none()
                && self.peripheral_drivers.last_error.is_some()
                && next_drivers.virtual_display == self.peripheral_drivers.virtual_display
                && next_drivers.virtual_audio == self.peripheral_drivers.virtual_audio;
            let changed = next_drivers.virtual_display != self.peripheral_drivers.virtual_display
                || next_drivers.virtual_audio != self.peripheral_drivers.virtual_audio;
            if preserve_error {
                next_drivers.last_error = self.peripheral_drivers.last_error.clone();
            }
            if next_drivers != self.peripheral_drivers {
                self.peripheral_drivers = next_drivers;
                ui_changed = true;
            }
            if changed {
                self.driver_selects_dirty = true;
            }
        }
        let active_device_missing = matches!(
            &self.active_nav,
            ConsoleNav::Device(id) if !self.devices.iter().any(|item| item.id == *id)
        ) || matches!(
            &self.active_nav,
            ConsoleNav::DeviceInfo(endpoint_id)
                if !self
                    .more_devices
                    .iter()
                    .any(|item| &item.endpoint_id == endpoint_id)
        );
        if active_device_missing {
            self.device_info_ui.reset();
            self.active_nav = self.resolve_fallback_nav();
            ui_changed = true;
        }
        if was_controllers_empty
            && !now_controllers_empty
            && !matches!(
                self.active_nav,
                ConsoleNav::Settings | ConsoleNav::Account | ConsoleNav::BeingControlled
            )
        {
            self.last_non_settings_nav = self.active_nav.clone();
        }
        let fallback = self.resolve_fallback_nav();
        let (next_nav, next_dismissed) = reconcile_controlled_nav_transition(
            was_controllers_empty,
            now_controllers_empty,
            self.active_nav.clone(),
            self.active_modal.is_some(),
            self.controlled_view_dismissed,
            fallback,
        );
        if next_nav != self.active_nav || next_dismissed != self.controlled_view_dismissed {
            self.active_nav = next_nav;
            self.controlled_view_dismissed = next_dismissed;
            ui_changed = true;
        }
        if ui_changed {
            cx.notify();
        }
    }
}
