//! 主控制台 UI 桥接根实现（`DesktopUiBridge`）：
//! - **彻底清零 `runtime_handle.block_on(...)`**：GPUI 主线程调用一律 0ms 读内存缓存或投递异步任务 + `WindowCommand` 增量刷新；
//! - 后台工作线程（`cx.background_executor()`）或无头单测线程采用 Tokio 安全的有界 `sync_channel` 等待；
//! - 打通免视频流轻量 Plane 0+3 独立文件传输、按 `device_id` 隔离的端口映射与持久化远程终端入口。
//!
//! @author kongweiguang

mod account_apps;
mod device_ops;
mod devices;
mod drivers;
mod files_ports;
mod incoming;
mod ports;
mod service;
mod service_ops;
mod service_status;
mod settings;
mod tools_impl;
mod unattended;
mod unattended_tx;

use std::sync::Arc;

pub use drivers::{
    map_driver_health_to_snapshot, map_driver_health_to_snapshot_with_prefs,
    sync_host_capabilities_from_driver_report, validate_external_driver_url,
};
use nndesk_application::{
    RemotePowerAction,
    ports::{storage::AppSettings, transport::DiscoveredLanPeer},
};
use nndesk_domain::{
    Device, DeviceId, DeviceInfoItem, QuickLaunchPreset, RegistrationError, SessionId, TransferId,
};
use nndesk_ui::{
    AccountSessionSnapshot, DeviceActionContext, IncomingControllerSession, LocalNodeStatus,
    ServerProbeResult, SessionLaunchRequest, TransferProgressItem, UiAppBridge, UiExtraPreferences,
};
pub use ports::build_service_config_patch_for_ui_preferences;
pub(crate) use service::await_off_gui;
pub use service::{map_host_service_state_to_snapshot, probe_host_service_snapshot};
pub(crate) use service_ops::{is_isolated_runtime, schedule_self_relaunch_and_quit};

use crate::runtime::DesktopRuntime;
pub(super) use crate::runtime::map_ui_assist_auth_mode;

/// 注入 `MainConsoleView` 与 `FileTransferView` 的生产级 `UiAppBridge` 实现。
pub struct DesktopUiBridge {
    pub(crate) runtime: Arc<DesktopRuntime>,
}

impl DesktopUiBridge {
    /// 绑定桌面端组合根构造 `UiAppBridge` 实例。
    pub fn new(runtime: Arc<DesktopRuntime>) -> Arc<Self> {
        Arc::new(Self { runtime })
    }

    /// 按设备主键查找其 `EndpointIdentity` 字符串表示（零阻塞读内存缓存）。
    pub(crate) fn device_endpoint_str(&self, device_id: DeviceId) -> String {
        self.runtime
            .resolve_device_record(device_id)
            .map(|dev| dev.endpoint_id.as_str().to_owned())
            .unwrap_or_default()
    }
}

impl UiAppBridge for DesktopUiBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        self.local_node_status_impl()
    }
    fn local_share_ticket(&self) -> String {
        self.local_share_ticket_impl()
    }
    fn local_temporary_pin(&self) -> String {
        self.runtime.temporary_pin()
    }
    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.refresh_temporary_pin_impl()
    }
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.copy_to_clipboard_impl(text)
    }
    fn devices(&self) -> Vec<Device> {
        self.devices_impl()
    }
    fn more_devices(&self) -> Vec<DeviceInfoItem> {
        self.runtime.account_sync.more_devices_snapshot()
    }
    fn rebind_local_host(&self) -> Result<(), String> {
        self.rebind_local_host_impl()
    }
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.discovered_lan_peers_impl()
    }
    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        self.incoming_controllers_impl()
    }
    fn disconnect_incoming_controller(&self, session_id: SessionId) -> Result<(), String> {
        self.disconnect_incoming_controller_impl(session_id)
    }
    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        self.disconnect_all_incoming_controllers_impl()
    }
    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.runtime.transfer_manager.list_progress_items()
    }
    fn settings(&self) -> AppSettings {
        self.runtime.cached_settings()
    }
    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.save_settings_impl(draft, expected_revision)
    }

    fn rename_local_device(&self, new_name: String) -> Result<AppSettings, String> {
        self.rename_local_device_impl(new_name)
    }
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        self.runtime
            .launch_viewer_session(request)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
    fn open_session_with_options(
        &self,
        request: SessionLaunchRequest,
        remember_password: bool,
    ) -> Result<(), String> {
        self.runtime
            .launch_viewer_session_with_options(request, None, remember_password)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn is_explicit_local_device(&self, device_id: &DeviceId) -> bool {
        self.is_explicit_local_device_impl(device_id)
    }
    fn has_saved_peer_password(&self, device_id: &DeviceId) -> bool {
        self.has_saved_peer_password_impl(device_id)
    }
    fn clear_saved_peer_password(&self, device_id: DeviceId) -> Result<(), String> {
        self.clear_saved_peer_password_impl(device_id)
    }
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.wake_device_impl(device_id)
    }
    fn rename_device(
        &self,
        device_id: DeviceId,
        new_name: String,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        self.rename_device_impl(device_id, new_name, context)
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.toggle_favorite_impl(device_id)
    }
    fn toggle_recent_target_favorite(&self, target_input: &str) -> Result<Option<Device>, String> {
        self.toggle_recent_target_favorite_impl(target_input)
    }
    fn remove_device(
        &self,
        device_id: DeviceId,
        context: DeviceActionContext,
    ) -> Result<(), String> {
        self.remove_device_impl(device_id, context)
    }

    fn configure_device_wol(
        &self,
        device_id: DeviceId,
        wol: Option<nndesk_domain::WakeOnLanConfig>,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        self.configure_device_wol_impl(device_id, wol, context)
    }

    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.upsert_preset_impl(device_id, preset)
    }

    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        self.send_power_action_impl(device_id, action)
    }

    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_terminal_impl(device_id)
    }
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_port_forward_impl(device_id)
    }
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload_to_dir_impl(device_id, local_paths, "/incoming".to_owned())
    }

    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.cancel_transfer(transfer_id)
    }
    fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.pause_transfer(transfer_id)
    }
    fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.resume_transfer(transfer_id)
    }
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        self.retry_transfer_impl(transfer_id)
    }
    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        let target_ep = self.device_endpoint_str(*device_id);
        self.runtime
            .active_sessions_for_device(*device_id, &target_ep)
            .len()
    }
    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        self.focus_device_session_impl(*device_id)
    }
    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        self.disconnect_device_sessions_impl(*device_id)
    }
    fn recent_assist_targets(&self) -> Vec<String> {
        self.runtime.prefs.recent_assist_targets()
    }
    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.runtime.prefs.save_recent_assist_targets(targets)
    }
    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.runtime.account_sync.snapshot()
    }
    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        self.login_account_impl(server_url, username, password)
    }

    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        self.register_account_impl(server_url, username, password, invite_code)
    }

    fn logout_account(&self) -> Result<(), String> {
        self.logout_account_impl()
    }
    fn sync_account_devices(&self) -> Result<usize, String> {
        self.sync_account_devices_impl()
    }
    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        self.test_server_connection_impl(server_url)
    }
    fn probe_server_registration_policy(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        self.probe_server_registration_policy_impl(server_url)
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.runtime.prefs.ui_preferences()
    }
    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.save_ui_preferences_impl(prefs)
    }
    fn hardware_codec_status(&self) -> nndesk_ui::HardwareCodecStatusSnapshot {
        self.runtime.hardware_codec_status()
    }
    fn reprobe_hardware_codecs(&self) -> Result<nndesk_ui::HardwareCodecStatusSnapshot, String> {
        self.reprobe_hardware_codecs_impl()
    }
    fn set_hardware_codec_enabled(
        &self,
        enabled: bool,
    ) -> Result<nndesk_ui::HardwareCodecStatusSnapshot, nndesk_ui::bridge::HardwareCodecSettingError>
    {
        self.set_hardware_codec_enabled_impl(enabled)
    }
    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_impl(password)
    }
    fn set_unattended_password_with_operation(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.set_unattended_password_tracked_impl(operation_id, password)
    }

    fn clear_unattended_password_with_operation(
        &self,
        operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.clear_unattended_password_tracked_impl(operation_id, fallback_to_pin_only)
    }

    fn unattended_password_configured(&self) -> bool {
        self.unattended_password_configured_impl()
    }
    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.apply_custom_relay_impl(relay_url)
    }
    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload_to_dir_impl(device_id, local_paths, remote_dir)
    }
}
