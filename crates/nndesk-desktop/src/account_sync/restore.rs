//! 账号会话启动静默恢复、服务器健康探测与安全退出注销（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_session_core::ports::{storage::SecretVault, transport::TransportEndpoint};
use nndesk_ui::{RegistrationMode, ServerProbeResult};
use tracing::{debug, info, warn};

use super::{
    ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager, DiscoveredRelayInfo, StoredAccountSession,
    decode_stored_account_session_json,
};

impl AccountSyncManager {
    /// 启动时从 `EncryptedSecretVault` 静默恢复已保存的账号会话，刷新健康检查 QAD 提示并启动 30s 心跳。
    ///
    /// 设计约束：加载与写入内存会话在 `session_op_lock` 下推进 `session_generation` 并清除旧动态信任；
    /// 显式注销墓碑直接跳过恢复；等待 `api.me`/`health` 后若代次已变化则放弃过期覆盖。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let (stored, expected_gen) = {
            let _op_guard = self.session_op_lock.lock().await;
            let Ok(Some(raw)) = self.vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await else {
                return;
            };
            let decoded = match decode_stored_account_session_json(&raw) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    debug!("本地 Vault 没有可恢复的账号会话（空值或显式注销标记）");
                    return;
                }
                Err(err) => {
                    warn!("解码加密 Vault 云端会话失败，已忽略并保持离线模式：{err}");
                    return;
                }
            };
            let Ok(stored) = serde_json::from_str::<StoredAccountSession>(&decoded) else {
                warn!("加密 Vault 中的账号会话 JSON 已损坏，已忽略并保持离线模式");
                return;
            };
            let next_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if guard.session.is_some() {
                    return;
                }
                guard.discovered_relay = DiscoveredRelayInfo {
                    relay_url: stored.relay_url.clone(),
                    relay_quic_port: stored.relay_quic_port,
                    relay_stun_ports: stored.relay_stun_ports,
                    relay_quic_cert_pem: stored.relay_quic_cert_pem.clone(),
                    nat_discovery: stored.nat_discovery.clone(),
                };
                guard.session = Some(stored.clone());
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
            // 安装会话后立即重算策略，清除上一次登录遗留的动态同账号信任。
            if let Err(err) = self.apply_effective_access_policy() {
                warn!("恢复账号会话后清理旧动态信任策略失败：{err}");
            }
            (stored, next_gen)
        };
        match self.recover_account_identity(expected_gen).await {
            Ok(_) => {
                if !self.session_generation_matches(expected_gen) {
                    debug!("账号会话在启动恢复期间已被新登录或注销替代，忽略过期的恢复响应");
                    return;
                }
                info!(username = %stored.username, "已自动恢复自建服务器账号登录态");
                if let Ok((health, _)) = self.api.health(&stored.server_url).await {
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    if !self.record_discovered_health_if_generation(expected_gen, &health) {
                        return;
                    }
                    self.update_session_relay_metadata_and_persist(expected_gen, &health)
                        .await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    // 纯 STUN 服务器恢复时同样要把自建 STUN 站点推给端点（审计 P0-02）。
                    self.apply_health_hint(&health).await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                }
                self.push_current_session_to_service_host();
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                let _ = self.register_local_and_sync_with_rebind(false).await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                    if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                        let _ = rt.refresh_devices_cache_from_source().await;
                    }
                }
            }
            Err(err) if err.contains("unauthorized") => {
                warn!("已保存的账号令牌已失效，自动切回未登录状态：{err}");
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("失效账号会话清理本地凭据失败：{clear_err}");
                }
            }
            Err(err) => {
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                warn!("恢复账号态时暂未连通服务器，保留会话并在后台按心跳重试：{err}");
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                    if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                        let _ = rt.refresh_devices_cache_from_source().await;
                    }
                }
                self.run_next_offline_restore_hook_for_test();
            }
        }
    }

    /// 探测自建服务器 `/api/v1/health` 连通性，缓存 QAD 端口与证书固定信息并返回实测延迟与中继状态。
    pub async fn test_server_connection(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        self.record_discovered_health(&health);
        let effective_qad_port =
            health.effective_qad_port_for(health.relay_url.as_deref().unwrap_or_default());
        let relay_status = match (&health.relay_url, effective_qad_port) {
            (Some(url), Some(port)) => nndesk_ui::i18n::tf(
                "desktop.account.probe_relay_available_qad",
                &[
                    ("url", url),
                    ("port", &port.to_string()),
                    ("mode", &health.registration_mode),
                ],
            ),
            (Some(url), None) => nndesk_ui::i18n::tf(
                "desktop.account.probe_relay_available",
                &[("url", url), ("mode", &health.registration_mode)],
            ),
            (None, _) => nndesk_ui::i18n::tf(
                "desktop.account.probe_directory_only",
                &[("mode", &health.registration_mode)],
            ),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
            relay_url: health.relay_url,
            relay_quic_port: effective_qad_port,
            registration_mode: RegistrationMode::parse(&health.registration_mode),
            embedded_relay_enabled: health.embedded_relay_enabled,
        })
    }

    /// 退出登录（服务委派安全时序）：
    /// 0. 先立即清空内存会话、推进代次并撤销动态同账号信任（即使 Vault 删除失败也不会保留权限）；
    /// 1. 串行删除本地加密 Vault 会话凭据并在失败时写入注销墓碑，删除失败必须向上传播而非静默成功；
    /// 2. 委派模式下趁捕获的旧 Bearer 清理纯主控记录；服务清除必须重新持锁并核对注销代次，绝不能迟到的旧请求清空新登录；
    /// 3. 最后调用一次 `/api/v1/auth/logout` 尽力吊销令牌（远端失败仅记录日志，不影响本地注销结果）。
    pub async fn logout(&self) -> Result<(), String> {
        let (active, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.clone(),
                self.session_generation.load(Ordering::SeqCst),
            )
        };
        // 先完成本地内存与持久凭据撤销，避免远端网络耗时让旧会话继续持有动态信任。
        let clear_result = self.clear_local_session_if_generation(expected_gen).await;
        // 清理成功或在持久化失败前已经完成内存撤销时，本次注销恰好把代次推进了一次；
        // 后续远程等待期间若发生新登录，代次必然继续前进，旧注销必须放弃服务端清除。
        let logout_gen = expected_gen.wrapping_add(1);
        let may_clear_service = !matches!(&clear_result, Ok(false));
        if let Some(sess) = active {
            if let Some(ref svc) = self.service_host {
                let viewer_id = self.endpoint.local_endpoint_id();
                if let Err(err) = self
                    .api
                    .delete_device(&sess.server_url, &sess.token, viewer_id.as_str())
                    .await
                {
                    debug!("退出登录清理桌面纯主控节点记录失败（继续注销）：{err}");
                }
                if may_clear_service {
                    // DELETE 可能跨越新登录。重新取得 `session_op_lock` 后再次核对代次，
                    // 并在整个 IPC 期间持锁，确保清除只作用于本次已撤销的旧会话。
                    let _op_guard = self.session_op_lock.lock().await;
                    if self.session_generation.load(Ordering::SeqCst) == logout_gen {
                        if let Err(err) = svc.clear_cloud_session().await {
                            debug!("通知系统服务清理云端会话失败（继续注销）：{err}");
                        }
                    } else {
                        debug!("账号会话已在远程注销等待期间切换，跳过旧会话的服务端清除");
                    }
                }
            }
            if let Err(err) = self.api.logout(&sess.server_url, &sess.token).await {
                debug!("退出登录通知服务端吊销令牌失败（仍继续本地清理）：{err}");
            }
        }
        clear_result.map(|_| ())
    }
}
