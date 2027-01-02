//! 主控制台设备改名/收藏/删除/WoL/重绑/预设/电源/焦点操作实现（自 `ui_bridge_devices.rs` 拆离）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_proto::{
    AccessMode, Device, DeviceId, LocalDeviceProvenance, QuickLaunchPreset, WakeOnLanConfig,
};
use nndesk_session_core::{
    ControlMessage, RemotePowerAction, ShutdownDeadline, ports::storage::DeviceRepository,
};
use nndesk_ui::{DeviceActionContext, i18n::t};
use tracing::warn;

use super::{DesktopUiBridge, await_off_gui};
use crate::{runtime::WindowCommand, session_bridge::is_real_gui_thread};

use super::devices::{resolve_device_for_action, resolve_device_for_action_with_context};

impl DesktopUiBridge {
    pub(super) fn rename_device_impl(
        &self,
        device_id: DeviceId,
        new_name: String,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.rename_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                let endpoint = device.endpoint_id.clone();
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .rename_synced_device_for_scope(&endpoint, new_name, &scope, generation)
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    let updated = rt
                        .directory
                        .rename_device(current.id, new_name)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 切换设备收藏：账号设备仅按账号投影值 PATCH `favorite`；本地收藏标记显式本地来源。
    pub(super) fn toggle_favorite_impl(&self, device_id: DeviceId) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.favorite_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) = resolve_device_for_action(&rt, device_id).await?;
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .toggle_synced_device_favorite_for_scope(
                            &device.endpoint_id,
                            &scope,
                            generation,
                        )
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    rt.account_sync
                        .ensure_device_mutation_context(None, generation)?;
                    let updated = rt
                        .directory
                        .set_favorite(current.id, !current.favorite)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 删除设备：账号设备只按账号投影解析并等待服务端 DELETE；本地设备直接删本地记录。
    pub(super) fn remove_device_impl(
        &self,
        device_id: DeviceId,
        context: DeviceActionContext,
    ) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.delete_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                if let Some(scope) = scope {
                    rt.account_sync
                        .delete_synced_device_for_scope(&device.endpoint_id, &scope, generation)
                        .await?;
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    rt.directory
                        .delete_device(current.id)
                        .await
                        .map_err(|e| e.to_string())?;
                    rt.bump_devices_data_version();
                }
                let deleted_id = device.id;
                let deleted_ep = device.endpoint_id.clone();
                let deleted_rule_ids = rt.remove_port_forward_rules_for_device(deleted_id);
                if let Err(err) = rt
                    .peer_credentials
                    .delete_unattended_password(&deleted_ep)
                    .await
                {
                    warn!(%deleted_id, "删除设备后清理已存无人值守密码失败：{err}");
                }
                let prefs = Arc::clone(&rt.prefs);
                let deleted_ep_for_prefs = deleted_ep.clone();
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    let bounds_res = prefs.remove_session_window_sizes_for_device(deleted_id);
                    let media_res =
                        prefs.remove_session_device_prefs(deleted_id, Some(&deleted_ep_for_prefs));
                    let pf_res =
                        prefs.remove_port_forward_rules_for_device(deleted_id, &deleted_rule_ids);
                    bounds_res.and(media_res).and(pf_res)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|res| res)
                {
                    warn!(%deleted_id, "删除设备后清理记忆偏好与端口映射规则失败：{err}");
                }
                rt.refresh_devices_cache_from_source().await?;
                Ok(())
            },
        )
    }

    /// 配置或清除设备 WoL：账号设备通过服务端 PATCH 确认并更新关联，本地设备更新本地资料。
    pub(super) fn configure_device_wol_impl(
        &self,
        device_id: DeviceId,
        wol: Option<WakeOnLanConfig>,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.wol_config_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .configure_synced_device_wol_for_scope(
                            &device.endpoint_id,
                            wol,
                            &scope,
                            generation,
                        )
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    let updated = rt
                        .directory
                        .configure_wol(current.id, wol)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 显式重新绑定本机主机；委派模式通过系统服务会话 IPC 传递一次性授权。
    pub(super) fn rebind_local_host_impl(&self) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.rebind_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        // 必须严格大于系统服务 IPC 的 15s 重绑定预算，避免桌面端先于服务端真实确认超时。
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(20),
            async move { rt.account_sync.rebind_local_host().await },
        )
    }

    /// 新增或更新设备快捷启动预设。
    pub(super) fn upsert_preset_impl(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.preset_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let (_, scope, generation) = resolve_device_for_action(&rt, device_id).await?;
                let updated = {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    rt.account_sync
                        .ensure_device_mutation_context(scope.as_ref(), generation)?;
                    rt.directory
                        .upsert_quick_launch_preset(current.id, preset)
                        .await
                        .map_err(|e| e.to_string())?
                };
                rt.bump_devices_data_version();
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 向目标设备发送电源或安全组合键指令：优先复用活跃远控会话，无会话时按需建立轻量控制通道并等待真实发送确认。
    pub(super) fn send_power_action_impl(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.power_requires_session").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let transport =
                    if let Some(session) = rt.find_viewer_session_for_effective_device(device_id) {
                        if session.snapshot().access_mode == AccessMode::ViewOnly {
                            return Err(t("desktop.device.power_forbidden_view_only").to_owned());
                        }
                        session
                            .active_transport()
                            .ok_or_else(|| t("desktop.device.session_not_connected").to_owned())?
                    } else {
                        let (_, transport, _) = rt
                            .get_or_connect_file_transport(device_id)
                            .await
                            .map_err(|err| err.to_string())?;
                        transport
                    };
                transport
                    .send_control(&ControlMessage::PowerAction(action))
                    .await
                    .map_err(|err| {
                        warn!("下发远端电源指令失败：{err}");
                        err.to_string()
                    })
            },
        )
    }

    /// 激活前置目标设备的活跃远控窗口。
    pub(super) fn focus_device_session_impl(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .last()
            .ok_or_else(|| t("desktop.device.active_window_not_found").to_owned())?;
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::FocusSessionWindow {
                session_id: session.session_id(),
            });
        Ok(())
    }

    /// 断开并关闭目标设备的全部远控窗口及缓存的免视频轻量 Plane 0+3 连接。
    pub(super) fn disconnect_device_sessions_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let sessions = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep);
        let evicted_lightweight = self
            .runtime
            .force_evict_file_transport_for_device(device_id);
        if sessions.is_empty() && evicted_lightweight == 0 {
            return Err(t("desktop.device.no_active_sessions").to_owned());
        }
        let tx = self.runtime.window_command_sender();
        for session in sessions {
            let sid = session.session_id();
            self.runtime.remove_viewer_session(sid);
            let _ = tx.send(WindowCommand::CloseSessionWindow { session_id: sid });
            self.runtime.runtime_handle.spawn(async move {
                let _ = session
                    .disconnect_and_stop(
                        t("desktop.device.disconnect_reason_console"),
                        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                    )
                    .await;
            });
        }
        Ok(())
    }

    /// 零阻塞判断指定设备是否为本地显式保存的跨网/外部设备（不属当前账号同步范围）。
    pub(super) fn is_explicit_local_device_impl(&self, device_id: &DeviceId) -> bool {
        let Some(dev) = self.runtime.resolve_device_record(*device_id) else {
            return false;
        };
        if dev.discovery_source == nndesk_proto::DeviceDiscoverySource::LanMdns {
            return false;
        }
        let account_state = self.runtime.account_sync.account_identity_state();
        match account_state {
            crate::account_sync::AccountIdentityState::SignedOut { .. } => true,
            crate::account_sync::AccountIdentityState::PendingIdentity { .. } => false,
            crate::account_sync::AccountIdentityState::Confirmed { .. } => {
                let guard = self
                    .runtime
                    .account_sync
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                !guard.synced_endpoints.contains(&dev.endpoint_id)
            }
        }
    }

    /// 零阻塞查询指定设备是否在 `SecretVault` 内存存在性缓存中存有记忆密码。
    pub(super) fn has_saved_peer_password_impl(&self, device_id: &DeviceId) -> bool {
        let Some(dev) = self.runtime.resolve_device_record(*device_id) else {
            return false;
        };
        self.runtime
            .peer_credentials
            .has_saved_password_cached(&dev.endpoint_id)
    }

    /// 清除指定设备在 `SecretVault` 中保存的无人值守访问密码并即时刷新控制台快照。
    pub(super) fn clear_saved_peer_password_impl(&self, device_id: DeviceId) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.delete_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let dev = rt
                    .resolve_device_record(device_id)
                    .ok_or_else(|| t("desktop.device.not_found").to_owned())?;
                rt.peer_credentials
                    .delete_unattended_password(&dev.endpoint_id)
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
                Ok(())
            },
        )
    }
}
