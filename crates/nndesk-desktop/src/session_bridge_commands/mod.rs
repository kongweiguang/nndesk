//! `DesktopSessionBridge` 的 `SessionCommandBridge` Trait 全方法实现子模块：
//! 隔离输入投递、多槽位虚拟屏挂载/拔除、单连接副屏拆窗/合并、本地音频设备选择与精确会话句柄窗口操作。
//!
//! @author kongweiguang

mod helpers;

use std::sync::{Arc, Mutex};

use nndesk_proto::{LinkDiagReport, PeerNetEnvSnapshot, PrivacyScreenMode, StreamProfile};
use nndesk_session_core::{
    ControlMessage, DisplayModeDescriptor, IdrReason, ModifierMappingPolicy, ReliableInputEvent,
    RemotePowerAction, ports::media::VirtualDisplaySpec,
};
use nndesk_ui::{
    AckOutcome, AudioDeviceItem, MacKeyMapping, OfferedRemoteFilesSummary, PortForwardRuleView,
    SessionCommandBridge, SystemControlAck, bridge::SessionPointerLockMode,
};
use uuid::Uuid;

use super::DesktopSessionBridge;
use crate::{runtime::WindowCommand, win_cursor_lock::supports_window_confinement};

impl SessionCommandBridge for DesktopSessionBridge {
    /// 将重试交给实际活跃会话，桥层不缓存轮次。
    fn trigger_p2p_upgrade(&self) -> bool {
        self.session.trigger_p2p_upgrade()
    }
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String> {
        self.send_reliable_input_cmd(event)
    }
    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String> {
        self.send_mouse_move_cmd(display_id, x_norm, y_norm)
    }
    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String> {
        self.send_mouse_relative_cmd(dx, dy)
    }
    fn release_all_modifiers(&self) -> Result<(), String> {
        self.release_all_modifiers_cmd()
    }
    fn switch_display(&self, display_id: u16) -> Result<(), String> {
        self.switch_display_cmd(display_id)
    }
    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String> {
        self.request_virtual_display_impl(spec)
    }
    fn attach_virtual_display(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(), String> {
        self.attach_virtual_display_impl(slot, width, height, refresh_hz)
    }
    fn detach_virtual_display(&self, display_id: u16) -> Result<(), String> {
        self.detach_virtual_display_impl(display_id)
    }
    fn restore_physical_displays(&self) -> Result<(), String> {
        self.spawn_control(ControlMessage::RestoreDisplays, "restore_physical_displays")
    }
    fn detach_display_window(&self, display_id: u16) -> Result<(), String> {
        self.detach_display_window_impl(display_id)
    }
    fn merge_display_window(&self, display_id: u16) -> Result<(), String> {
        self.merge_display_window_internal(display_id)
    }
    fn detached_display_ids(&self) -> Vec<u16> {
        self.session.detached_display_ids()
    }
    fn is_secondary_display_window(&self) -> bool {
        self.secondary_display_id.is_some()
    }
    fn active_port_forward_count(&self) -> usize {
        self.port_forward_runtime.as_ref().map_or(0, |pf| {
            pf.active_count_for_session(
                self.session.session_id(),
                Some(self.session.effective_device_id()),
            )
        })
    }
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.session_port_forward_rules_impl()
    }
    fn is_local_port_available(&self, local_port: u16) -> bool {
        self.session_is_local_port_available_impl(local_port)
    }
    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        self.session_recommend_available_local_port_impl(preferred)
    }
    fn add_port_forward_rule(
        &self,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.session_add_port_forward_rule_impl(name, local_port, remote_host, remote_port)
    }
    fn toggle_port_forward_rule(
        &self,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.session_toggle_port_forward_rule_impl(rule_id, enabled)
    }
    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.session_remove_port_forward_rule_impl(rule_id)
    }
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.session_copy_to_clipboard_impl(text)
    }
    fn update_profile(&self, profile: StreamProfile) -> Result<(), String> {
        self.update_profile_cmd(profile)
    }
    fn set_force_relay(&self, enabled: bool) -> Result<(), String> {
        self.set_force_relay_cmd(enabled)
    }
    fn is_force_relay_enabled(&self) -> bool {
        self.session.is_force_relay_enabled()
    }
    fn take_force_relay_error(&self) -> Option<String> {
        self.session.take_force_relay_error()
    }
    fn request_idr(&self, reason: IdrReason) -> Result<(), String> {
        self.request_idr_cmd(reason)
    }
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::PrivacyScreen { enabled },
            "set_privacy_screen",
        )
    }
    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::LockRemoteInput { locked },
            "set_lock_remote_input",
        )
    }
    fn set_host_muted(&self, muted: bool) -> Result<(), String> {
        self.set_host_muted_impl(muted)
    }
    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String> {
        self.set_mic_passthrough_impl(enabled)
    }
    fn set_voice_intercom(&self, enabled: bool) -> Result<(), String> {
        self.set_voice_intercom_impl(enabled)
    }
    fn clear_pending_voice_requests(&self) {
        self.session.clear_pending_voice_requests();
    }
    fn set_always_on_top(&self, enabled: bool) -> Result<(), String> {
        self.set_always_on_top_impl(enabled)
    }
    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String> {
        self.spawn_control(ControlMessage::PowerAction(action), "send_power_action")
    }
    fn capture_screenshot(&self) -> Result<String, String> {
        self.capture_screenshot_impl()
    }
    fn export_diagnostics(&self) -> Result<String, String> {
        self.export_diagnostics_impl()
    }
    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String> {
        self.upload_dropped_files_at_impl(paths, None)
    }
    fn upload_dropped_files_at(
        &self,
        paths: Vec<String>,
        drop_target: Option<(u16, u16, u16)>,
    ) -> Result<(), String> {
        self.upload_dropped_files_at_impl(paths, drop_target)
    }
    fn open_file_transfer(&self) -> Result<(), String> {
        self.send_window_cmd(WindowCommand::OpenFileTransferWindow {
            device_id: self.session.effective_device_id(),
        })
    }
    fn open_port_forward(&self) -> Result<(), String> {
        self.send_window_cmd(WindowCommand::OpenConsolePortForwardDrawer {
            device_id: Some(self.session.effective_device_id()),
        })
    }
    fn open_remote_terminal(&self) -> Result<(), String> {
        self.send_window_cmd(WindowCommand::OpenTerminalWindow {
            device_id: self.session.effective_device_id(),
        })
    }
    fn open_shortcut_settings(&self) -> Result<(), String> {
        if let Some(tx) = &self.window_cmd_tx {
            let _ = tx.send(WindowCommand::OpenConsoleShortcutSettings);
        }
        Ok(())
    }
    fn reconnect(&self) -> Result<(), String> {
        self.reconnect_cmd()
    }
    fn last_takeover_conflict(&self) -> Option<nndesk_session_core::SessionTakeoverConflict> {
        self.session.last_takeover_conflict()
    }
    fn reconnect_with_takeover(&self) -> Result<(), String> {
        self.reconnect_with_takeover_cmd()
    }
    fn reconnect_with_credential(
        &self,
        secret: String,
        remember_password: bool,
    ) -> Result<(), String> {
        self.reconnect_with_credential_inner(secret, remember_password)
    }
    fn take_reconnect_error(&self) -> Option<String> {
        self.reconnect_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
    fn disconnect(&self, reason: &str) -> Result<(), String> {
        self.disconnect_impl(reason)
    }
    fn disconnect_with_auto_lock(&self, lock_before_disconnect: bool) -> Result<(), String> {
        self.disconnect_with_auto_lock_impl(lock_before_disconnect)
    }
    fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        self.local_display_spec_impl()
    }
    fn mac_key_mapping(&self) -> MacKeyMapping {
        self.session.mac_key_mapping()
    }
    fn physical_key_hid(&self) -> Option<u16> {
        crate::win_key_message::current_physical_key_hid()
    }
    fn wheel_system_scroll_scale(&self) -> nndesk_ui::WheelSystemScrollScale {
        super::cached_local_wheel_system_scroll_scale()
    }
    fn supports_local_cursor_hiding(&self) -> bool {
        super::os_state::native_hide_supported()
    }
    fn set_local_cursor_hidden(&self, hidden: bool) -> bool {
        self.native_cursor_visibility
            .set_local_cursor_hidden(hidden)
    }
    fn native_hide_failed(&self) -> bool {
        super::os_state::native_hide_failed()
    }
    fn poll_viewer_cursor_snapshot(
        &self,
        display_id: u16,
    ) -> Option<nndesk_ui::bridge::ViewerCursorSnapshot> {
        let target_display = self.secondary_display_id.unwrap_or(display_id);
        Some(self.session.cursor_snapshot_for_display(target_display))
    }
    fn poll_system_control_acks(&self) -> Vec<SystemControlAck> {
        self.poll_system_control_acks_cmd()
    }
    fn poll_tracked_system_control_acks(&self) -> Vec<nndesk_ui::TrackedSystemControlAck> {
        // 带序号安全回执已由会话级状态机唯一消费，窗口桥不再重复返回并二次提交。
        let _ = &self.last_seen_tracked_ack_seq;
        Vec::new()
    }
    fn poll_security_control_feedback(&self) -> Vec<AckOutcome> {
        self.poll_security_control_feedback_cmd()
    }
    fn shared_control_ack_tracker(&self) -> Option<Arc<Mutex<nndesk_ui::SystemControlAckTracker>>> {
        Some(Arc::clone(&self.session.control_ack_tracker))
    }
    fn supports_tracked_system_control(&self) -> bool {
        self.session
            .orchestrator
            .remote_capabilities_ext()
            .is_some_and(|ext| ext.supports(nndesk_proto::FEAT_SYSTEM_CONTROL_TRACKED_ACK))
    }
    fn set_privacy_mode_request(
        &self,
        mode: PrivacyScreenMode,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        self.set_privacy_mode_request_cmd(mode, request_seq)
    }
    fn set_lock_remote_input_request(
        &self,
        locked: bool,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        self.set_lock_remote_input_request_cmd(locked, request_seq)
    }
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), String> {
        self.spawn_control(ControlMessage::SetPrivacyMode { mode }, "set_privacy_mode")
    }
    fn set_lock_on_disconnect(&self, enabled: bool) {
        self.session.set_lock_on_disconnect(enabled);
    }
    fn set_restore_host_audio(&self, restore_on_disconnect: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetRestoreHostAudio {
                restore_on_disconnect,
            },
            "set_restore_host_audio",
        )
    }
    fn set_audio_volume(&self, volume: f32) -> Result<(), String> {
        // 拖拽过程仅更新内存增益，严禁每帧写盘。
        self.session.set_audio_volume(volume);
        Ok(())
    }
    fn commit_audio_volume(&self, volume: f32) -> Result<(), String> {
        self.commit_audio_volume_cmd(volume)
    }
    fn audio_volume(&self) -> f32 {
        self.session.audio_volume()
    }
    fn audio_output_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_output_devices()
    }
    fn selected_audio_output_device(&self) -> Option<String> {
        self.session.selected_local_audio_output_device()
    }
    fn select_audio_output_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_output_device(device_id)
    }
    fn audio_input_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_input_devices()
    }
    fn selected_audio_input_device(&self) -> Option<String> {
        self.session.selected_local_audio_input_device()
    }
    fn select_audio_input_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_input_device(device_id)
    }
    fn set_hardware_codec(&self, enabled: bool) -> Result<(), String> {
        self.set_hardware_codec_cmd(enabled)
    }
    fn request_display_modes(&self, display_id: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::ListDisplayModes { display_id },
            "request_display_modes",
        )
    }
    fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.session.available_display_modes(display_id)
    }
    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayMode {
                display_id,
                width,
                height,
                refresh_hz,
            },
            "set_display_mode",
        )
    }
    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayDpiScale {
                display_id,
                scale_percent,
            },
            "set_display_scale",
        )
    }
    fn set_keyboard_hook_state(&self, canvas_active: bool, capture_system_combos: bool) {
        self.set_keyboard_hook_state_cmd(canvas_active, capture_system_combos);
    }
    fn set_hook_modifier_policy(&self, policy: ModifierMappingPolicy) {
        self.hook_modifier_policy.store(policy);
    }
    fn set_pointer_lock_active(&self, active: bool) {
        let _ = self.set_pointer_lock_mode(if active {
            SessionPointerLockMode::RelativeRaw
        } else {
            SessionPointerLockMode::Off
        });
    }
    fn initial_show_telemetry_hud(&self) -> bool {
        self.prefs
            .as_ref()
            .is_some_and(|prefs| prefs.ui_preferences().show_telemetry_hud)
    }
    fn set_show_telemetry_hud(&self, visible: bool) {
        self.set_show_telemetry_hud_cmd(visible);
    }
    fn initial_auto_lock_input_in_fullscreen(&self) -> bool {
        self.prefs
            .as_ref()
            .is_some_and(|prefs| prefs.ui_preferences().auto_lock_input_in_fullscreen)
    }
    fn set_auto_lock_input_in_fullscreen(&self, enabled: bool) {
        self.set_auto_lock_input_in_fullscreen_cmd(enabled);
    }
    fn initial_scale_mode(&self) -> nndesk_ui::ScaleMode {
        self.initial_scale_mode_cmd()
    }
    fn set_remembered_scale_mode(&self, mode: nndesk_ui::ScaleMode) {
        self.set_remembered_scale_mode_cmd(mode);
    }
    fn supports_window_cursor_confinement(&self) -> bool {
        supports_window_confinement()
    }
    fn set_pointer_lock_mode(&self, mode: SessionPointerLockMode) -> bool {
        self.set_pointer_lock_mode_cmd(mode)
    }
    fn set_window_opacity(&self, opacity: f32) -> Result<(), String> {
        self.set_window_opacity_impl(opacity)
    }
    fn set_mini_window_mode(&self, enabled: bool) -> Result<(), String> {
        self.set_mini_window_mode_impl(enabled)
    }
    fn request_input_elevation(&self) -> Result<(), String> {
        self.request_input_elevation_impl()
    }
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        self.local_net_env_snapshot_impl()
    }
    fn diagnostic_direct_endpoints(&self) -> Vec<String> {
        self.diagnostic_direct_endpoints_impl()
    }
    fn run_link_diagnostics(&self) -> Result<LinkDiagReport, String> {
        self.run_link_diagnostics_impl()
    }
    fn pre_paste_clipboard_sync(&self) {
        self.pre_paste_clipboard_sync_impl();
    }
    fn offered_remote_files_summary(&self) -> Option<OfferedRemoteFilesSummary> {
        self.offered_remote_files_summary_impl()
    }
    fn has_offered_remote_files(&self) -> bool {
        self.has_offered_remote_files_impl()
    }
    fn begin_virtual_file_drag_out(&self) -> Result<(), String> {
        self.begin_virtual_file_drag_out_impl()
    }
    fn save_offered_remote_files(&self) -> Result<String, String> {
        self.save_offered_remote_files_impl()
    }
}
