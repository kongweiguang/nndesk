//! `DesktopUiBridge` 扩展工具与宿主机能力子接口（`UiAppBridgeTools`）实现。
//!
//! 拆离自 `ui_bridge/mod.rs` 以保持单文件 `<= 500` 行高内聚。
//!
//! @author kongweiguang

use nndesk_proto::{
    Device, DeviceId, LinkDiagReport, PeerNetEnvSnapshot, QuickAppLaunchMode, QuickLaunchApp,
};
use nndesk_session_core::{InstalledAppDescriptor, ports::system::PlatformPermissionState};
use nndesk_ui::{
    ConsoleLinkDiagOutcome, FsDirectoryListing, HostServiceStatusSnapshot, LocalNetProbeSnapshot,
    PeripheralDriverSnapshot, PortForwardRuleView, TransferProgressItem, UiAppBridgeTools,
    UpdateStatusSnapshot,
};
use uuid::Uuid;

use super::DesktopUiBridge;
use crate::file_browser_client::{
    create_local_dir, list_local_dir, list_local_roots, local_hostname,
};

impl UiAppBridgeTools for DesktopUiBridge {
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.port_forward_rules_impl()
    }
    fn port_forward_rules_for(&self, device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.port_forward_rules_for_impl(device_id)
    }
    fn is_local_port_available(&self, local_port: u16) -> bool {
        self.is_local_port_available_impl(local_port)
    }
    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_impl(device_id, local_port, remote_host, remote_port)
    }

    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_named_impl(device_id, name, local_port, remote_host, remote_port)
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.toggle_port_forward_rule_impl(device_id, rule_id, enabled)
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.remove_port_forward_rule_impl(rule_id)
    }
    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.runtime.permission_checker.check_permissions()
    }
    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        let _ = self
            .runtime
            .permission_checker
            .request_missing_permissions();
        self.runtime
            .permission_checker
            .open_permission_settings(permission)
            .map_err(|err| err.to_string())
    }

    /// 直接转交完整目录，避免旧描述符丢失检索字段。
    fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<nndesk_session_core::ports::system::RemoteAppCatalogEntry>, String> {
        DesktopUiBridge::list_remote_apps_v2(self, device_id)
    }
    /// 独立模式使用专用目录，保持与宿主可附着目标一致。
    fn list_remote_standalone_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<nndesk_session_core::ports::system::RemoteAppCatalogEntry>, String> {
        DesktopUiBridge::list_remote_standalone_apps(self, device_id)
    }
    /// 图标与目录独立，图标失败不阻塞勾选。
    fn fetch_remote_app_icons(
        &self,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        DesktopUiBridge::fetch_remote_app_icons(self, device_id, paths)
    }
    /// 委托单笔事务，失败时选择器仍持有原始选择。
    fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        DesktopUiBridge::batch_add_quick_apps(self, device_id, mode, apps)
    }
    /// 仅改动目标模式，禁止回写整份设备快照。
    fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        DesktopUiBridge::reorder_quick_apps(self, device_id, mode, ordered_ids)
    }
    /// 以持久化成功作为页签切换的确认。
    fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        DesktopUiBridge::set_device_last_app_tab(self, device_id, mode)
    }
    /// 独立会话拥有独立入口，不隐式复用桌面启动。
    fn launch_standalone_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        DesktopUiBridge::launch_standalone_app(self, device_id, app)
    }
    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        self.upsert_quick_app_impl(device_id, app)
    }
    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        self.remove_quick_app_impl(device_id, app_id)
    }
    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        self.list_remote_installed_apps_impl(device_id)
    }

    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        self.launch_quick_app_impl(device_id, app)
    }
    fn open_file_transfer_window(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_file_transfer_window_impl(device_id)
    }
    fn local_hostname(&self) -> String {
        local_hostname()
    }
    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        list_local_roots()
    }
    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        list_local_dir(path)
    }
    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        create_local_dir(parent_path, name)
    }
    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        self.list_remote_roots_impl(device_id)
    }
    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        self.list_remote_dir_impl(device_id, path)
    }

    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        self.create_remote_dir_impl(device_id, parent_path, name)
    }

    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_download_to_dir_impl(device_id, remote_paths, local_dir)
    }

    fn pause_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.pause_all()
    }
    fn resume_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.resume_all()
    }
    fn cancel_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.cancel_all()
    }
    fn clear_finished_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.clear_finished()
    }
    fn update_status(&self) -> UpdateStatusSnapshot {
        self.runtime.update_manager.status_snapshot()
    }
    fn check_for_updates(&self) -> Result<(), String> {
        self.runtime.update_manager.check_for_updates()
    }
    fn download_update(&self) -> Result<(), String> {
        self.runtime.update_manager.download_update()
    }
    fn cancel_update_download(&self) -> Result<(), String> {
        self.runtime.update_manager.cancel_download()
    }
    fn install_update_and_restart(&self) -> Result<(), String> {
        self.runtime.update_manager.install_and_restart()
    }
    fn open_releases_page(&self) -> Result<(), String> {
        self.runtime.update_manager.open_releases_page()
    }
    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        self.peripheral_driver_snapshot_impl()
    }
    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        self.refresh_peripheral_drivers_impl()
    }
    fn install_virtual_display_driver(&self) -> Result<String, String> {
        self.install_virtual_display_driver_impl()
    }
    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        self.enable_steam_virtual_audio_impl()
    }
    fn open_external_driver_url(&self, url: &str) -> Result<(), String> {
        self.open_external_driver_url_impl(url)
    }
    fn host_service_status(&self) -> HostServiceStatusSnapshot {
        self.host_service_status_impl()
    }
    fn enable_host_service(&self) -> Result<String, String> {
        self.enable_host_service_impl()
    }
    fn disable_host_service(&self) -> Result<String, String> {
        self.disable_host_service_impl()
    }
    fn retry_host_service_connection(&self) -> Result<HostServiceStatusSnapshot, String> {
        self.retry_host_service_connection_impl()
    }
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        self.local_net_env_snapshot_impl()
    }
    fn local_net_probe_snapshot(&self) -> LocalNetProbeSnapshot {
        self.local_net_probe_snapshot_impl()
    }
    fn run_link_diagnostics(&self) -> Result<(LinkDiagReport, bool), String> {
        self.run_link_diagnostics_impl()
    }
    fn run_console_link_diagnostics(&self) -> Result<ConsoleLinkDiagOutcome, String> {
        self.run_console_link_diagnostics_impl()
    }
}
