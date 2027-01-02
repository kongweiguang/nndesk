//! 账号会话提交、代次撤销、Vault 清理与登录失败回滚（`account_sync::tasks` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_core::ports::storage::{DeviceRepository, SecretVault};
use nndesk_proto::AccountScope;
use nndesk_ui::AccountSessionSnapshot;
use tracing::warn;

use super::super::{
    ACCOUNT_SESSION_LOGOUT_MARKER_JSON, ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager,
    DiscoveredRelayInfo, StoredAccountSession,
};

impl AccountSyncManager {
    /// 仅当当前登录会话代次仍等于 `expected_gen` 时执行本地清理，防止延迟 401 误杀新会话。
    pub(in crate::account::account_sync) async fn clear_local_session_if_generation(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        self.clear_local_session_impl(expected_gen).await
    }

    /// 在 `session_op_lock` 串行保护下原子核验代次、推进代次并清理所有会话状态。
    /// 设计约束：先立即撤销内存会话与动态信任再删除 Vault；删除失败时回写注销墓碑并向调用方传播错误。
    async fn clear_local_session_impl(&self, expected_gen: u64) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.clear_local_session_locked(expected_gen).await
    }

    /// 在调用方已持有 `session_op_lock` 时完成代次撤销与 Vault 清理，身份失配路径不得释放锁后再清理。
    pub(in crate::account::account_sync) async fn clear_local_session_locked(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(false);
        }
        let policy_res = self.revoke_session_memory_locked().await;
        let vault_res = match self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await {
            Ok(()) => Ok(()),
            Err(delete_err) => {
                // 删除失败时用墓碑覆盖旧凭据，防止下次启动静默恢复已注销账号。
                match self
                    .vault
                    .store_secret(
                        ACCOUNT_SESSION_VAULT_KEY,
                        ACCOUNT_SESSION_LOGOUT_MARKER_JSON,
                    )
                    .await
                {
                    Ok(()) => Err(nndesk_ui::i18n::tf(
                        "desktop.account.clear_vault_tombstone_written",
                        &[("error", &delete_err.to_string())],
                    )),
                    Err(marker_err) => Err(nndesk_ui::i18n::tf(
                        "desktop.account.clear_vault_tombstone_failed",
                        &[
                            ("error", &delete_err.to_string()),
                            ("marker_error", &marker_err.to_string()),
                        ],
                    )),
                }
            }
        };
        match (policy_res, vault_res) {
            (Ok(()), Ok(())) => Ok(true),
            (Err(policy_err), Ok(())) => Err(policy_err),
            (Ok(()), Err(vault_err)) => Err(vault_err),
            (Err(policy_err), Err(vault_err)) => Err(format!("{policy_err}；{vault_err}")),
        }
    }

    /// 在已持有 `session_op_lock` 时立即推进代次、清空内存会话与动态端点并发布重置策略；
    /// 不触碰 Vault，确保后续持久层失败也绝不会保留旧账号的内存访问权限。
    async fn revoke_session_memory_locked(&self) -> Result<(), String> {
        // 在任何 await 前同步清除服务 desired，防止 401/登出期间轮询重新推送旧 Bearer。
        if let Some(ref svc) = self.service_host {
            svc.push_account_session_async(None);
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            // 代次推进与内存会话/动态端点清除必须处于同一把状态锁内，避免并发读取到旧代次配新会话。
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            guard.session = None;
            guard.discovered_relay = DiscoveredRelayInfo::default();
            guard.last_synced_at = None;
            guard.last_synced_instant = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
            guard.local_host_unbound = false;
            guard.more_devices.clear();
        }
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        let cleared_gen = self.session_generation.load(Ordering::SeqCst);
        // 推进代次后立即同步清空旧账号缓存，绝不等待数据库查询完成再覆盖。
        if let Some(rt) = &runtime {
            rt.reset_cached_devices_for_current_session();
        }
        if let Some(rt) = runtime
            && let Ok(devices) = self.device_repo.list_local_devices().await
            && rt.set_cached_devices_for_current_session(None, cleared_gen, devices)
        {
            let _ = rt
                .window_cmd_tx
                .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);
        }
        let policy_res = self.apply_effective_access_policy();
        self.shutdown().await;
        policy_res
    }

    /// 登录/注册成功后的原子提交：先核验预认证代次并在 `session_op_lock` 内落盘 Vault/安装内存会话，
    /// 再执行初始注册与同步；同步失败时清理 Vault、内存与本次写入的账号设备关联，避免半登录残留。
    pub(in crate::account::account_sync) async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        user_id: String,
        token: String,
        attempt_gen: u64,
    ) -> Result<AccountSessionSnapshot, String> {
        let stale_error = || nndesk_ui::i18n::t("desktop.account.login_superseded").to_owned();
        if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
            return Err(stale_error());
        }
        let health_opt = self.api.health(&server_url).await.ok().map(|(h, _)| h);
        if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
            return Err(stale_error());
        }
        let relay_url = health_opt.as_ref().and_then(|h| h.relay_url.clone());
        let relay_quic_port = health_opt.as_ref().and_then(|h| h.relay_quic_port);
        let relay_quic_cert_pem = health_opt
            .as_ref()
            .and_then(|h| h.relay_quic_cert_pem.clone());

        let stored = StoredAccountSession {
            server_url,
            username,
            token,
            user_id: Some(user_id),
            relay_url: relay_url.clone(),
            relay_quic_port,
            relay_stun_ports: health_opt
                .as_ref()
                .and_then(|health| health.relay_stun_ports),
            relay_quic_cert_pem,
            nat_discovery: health_opt.as_ref().and_then(|h| h.nat_discovery.clone()),
        };
        let scope = stored
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|user_id| AccountScope::new(&stored.server_url, user_id));
        let discovered = health_opt
            .as_ref()
            .map(|health| DiscoveredRelayInfo {
                relay_url: health.relay_url.clone(),
                relay_quic_port: health.relay_quic_port,
                relay_stun_ports: health.relay_stun_ports,
                relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
                nat_discovery: health.nat_discovery.clone(),
            })
            .unwrap_or_default();
        let encoded = serde_json::to_vec(&stored).map_err(|err| {
            nndesk_ui::i18n::tf(
                "desktop.account.encode_session_failed",
                &[("error", &err.to_string())],
            )
        })?;

        // 候选阶段只做网络认证与健康探测；Vault 与内存会话必须在同一把会话锁内原子提交。
        let (installed_gen, policy_error) = {
            let _op_guard = self.session_op_lock.lock().await;
            if self.session_generation.load(Ordering::SeqCst) != attempt_gen {
                return Err(stale_error());
            }
            self.vault
                .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                .await
                .map_err(|err| {
                    nndesk_ui::i18n::tf(
                        "desktop.account.write_vault_failed",
                        &[("error", &err.to_string())],
                    )
                })?;
            let installed_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.session = Some(stored);
                guard.discovered_relay = discovered;
                guard.last_synced_at = None;
                guard.last_synced_instant = None;
                guard.last_sync_count = 0;
                guard.peer_hints.clear();
                guard.synced_endpoints.clear();
                guard.controller_endpoints.clear();
                guard.local_host_unbound = false;
                guard.more_devices.clear();
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                rt.reset_cached_devices_for_current_session();
            }
            let policy_result = self.apply_effective_access_policy();
            if policy_result.is_ok() {
                self.push_current_session_to_service_host();
            }
            (installed_gen, policy_result.err())
        };
        if let Some(err) = policy_error {
            self.rollback_failed_login(installed_gen, &scope).await;
            return Err(err);
        }

        // 首次强制注册必须绑定本次安装的 Scope/代次；缺少身份时不得降级为无上下文注册。
        let scope = match scope {
            Some(scope) => scope,
            None => {
                self.rollback_failed_login(installed_gen, &scope).await;
                return Err(nndesk_ui::i18n::t("desktop.account.login_missing_user_id").to_owned());
            }
        };
        let rollback_scope = Some(scope.clone());
        match self
            .register_local_and_sync_with_rebind_for_scope(true, &scope, installed_gen)
            .await
        {
            Ok(_) => {
                if self.session_generation.load(Ordering::SeqCst) != installed_gen {
                    self.rollback_failed_login(installed_gen, &rollback_scope)
                        .await;
                    return Err(stale_error());
                }
            }
            Err(err) => {
                self.rollback_failed_login(installed_gen, &rollback_scope)
                    .await;
                return Err(err);
            }
        }

        if let Some(url) = &relay_url {
            self.auto_apply_advertised_relay(url).await;
        }
        // 纯 STUN 服务器（无 `relay_url`）也必须把自建 STUN 站点推给端点（审计 P0-02）。
        if let Some(health) = &health_opt {
            self.apply_health_hint(health).await;
        }
        if self.session_generation.load(Ordering::SeqCst) == installed_gen {
            self.restart_heartbeat_task().await;
        }
        Ok(self.snapshot())
    }

    /// 登录初始同步失败时撤销本次提交：仅当当前会话仍是本次安装代次时清空 Vault/内存，
    /// 并在当前活跃范围不属于该账号时清理本次可能写入的账号设备关联，绝不覆盖更新登录。
    async fn rollback_failed_login(&self, installed_gen: u64, scope: &Option<AccountScope>) {
        if self.session_generation.load(Ordering::SeqCst) == installed_gen
            && let Err(err) = self.clear_local_session_if_generation(installed_gen).await
        {
            warn!("登录初始同步失败后清理本地会话失败：{err}");
        }
        if let Some(scope) = scope {
            let (current_scope, _) = self.current_scope_and_generation();
            if current_scope.as_ref() != Some(scope)
                && let Err(err) = self.device_repo.clear_account_scope(scope).await
            {
                warn!("登录初始同步失败后清理账号设备关联失败：{err}");
            }
        }
    }
}
