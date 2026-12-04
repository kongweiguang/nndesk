//! 内存态 `UiAppBridge` 实现：用于集成测试与无网络环境下的真实领域状态闭环验证。
//!
//! 所有校验、状态机转移与 revision 乐观锁均真实执行，不伪造成功态。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{
    RemotePowerAction,
    ports::{storage::AppSettings, system::PlatformPermissionState, transport::DiscoveredLanPeer},
};
use nndesk_domain::{
    Device, DeviceId, EndpointIdentity, QuickLaunchApp, QuickLaunchPreset, TransferDirection,
    TransferId, TransferState,
};
use uuid::Uuid;

use super::{
    AccountSessionSnapshot, FsDirectoryListing, InstalledAppDescriptor, LocalNodeStatus,
    PortForwardRuleView, ServerProbeResult, SessionLaunchRequest, TransferProgressItem,
    UiAppBridge, UiExtraPreferences,
};

#[path = "bridge_memory_ext.rs"]
mod ext;
#[path = "bridge_memory_helpers.rs"]
mod helpers;
pub(super) use helpers::InMemoryBridgeState;

/// 内存态主控制台桥接实现，支持断言剪贴板、会话发起及设置乐观锁错误路径。
pub struct InMemoryUiBridge {
    pub(super) state: Mutex<InMemoryBridgeState>,
}

impl UiAppBridge for InMemoryUiBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        self.state
            .lock()
            .map(|g| g.node_status.clone())
            .unwrap_or_else(|_| {
                let fallback = EndpointIdentity::parse("nnd1local0000")
                    .unwrap_or_else(|_| unreachable!("静态标识满足长度与字符集约束"));
                LocalNodeStatus::ready_direct(fallback)
            })
    }

    fn local_share_ticket(&self) -> String {
        self.state
            .lock()
            .map(|g| g.share_ticket.clone())
            .unwrap_or_default()
    }

    fn local_temporary_pin(&self) -> String {
        self.state
            .lock()
            .map(|g| g.temporary_pin.clone())
            .unwrap_or_default()
    }

    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            guard.pin_counter = guard.pin_counter.wrapping_add(1);
            let value =
                (100_000u32 + (guard.pin_counter.wrapping_mul(173_205) % 900_000)) % 1_000_000;
            let pin = format!("{value:06}");
            guard.temporary_pin = pin.clone();
            Ok(pin)
        })
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.last_copied = Some(text.to_owned());
            Ok(())
        })
    }

    fn devices(&self) -> Vec<Device> {
        self.state
            .lock()
            .map(|g| g.devices.clone())
            .unwrap_or_default()
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.state
            .lock()
            .map(|g| g.lan_peers.clone())
            .unwrap_or_default()
    }

    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.state
            .lock()
            .map(|g| g.transfers.clone())
            .unwrap_or_default()
    }

    fn settings(&self) -> AppSettings {
        self.state
            .lock()
            .map(|g| g.settings.clone())
            .unwrap_or_default()
    }

    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.save_settings_checked(draft, expected_revision)
    }

    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        if request.target_input.trim().is_empty() && request.device_id.is_none() {
            return Err("请输入对端 EndpointId 或协助票据".to_owned());
        }
        self.with_mut(|guard| {
            if let Some(device_id) = request.device_id {
                *guard.active_sessions.entry(device_id).or_insert(0) += 1;
            }
            guard.launched_sessions.push(request);
            Ok(())
        })
    }

    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.with_ref(|guard| ext::wake_device(guard, device_id))
    }

    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        self.with_mut(|guard| ext::rename_device(guard, device_id, new_name))
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.with_mut(|guard| ext::toggle_favorite(guard, device_id))
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.with_mut(|guard| {
            let before = guard.devices.len();
            guard.devices.retain(|item| item.id != device_id);
            (guard.devices.len() != before)
                .then_some(())
                .ok_or_else(|| "未找到目标设备".to_owned())
        })
    }

    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.with_mut(|guard| ext::upsert_preset(guard, device_id, preset))
    }

    fn send_power_action(
        &self,
        device_id: DeviceId,
        _action: RemotePowerAction,
    ) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn start_file_upload(
        &self,
        _device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| ext::start_file_upload(guard, local_paths))
    }

    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::transition_transfer(guard, transfer_id, TransferState::Cancelled)
        })
    }

    fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| ext::transition_transfer(guard, transfer_id, TransferState::Paused))
    }

    fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::transition_transfer(guard, transfer_id, TransferState::InProgress)
        })
    }

    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        self.with_mut(|guard| ext::retry_transfer(guard, transfer_id))
    }

    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.active_sessions.get(device_id).copied())
            .unwrap_or(0)
    }

    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        if self.active_session_count(device_id) == 0 {
            return Err("当前未找到该设备的活跃远控窗口".to_owned());
        }
        Ok(())
    }

    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        self.with_mut(|guard| {
            if guard.active_sessions.remove(device_id).unwrap_or(0) == 0 {
                return Err("当前无活跃远控会话可断开".to_owned());
            }
            Ok(())
        })
    }

    fn recent_assist_targets(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.recent_assist_targets.clone())
            .unwrap_or_default()
    }

    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.recent_assist_targets = targets;
            Ok(())
        })
    }

    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.state
            .lock()
            .map(|g| g.account.clone())
            .unwrap_or_default()
    }

    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        self.with_mut(|guard| ext::login_account(guard, server_url, username, password))
    }

    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        if password.len() < 6 {
            return Err("密码长度至少为 6 位".to_owned());
        }
        self.login_account(server_url, username, password)
    }

    fn logout_account(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::logout_account(guard);
            Ok(())
        })
    }

    fn sync_account_devices(&self) -> Result<usize, String> {
        self.with_mut(ext::sync_account_devices)
    }

    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        ext::test_server_connection(server_url)
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.state
            .lock()
            .map(|g| g.ui_prefs.clone())
            .unwrap_or_default()
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::save_ui_preferences(guard, prefs);
            Ok(())
        })
    }

    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        if password.len() < 6 {
            return Err("无人值守密码长度至少为 6 位".to_owned());
        }
        self.with_mut(|guard| {
            guard.unattended_password_configured = true;
            Ok(())
        })
    }

    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.state
            .lock()
            .map(|g| g.port_forward_rules.clone())
            .unwrap_or_default()
    }

    fn port_forward_rules_for(&self, device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.filter_port_forward_rules(device_id)
    }

    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|guard| {
            ext::add_port_forward_rule(guard, device_id, local_port, remote_host, remote_port)
        })
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|guard| ext::toggle_port_forward_rule(guard, device_id, rule_id, enabled))
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.with_mut(|guard| ext::remove_port_forward_rule(guard, rule_id))
    }

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.with_mut(|guard| ext::apply_custom_relay(guard, relay_url))
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.state
            .lock()
            .map(|g| g.permission_state.clone())
            .unwrap_or_default()
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.opened_permission_settings.push(permission.to_owned());
            Ok(())
        })
    }

    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        self.with_mut(|guard| ext::upsert_quick_app(guard, device_id, app))
    }

    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        self.with_mut(|guard| ext::remove_quick_app(guard, device_id, app_id))
    }

    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        self.with_ref(|guard| ext::list_remote_installed_apps(guard, device_id))
    }

    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        self.with_mut(|guard| ext::launch_quick_app(guard, device_id, app))
    }

    fn local_hostname(&self) -> String {
        self.state
            .lock()
            .map(|g| g.local_hostname.clone())
            .unwrap_or_else(|_| "本机".to_owned())
    }

    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, ""))
    }

    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, path))
    }

    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.local_fs, parent_path, name))
    }

    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, ""))
    }

    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, path))
    }

    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        self.ensure_device_exists(device_id)?;
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.remote_fs, parent_path, name))
    }

    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| {
            ext::fs::enqueue_dir_transfers(
                guard,
                device_id,
                TransferDirection::Upload,
                local_paths,
                remote_dir,
            )
        })
    }

    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| {
            ext::fs::enqueue_dir_transfers(
                guard,
                device_id,
                TransferDirection::Download,
                remote_paths,
                local_dir,
            )
        })
    }

    fn pause_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::pause_all_transfers(g);
            Ok(())
        })
    }

    fn resume_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::resume_all_transfers(g);
            Ok(())
        })
    }

    fn cancel_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::cancel_all_transfers(g);
            Ok(())
        })
    }

    fn clear_finished_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::clear_finished_transfers(g);
            Ok(())
        })
    }
}
