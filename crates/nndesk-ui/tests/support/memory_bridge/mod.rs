//! 内存态 `UiAppBridge` 实现：用于集成测试与无网络环境下的真实领域状态闭环验证。
//!
//! 所有校验、状态机转移与 revision 乐观锁均真实执行，不伪造成功态。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_proto::{
    Device, DeviceId, DeviceInfoItem, EndpointIdentity, QuickLaunchPreset, RegistrationError,
    SessionId, TransferDirection, TransferId, TransferState, WakeOnLanConfig,
};
use nndesk_session_core::{
    RemotePowerAction,
    ports::{storage::AppSettings, transport::DiscoveredLanPeer},
};

use nndesk_ui::bridge::{
    AccountSessionSnapshot, AssistAuthMode, DeviceActionContext, IncomingControllerSession,
    LocalNodeStatus, ServerProbeResult, SessionLaunchRequest, TransferProgressItem, UiAppBridge,
    UiExtraPreferences,
};

mod ext;
pub(super) mod fs;
mod helpers;
mod tools_impl;
pub(crate) use helpers::InMemoryBridgeState;

/// 内存态主控制台桥接实现，支持断言剪贴板、会话发起及设置乐观锁错误路径。
pub struct InMemoryUiBridge {
    pub(crate) state: Mutex<InMemoryBridgeState>,
}

/// 让内存桥与真实后端共享同一上下文拒绝语义，避免测试桩接受过期弹窗操作。
fn ensure_device_action_context(
    state: &InMemoryBridgeState,
    expected: &DeviceActionContext,
) -> Result<(), String> {
    if state.account.device_action_context() == *expected {
        Ok(())
    } else {
        Err("账号会话已变更，请重新打开设备操作".to_string())
    }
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
        self.read_or_default(|g| g.share_ticket.clone())
    }

    fn local_temporary_pin(&self) -> String {
        self.read_or_default(|g| g.temporary_pin.clone())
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
            if let Some(err) = guard.fail_next_copy_to_clipboard.take() {
                return Err(err);
            }
            guard.last_copied = Some(text.to_owned());
            Ok(())
        })
    }

    fn devices(&self) -> Vec<Device> {
        self.read_or_default(|g| g.devices.clone())
    }

    fn more_devices(&self) -> Vec<DeviceInfoItem> {
        self.read_or_default(|g| g.more_devices.clone())
    }

    fn rebind_local_host(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.rebind_local_host_calls = guard.rebind_local_host_calls.saturating_add(1);
            if let Some(err) = guard.fail_next_rebind_local_host.take() {
                return Err(err);
            }
            if !guard.account.signed_in {
                return Err("请先登录自建服务器账号后再重新绑定本机".to_string());
            }
            guard.account.local_host_unbound = false;
            if guard.account.sync_summary.contains("本机已解绑") {
                guard.account.sync_summary = "本机已重新绑定".to_string();
            }
            Ok(())
        })
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.read_or_default(|g| g.lan_peers.clone())
    }

    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        self.read_or_default(|g| g.incoming_controllers.clone())
    }

    fn disconnect_incoming_controller(&self, session_id: SessionId) -> Result<(), String> {
        self.with_mut(|g| ext::disconnect_incoming_controller(g, session_id))
    }

    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            g.incoming_controllers.clear();
            Ok(())
        })
    }

    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.read_or_default(|g| g.transfers.clone())
    }

    fn settings(&self) -> AppSettings {
        self.read_or_default(|g| g.settings.clone())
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
        self.with_mut(|guard| {
            guard.wake_device_calls = guard.wake_device_calls.saturating_add(1);
            if let Some(err) = guard.fail_next_wake_device.take() {
                return Err(err);
            }
            ext::wake_device(guard, device_id)
        })
    }

    fn rename_device(
        &self,
        device_id: DeviceId,
        new_name: String,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            ensure_device_action_context(guard, &context)?;
            if let Some(err) = guard.fail_next_rename_device.take() {
                return Err(err);
            }
            ext::rename_device(guard, device_id, new_name)
        })
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.with_mut(|guard| ext::toggle_favorite(guard, device_id))
    }

    fn toggle_recent_target_favorite(&self, target_input: &str) -> Result<Option<Device>, String> {
        self.with_mut(|g| ext::toggle_recent_target_favorite(g, target_input))
    }

    fn remove_device(
        &self,
        device_id: DeviceId,
        context: DeviceActionContext,
    ) -> Result<(), String> {
        self.with_mut(|guard| {
            ensure_device_action_context(guard, &context)?;
            if let Some(err) = guard.fail_next_remove_device.take() {
                return Err(err);
            }
            let before = guard.devices.len();
            guard.devices.retain(|item| item.id != device_id);
            (guard.devices.len() != before)
                .then_some(())
                .ok_or_else(|| "未找到目标设备".to_string())
        })
    }

    /// 校验并保存或清除设备 WoL 配置，保持与真实桥接一致的领域校验与原子失败语义。
    fn configure_device_wol(
        &self,
        device_id: DeviceId,
        wol: Option<WakeOnLanConfig>,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            ensure_device_action_context(guard, &context)?;
            guard.configure_wol_calls = guard.configure_wol_calls.saturating_add(1);
            if let Some(err) = guard.fail_next_configure_wol.take() {
                return Err(err);
            }
            let device = guard
                .devices
                .iter_mut()
                .find(|item| item.id == device_id)
                .ok_or_else(|| "未找到目标设备".to_string())?;
            device
                .set_wol(wol, chrono::Utc::now())
                .map_err(|err| err.to_string())?;
            Ok(device.clone())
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
            return Err(nndesk_ui::i18n::t("common.bridge.err_no_active_device_window").to_owned());
        }
        Ok(())
    }

    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        self.with_mut(|guard| {
            if guard.active_sessions.remove(device_id).unwrap_or(0) == 0 {
                return Err(nndesk_ui::i18n::t(
                    "common.bridge.err_no_active_session_to_disconnect",
                )
                .to_owned());
            }
            Ok(())
        })
    }

    fn recent_assist_targets(&self) -> Vec<String> {
        self.read_or_default(|g| g.recent_assist_targets.clone())
    }

    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.recent_assist_targets = targets;
            Ok(())
        })
    }

    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.read_or_default(|g| g.account.clone())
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
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        if password.len() < 6 {
            return Err(RegistrationError::other("密码至少需要 6 位"));
        }
        let _normalized_invite = invite_code.map(str::trim).filter(|s| !s.is_empty());
        self.login_account(server_url, username, password)
            .map_err(RegistrationError::other)
    }

    fn logout_account(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            let clear_devices = guard.logout_clears_devices;
            ext::logout_account(guard);
            if clear_devices {
                guard.devices.clear();
                guard.more_devices.clear();
            }
            Ok(())
        })
    }

    fn sync_account_devices(&self) -> Result<usize, String> {
        self.with_mut(ext::sync_account_devices)
    }

    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        ext::test_server_connection(server_url)
    }

    fn probe_server_registration_policy(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        ext::probe_server_registration_policy(server_url)
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.read_or_default(|g| g.ui_prefs.clone())
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::save_ui_preferences(guard, prefs);
            Ok(())
        })
    }

    fn unattended_password_configured(&self) -> bool {
        self.read_or_default(|g| g.unattended_password_configured)
    }

    /// 校验并写入或清空内存态固定无人值守密码（空串清除配置，非空按字符数校验最少 6 位）。
    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        let trimmed = password.trim();
        if trimmed.is_empty() {
            return self.with_mut(|guard| {
                guard.unattended_password_configured = false;
                Ok(())
            });
        }
        if trimmed.chars().count() < 6 {
            return Err("无人值守密码长度至少需要 6 位".to_owned());
        }
        self.with_mut(|guard| {
            guard.unattended_password_configured = true;
            Ok(())
        })
    }

    /// 在同一状态锁事务中清除无人值守密码，并按需将外部验证方式回退为仅临时验证码。
    fn clear_unattended_password_with_operation(
        &self,
        _operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.with_mut(|guard| {
            guard.unattended_password_configured = false;
            if fallback_to_pin_only
                || guard.ui_prefs.assist_auth_mode == AssistAuthMode::UnattendedOnly
            {
                guard.ui_prefs.assist_auth_mode = AssistAuthMode::PinOnly;
            }
            Ok(true)
        })
    }

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.with_mut(|guard| ext::apply_custom_relay(guard, relay_url))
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
}
