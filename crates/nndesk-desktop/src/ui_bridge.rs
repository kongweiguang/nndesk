//! 主控制台 UI 桥接根实现（`DesktopUiBridge`）：
//! - **彻底清零 `runtime_handle.block_on(...)`**：GPUI 主线程调用一律 0ms 读内存缓存或投递异步任务 + `WindowCommand` 增量刷新；
//! - 后台工作线程（`cx.background_executor()`）或无头单测线程采用 Tokio 安全的有界 `sync_channel` 等待；
//! - 打通免视频流轻量 Plane 0+3 独立文件传输、按 `device_id` 隔离的端口映射与持久化远程终端入口。
//!
//! @author kongweiguang

#[path = "ui_bridge_account_apps.rs"]
mod account_apps;
#[path = "ui_bridge_devices.rs"]
mod devices;
#[path = "ui_bridge_files_ports.rs"]
mod files_ports;
#[path = "ui_bridge_ports.rs"]
mod ports;

use std::{
    future::Future,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use nndesk_application::{
    InstalledAppDescriptor, RemotePowerAction,
    ports::{
        storage::AppSettings,
        system::{ClipboardPayload, ClipboardPort, PlatformPermissionState},
        transport::{DiscoveredLanPeer, TransportEndpoint},
    },
};
use nndesk_domain::{Device, DeviceId, QuickLaunchApp, QuickLaunchPreset, TransferId};
use nndesk_ui::{
    AccountSessionSnapshot, FsDirectoryListing, LocalNodeStatus, PortForwardRuleView,
    ServerProbeResult, SessionLaunchRequest, TransferProgressItem, UiAppBridge, UiExtraPreferences,
    UpdateStatusSnapshot,
};
use uuid::Uuid;

use crate::{
    file_browser_client::{create_local_dir, list_local_dir, list_local_roots, local_hostname},
    runtime::{DesktopRuntime, WindowCommand, map_ui_assist_auth_mode},
    session_bridge::is_real_gui_thread,
    shared_peer::current_device_os,
};

/// 在非 GPUI 主渲染线程（后台执行器或无头测试线程）有界等待 Tokio 异步任务完成，全模块严禁使用 `block_on`。
pub(crate) fn await_off_gui<T, Fut>(
    runtime_handle: &tokio::runtime::Handle,
    timeout: Duration,
    fut: Fut,
) -> Result<T, String>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    if is_real_gui_thread() {
        return Err("内部安全拦截：禁止在 GPUI 主渲染线程同步等待网络或磁盘 I/O".to_owned());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    runtime_handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err("等待后台异步操作响应超时".to_owned()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("后台异步运行时已关闭".to_owned()),
    }
}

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
        let settings = self.runtime.cached_settings();
        match self.runtime.endpoint.local_peer_address() {
            Ok(addr) => self
                .runtime
                .directory
                .generate_share_ticket(addr, Some(settings.device_name), Some(current_device_os()))
                .unwrap_or_else(|_| self.runtime.endpoint.local_endpoint_id().to_string()),
            Err(_) => self.runtime.endpoint.local_endpoint_id().to_string(),
        }
    }

    fn local_temporary_pin(&self) -> String {
        self.runtime.temporary_pin()
    }

    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.runtime.rotate_pin().map_err(|err| err.to_string())
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        let payload = ClipboardPayload::Text(text.to_owned());
        if is_real_gui_thread() {
            let clip = Arc::clone(&self.runtime.clipboard);
            self.runtime.runtime_handle.spawn(async move {
                let _ = clip.write(&payload).await;
            });
            return Ok(());
        }
        let clip = Arc::clone(&self.runtime.clipboard);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(4),
            async move { clip.write(&payload).await.map_err(|e| e.to_string()) },
        )
    }

    fn devices(&self) -> Vec<Device> {
        if is_real_gui_thread() {
            self.runtime.trigger_background_devices_refresh();
            return self.runtime.cached_devices();
        }
        let rt = Arc::clone(&self.runtime);
        if let Ok(fresh) = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(5),
            async move {
                rt.directory
                    .list_merged_devices()
                    .await
                    .map_err(|e| e.to_string())
            },
        ) {
            self.runtime.set_cached_devices(fresh.clone());
            return fresh;
        }
        self.runtime.cached_devices()
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.runtime
            .lan_discovery
            .as_ref()
            .map(|mdns| mdns.discovered_peers_at(Instant::now()))
            .unwrap_or_default()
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

    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        self.runtime
            .launch_viewer_session(request)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.wake_device_impl(device_id)
    }

    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        self.rename_device_impl(device_id, new_name)
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.toggle_favorite_impl(device_id)
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.remove_device_impl(device_id)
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
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenConsolePortForwardDrawer {
                device_id: Some(device_id),
            })
            .map_err(|err| format!("发送打开端口映射抽屉指令失败：{err}"))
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
    ) -> Result<AccountSessionSnapshot, String> {
        self.register_account_impl(server_url, username, password)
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

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.runtime.prefs.ui_preferences()
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.save_ui_preferences_impl(prefs)
    }

    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_impl(password)
    }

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

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.apply_custom_relay_impl(relay_url)
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.runtime.permission_checker.check_permissions()
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        self.runtime
            .permission_checker
            .open_permission_settings(permission)
            .map_err(|err| err.to_string())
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
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenFileTransferWindow { device_id })
            .map_err(|err| format!("发送打开文件传输窗口指令失败：{err}"))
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

    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload_to_dir_impl(device_id, local_paths, remote_dir)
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
}
