//! 服务端权威设备名回拉与本机显式改名 `PATCH` 协调（`account_sync` 子模块）。
//!
//! 设计约束：回拉只更新本地设置、被控编排器与服务/mDNS 展示，绝不反向触发注册或 `PATCH`
//! 写回循环；显式改名先在 `sync_lock` 下等待服务端确认，再应用服务端规范化名称。
//! 锁序固定为 `sync_lock -> session_op_lock -> settings_save_lock`，会话切换/登出与设置落盘互斥，
//! 避免改名排队期间跨账号或登出后误写本地设置。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_proto::AccountScope;
use nndesk_session_core::ports::storage::{AppSettings, SettingsStore};
use tracing::warn;

use super::{AccountSyncManager, account_scope_from_session};
use crate::{runtime::WindowCommand, server_client::PatchDeviceRequest};

impl AccountSyncManager {
    /// 核验当前账号范围与会话代次仍与操作开始时一致；切换或登出后拒绝写入旧上下文。
    fn ensure_session_context_matches(
        &self,
        expected_gen: u64,
        expected_scope: &Option<AccountScope>,
    ) -> Result<(), String> {
        let (current_scope, current_gen) = self.device_mutation_context()?;
        if current_gen != expected_gen || current_scope != *expected_scope {
            return Err(nndesk_ui::i18n::t("desktop.account.session_switched_retry").to_owned());
        }
        Ok(())
    }

    /// 将服务端返回的本机权威名称应用到本地设置与运行态，绝不发起任何服务端写回。
    pub(super) async fn apply_server_pulled_host_name(
        &self,
        endpoint: &nndesk_proto::EndpointIdentity,
        server_name: &str,
        expected_gen: u64,
    ) -> Result<bool, String> {
        if *endpoint != self.effective_host_endpoint_id() {
            return Ok(false);
        }
        let (expected_scope, current_gen) = self.current_scope_and_generation();
        if current_gen != expected_gen {
            return Ok(false);
        }
        let trimmed = server_name.trim();
        if trimmed.is_empty() || nndesk_session_core::is_placeholder_device_name(trimmed) {
            return Ok(false);
        }
        let clean: String = trimmed.chars().take(64).collect();
        let current = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if clean == current {
            return Ok(false);
        }

        let _op_guard = self.session_op_lock.lock().await;
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(rt) = &runtime {
            rt.drain_settings_save_queue_locked().await;
        }
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        let current_settings = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        if current_settings.device_name == clean {
            *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = clean;
            return Ok(false);
        }
        let mut next = current_settings.clone();
        next.device_name = clean;
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        let saved = self
            .settings_store
            .save_if_revision_matches(&next, current_settings.revision)
            .await
            .map_err(|err| {
                nndesk_ui::i18n::tf(
                    "desktop.account.persist_pulled_name_failed",
                    &[("error", &err.to_string())],
                )
            })?;
        if self
            .ensure_session_context_matches(expected_gen, &expected_scope)
            .is_err()
        {
            return Ok(false);
        }
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = saved.device_name.clone();
        self.host_orchestrator.update_host_name(&saved.device_name);
        if let Some(rt) = &runtime {
            rt.commit_advertised_relay_settings(saved.clone());
        } else {
            // 无运行时时同步缓存，但保留内存中已与 OS 对账的自启与静默标志，避免后台设备名回拉覆盖。
            let mut updated = saved.clone();
            let cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            updated.launch_on_startup = cached.launch_on_startup;
            updated.launch_minimized_on_startup = cached.launch_minimized_on_startup;
            updated.language = cached.language;
            drop(cached);
            *self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = updated;
        }
        drop(_op_guard);
        if let Some(rt) = &runtime {
            if let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_platform::HostServiceConfigPatch {
                    device_name: Some(saved.device_name.clone()),
                    ..nndesk_platform::HostServiceConfigPatch::default()
                });
            } else if let Some(mdns) = &rt.lan_discovery
                && let Err(err) = crate::runtime::sync_lan_advertising(
                    mdns.as_ref(),
                    &saved.device_name,
                    saved.enable_lan_discovery,
                    saved.access_policy.allow_incoming,
                    false,
                )
                .await
            {
                warn!("回拉设备名后更新 mDNS 广播失败：{err}");
            }
            let _ = rt
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        } else if let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_platform::HostServiceConfigPatch {
                device_name: Some(saved.device_name.clone()),
                ..nndesk_platform::HostServiceConfigPatch::default()
            });
        }
        Ok(true)
    }

    /// 本机显式改名的唯一权威入口：已登录且有账号范围时先 PATCH 服务端并采用服务端规范名，
    /// 服务端失败绝不改写本地设置/缓存；未登录时仅本地落盘并同步运行态。
    pub async fn rename_local_host_authoritative(
        self: &Arc<Self>,
        new_name: String,
    ) -> Result<AppSettings, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(nndesk_ui::i18n::t("desktop.settings.device_name_empty").to_owned());
        }
        let clean: String = trimmed.chars().take(64).collect();
        // 在等待 sync_lock 之前捕获完整上下文，保证排队期间账号切换/登出后不会误用新会话。
        let (initial_scope, initial_session_opt, initial_endpoint, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let session = guard.session.clone();
            let scope = session.as_ref().and_then(account_scope_from_session);
            let endpoint = self.effective_host_endpoint_id();
            let generation = self.session_generation.load(Ordering::SeqCst);
            (scope, session, endpoint, generation)
        };
        let _sync_guard = self.lock_sync().await;
        self.ensure_session_context_matches(expected_gen, &initial_scope)?;

        let canonical_name =
            if let (Some(sess), Some(_scope)) = (&initial_session_opt, &initial_scope) {
                let req = PatchDeviceRequest {
                    name: Some(clean.clone()),
                    ..PatchDeviceRequest::default()
                };
                let view = match self
                    .api
                    .patch_device(
                        &sess.server_url,
                        &sess.token,
                        initial_endpoint.as_str(),
                        &req,
                    )
                    .await
                {
                    Ok(view) => view,
                    Err(err) => {
                        if err.is_unauthorized() {
                            drop(_sync_guard);
                            if let Err(clear_err) =
                                self.clear_local_session_if_generation(expected_gen).await
                            {
                                warn!("修改本机名称发现失效令牌，但清理本地会话失败：{clear_err}");
                            }
                        }
                        return Err(err.to_string());
                    }
                };
                if self
                    .ensure_session_context_matches(expected_gen, &initial_scope)
                    .is_err()
                {
                    return Err(nndesk_ui::i18n::t(
                        "desktop.account.session_switched_name_not_saved",
                    )
                    .to_owned());
                }
                let canonical = view.name.trim();
                if canonical.is_empty() {
                    clean
                } else {
                    canonical.chars().take(64).collect()
                }
            } else {
                clean
            };

        self.persist_authoritative_host_name(&canonical_name, expected_gen, &initial_scope)
            .await
    }

    /// 在 `sync_lock -> session_op_lock -> settings_save_lock` 保护下排空 GUI 队列后原子持久化本机名称，
    /// 并在落盘前后多次核验账号范围与代次，确保不会污染切换后的新账号或已登出的本地设置。
    async fn persist_authoritative_host_name(
        &self,
        clean_name: &str,
        expected_gen: u64,
        expected_scope: &Option<AccountScope>,
    ) -> Result<AppSettings, String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.ensure_session_context_matches(expected_gen, expected_scope)?;
        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        self.ensure_session_context_matches(expected_gen, expected_scope)?;
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(rt) = &runtime {
            rt.drain_settings_save_queue_locked().await;
        }
        self.ensure_session_context_matches(expected_gen, expected_scope)?;
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        self.ensure_session_context_matches(expected_gen, expected_scope)?;
        let saved = if current.device_name == clean_name {
            current
        } else {
            let mut next = current.clone();
            next.device_name = clean_name.to_owned();
            self.ensure_session_context_matches(expected_gen, expected_scope)?;
            self.settings_store
                .save_if_revision_matches(&next, current.revision)
                .await
                .map_err(|err| {
                    nndesk_ui::i18n::tf(
                        "desktop.account.persist_local_name_failed",
                        &[("error", &err.to_string())],
                    )
                })?
        };
        self.ensure_session_context_matches(expected_gen, expected_scope)?;
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = saved.device_name.clone();
        self.host_orchestrator.update_host_name(&saved.device_name);
        if let Some(rt) = &runtime {
            rt.commit_advertised_relay_settings(saved.clone());
        } else {
            *self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = saved.clone();
        }
        drop(_op_guard);
        if let Some(rt) = &runtime {
            if let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_platform::HostServiceConfigPatch {
                    device_name: Some(saved.device_name.clone()),
                    ..nndesk_platform::HostServiceConfigPatch::default()
                });
            } else if let Some(mdns) = &rt.lan_discovery
                && let Err(err) = crate::runtime::sync_lan_advertising(
                    mdns.as_ref(),
                    &saved.device_name,
                    saved.enable_lan_discovery,
                    saved.access_policy.allow_incoming,
                    false,
                )
                .await
            {
                warn!("显式修改本机名称后更新 mDNS 广播失败：{err}");
            }
            let _ = rt
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        } else if let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_platform::HostServiceConfigPatch {
                device_name: Some(saved.device_name.clone()),
                ..nndesk_platform::HostServiceConfigPatch::default()
            });
        }
        Ok(saved)
    }
}
