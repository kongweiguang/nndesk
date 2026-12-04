//! 账号云同步、无人值守密码、设置持久化、快速启动远端应用与自更新桥接实现（`ui_bridge` 子模块）：
//! - 在真实 GPUI 主线程执行时采用内存缓存乐观同步 + 后台 Tokio 落盘（0ms 零阻塞）；
//! - 在后台执行器或无头测试线程执行时通过 `sync_channel` 有界等待完成（全文件零 `block_on`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    ControlMessage, InstalledAppDescriptor,
    ports::{
        storage::{AppSettings, SecretVault, SettingsStore},
        transport::{LanDiscovery, RelayPolicy},
    },
};
use nndesk_domain::{AccessMode, Device, DeviceId, QuickLaunchApp};
use nndesk_transport::{CustomRelayHint, validate_relay_policy};
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult, SessionLaunchRequest};
use tracing::warn;
use uuid::Uuid;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::{UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
    session_bridge::is_real_gui_thread,
    shared_peer::current_device_os,
};

impl DesktopUiBridge {
    /// 保存设置并应用自定义中继、自启动与主题广播（GPUI 主线程乐观零阻塞，测试线程确定性落盘）。
    pub(super) fn save_settings_impl(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        validate_relay_policy(&draft.relay_policy).map_err(|err| err.to_string())?;
        draft
            .access_policy
            .validate()
            .map_err(|err| err.to_string())?;
        draft
            .default_profile
            .validate()
            .map_err(|err| err.to_string())?;

        if is_real_gui_thread() {
            let current = self.runtime.cached_settings();
            if current.revision != expected_revision {
                return Err(format!(
                    "设置修订号冲突：期望 #{expected_revision}，当前 #{}",
                    current.revision
                ));
            }
            let mut optimistic = draft.clone();
            optimistic.revision = expected_revision.saturating_add(1);
            self.runtime.update_cached_settings(optimistic.clone());
            self.runtime.account_sync.update_base_policy_and_name(
                optimistic.access_policy.clone(),
                optimistic.device_name.clone(),
            )?;
            self.runtime
                .prefs
                .apply_auto_start(optimistic.launch_on_startup)?;
            self.runtime
                .notify_theme_changed(optimistic.theme, optimistic.reduce_motion);

            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                match rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                {
                    Ok(saved) => {
                        rt.update_cached_settings(saved.clone());
                        let relay_hint = match &saved.relay_policy {
                            RelayPolicy::Custom(urls) => {
                                rt.account_sync.custom_relay_hint_for(urls)
                            }
                            _ => CustomRelayHint::default(),
                        };
                        let _ = rt
                            .endpoint
                            .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                            .await;
                        if let Some(mdns) = &rt.lan_discovery {
                            let _ = if saved.enable_lan_discovery {
                                mdns.start_advertising(&saved.device_name, current_device_os())
                                    .await
                            } else {
                                mdns.stop_advertising().await
                            };
                        }
                        let _ = rt
                            .window_cmd_tx
                            .send(WindowCommand::RefreshConsoleSnapshots);
                    }
                    Err(err) => warn!("后台异步落盘设置失败：{err}"),
                }
            });
            return Ok(optimistic);
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let saved = rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                    .map_err(|err| err.to_string())?;
                rt.update_cached_settings(saved.clone());
                let relay_hint = match &saved.relay_policy {
                    RelayPolicy::Custom(urls) => rt.account_sync.custom_relay_hint_for(urls),
                    _ => CustomRelayHint::default(),
                };
                rt.endpoint
                    .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                    .await
                    .map_err(|err| err.to_string())?;
                rt.account_sync.update_base_policy_and_name(
                    saved.access_policy.clone(),
                    saved.device_name.clone(),
                )?;
                rt.prefs.apply_auto_start(saved.launch_on_startup)?;
                if let Some(mdns) = &rt.lan_discovery {
                    let mdns_res = if saved.enable_lan_discovery {
                        mdns.start_advertising(&saved.device_name, current_device_os())
                            .await
                    } else {
                        mdns.stop_advertising().await
                    };
                    if let Err(err) = mdns_res {
                        warn!("更新局域网 mDNS 广播状态失败：{err}");
                    }
                }
                rt.notify_theme_changed(saved.theme, saved.reduce_motion);
                Ok(saved)
            },
        )
    }

    pub(super) fn apply_custom_relay_impl(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim().trim_end_matches('/').to_owned();
        let policy = RelayPolicy::Custom(vec![trimmed]);
        validate_relay_policy(&policy).map_err(|err| err.to_string())?;
        let current = self.runtime.cached_settings();
        let expected_rev = current.revision;
        let mut next = current;
        next.relay_policy = policy;
        self.save_settings_impl(next, expected_rev)
    }

    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err("无人值守访问密码长度至少需要 6 位".to_owned());
        }
        if trimmed.is_empty() {
            self.runtime.host_orchestrator.set_unattended_secret(None);
        } else {
            self.runtime
                .host_orchestrator
                .set_unattended_secret(Some(trimmed.as_bytes().to_vec()));
            if !self.runtime.prefs.has_explicit_ui_preferences() {
                self.runtime
                    .host_orchestrator
                    .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
            }
        }
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            if trimmed.is_empty() {
                rt.password_store
                    .clear_password()
                    .await
                    .map_err(|e| e.to_string())?;
                rt.vault
                    .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                    .await
                    .map_err(|e| e.to_string())
            } else {
                let secret = zeroize::Zeroizing::new(trimmed.as_bytes().to_vec());
                rt.password_store
                    .set_password(&trimmed)
                    .await
                    .map_err(|e| e.to_string())?;
                rt.vault
                    .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                    .await
                    .map_err(|e| e.to_string())
            }
        };
        if is_real_gui_thread() {
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = fut.await {
                    warn!("后台持久化无人值守密码失败：{err}");
                }
            });
            Ok(())
        } else {
            await_off_gui(&self.runtime.runtime_handle, Duration::from_secs(10), fut)
        }
    }

    pub(super) fn login_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.login(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn register_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.register(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn logout_account_impl(&self) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move { sync.logout().await },
        )
    }

    pub(super) fn sync_account_devices_impl(&self) -> Result<usize, String> {
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move {
                let count = rt.account_sync.sync_devices().await?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(count)
            },
        )
    }

    pub(super) fn test_server_connection_impl(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.test_server_connection(&url).await },
        )
    }

    pub(super) fn upsert_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            let dev = list
                .iter_mut()
                .find(|d| d.id == device_id)
                .ok_or_else(|| "未找到目标设备".to_owned())?;
            dev.upsert_quick_app(app.clone(), chrono::Utc::now())
                .map_err(|e| e.to_string())?;
            let updated = dev.clone();
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt.directory.upsert_quick_launch_app(device_id, app).await;
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(updated);
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let updated = rt
                    .directory
                    .upsert_quick_launch_app(device_id, app)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(updated)
            },
        )
    }

    pub(super) fn remove_quick_app_impl(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            let dev = list
                .iter_mut()
                .find(|d| d.id == device_id)
                .ok_or_else(|| "未找到目标设备".to_owned())?;
            let _ = dev.remove_quick_app(app_id, chrono::Utc::now());
            let updated = dev.clone();
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt
                    .directory
                    .remove_quick_launch_app(device_id, app_id)
                    .await;
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(updated);
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let updated = rt
                    .directory
                    .remove_quick_launch_app(device_id, app_id)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(updated)
            },
        )
    }

    pub(super) fn list_remote_installed_apps_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        let active_session = self
            .runtime
            .find_viewer_session_for_effective_device(device_id);
        if is_real_gui_thread() {
            if let Some(ref session) = active_session {
                let cached = session.cached_installed_apps();
                if !cached.is_empty() {
                    return Ok(cached);
                }
            }
            let light_cached = self.runtime.cached_lightweight_installed_apps(device_id);
            if !light_cached.is_empty() {
                return Ok(light_cached);
            }
            return Err("内部安全拦截：请通过后台异步执行器扫描远端已安装应用列表".to_owned());
        }

        if let Some(session) = active_session
            && let Some(transport) = session.active_transport()
        {
            let waiter = session.register_installed_apps_waiter();
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(6),
                async move {
                    transport
                        .send_control(&ControlMessage::ListInstalledApps)
                        .await
                        .map_err(|err| format!("请求远端已安装应用列表失败：{err}"))?;
                    match tokio::time::timeout(Duration::from_secs(5), waiter).await {
                        Ok(Ok(apps)) => Ok(apps),
                        _ => {
                            let cached = session.cached_installed_apps();
                            if !cached.is_empty() {
                                Ok(cached)
                            } else {
                                Err("等待被控端返回已安装应用列表超时，请手动输入应用路径"
                                    .to_owned())
                            }
                        }
                    }
                },
            );
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { rt.query_installed_apps_via_lightweight(device_id).await },
        )
    }

    pub(super) fn launch_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        if let Some(session) = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .rev()
            .find(|s| {
                s.snapshot().access_mode == AccessMode::FullControl
                    && s.active_transport().is_some()
            })
            && let Some(transport) = session.active_transport()
        {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::FocusSessionWindow {
                    session_id: session.session_id(),
                });
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = transport
                    .send_control(&ControlMessage::LaunchRemoteApp {
                        name: app.name,
                        executable_path: app.executable_path,
                        args: app.args,
                    })
                    .await
                {
                    warn!("向活跃远控会话发送快速启动应用指令失败：{err}");
                }
            });
            return Ok(());
        }

        let device = self
            .runtime
            .resolve_device_record(device_id)
            .ok_or_else(|| "未找到目标设备记录，无法启动远端应用".to_owned())?;
        let request = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: device.default_profile,
            preferred_display_id: None,
        };
        self.runtime
            .launch_viewer_session_with_app(request, Some(app))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}
