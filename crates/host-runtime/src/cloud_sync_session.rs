//! 服务端账号会话恢复及其自建中继提示。
//!
//! @author kongweiguang

use super::{
    HOST_ACCOUNT_SESSION_VAULT_KEY, HostAccountIdentityState, HostCloudSyncManager,
    confirmed_user_id,
};
use nndesk_net::CustomRelayHint;
use nndesk_platform::cloud::server_client::parse_pem_certs_to_der;
use nndesk_session_core::ports::{storage::SecretVault, transport::RelayPolicy};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, atomic::Ordering};
use tracing::{info, warn};

/// 与桌面端共享 Vault 格式，旧会话可以缺少自建中继发现信息。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredHostAccountSession {
    pub server_url: String,
    pub username: String,
    pub token: String,
    #[serde(default)]
    pub user_id: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub nat_discovery: Option<nndesk_platform::cloud::server_client::NatDiscovery>,
}

impl StoredHostAccountSession {
    /// 组装连接提示：STUN 站点与中继无关地生效，QAD 与证书只绑定到匹配的中继地址。
    ///
    /// 设计原因（审计 P0-02 / P0-03 / P1-10）：
    /// - 纯 STUN 服务器根本没有 `relay_url`，旧实现直接返回空提示，使自建 STUN 完全失效；
    /// - 逐中继 QAD 必须保留原始 `relay_url`，不能折成一条全局端口；
    /// - 服务器显式无 QAD 时必须记为关闭，否则 Iroh 默认 7842 会重新打开。
    fn relay_hint(&self, urls: &[String], policy: &RelayPolicy) -> CustomRelayHint {
        if matches!(policy, RelayPolicy::Disabled) {
            return CustomRelayHint::default();
        }
        let mut hint = CustomRelayHint::default();
        let discovery = self
            .nat_discovery
            .as_ref()
            .filter(|discovery| discovery.is_v2());
        if let Some(discovery) = discovery {
            for site in discovery.stun_sites.iter().take(8) {
                hint.add_stun_site_with_discovery(
                    &site.id,
                    &site.host,
                    site.ports,
                    site.supports_rfc5780,
                );
            }
        }

        let target = self
            .relay_url
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/');
        if target.is_empty()
            || !urls.iter().any(|url| {
                url.trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(target)
            })
        {
            return hint;
        }
        let advertised = self.relay_url.as_deref().unwrap_or_default();
        if hint.stun_addrs.is_empty() && hint.stun_hosts.is_empty() {
            hint =
                CustomRelayHint::from_stun_ports(self.relay_url.as_deref(), self.relay_stun_ports);
        }
        hint.extra_root_certs_der = parse_pem_certs_to_der(self.relay_quic_cert_pem.as_deref());
        if let Some(entry) = discovery.and_then(|discovery| discovery.qad_for_relay(advertised)) {
            hint.set_qad_configured(&entry.relay_url, &entry.host, entry.port);
            return hint;
        }
        if self.nat_discovery.is_some() && discovery.is_some() && self.relay_quic_port.is_none() {
            hint.set_qad_disabled(advertised);
            return hint;
        }
        if let Some(port) = self.relay_quic_port {
            hint.set_qad_configured_from_relay_url(advertised, advertised, port);
        }
        hint
    }
}

/// 首次绑定前即恢复匹配的证书与 STUN 站点，避免换绑期间上报旧的 UDP 端口。
pub fn extract_startup_custom_relay_hint(
    raw_session_bytes: Option<&[u8]>,
    policy: &RelayPolicy,
) -> CustomRelayHint {
    if matches!(policy, RelayPolicy::Disabled) {
        return CustomRelayHint::default();
    }
    let urls = match policy {
        RelayPolicy::Custom(urls) => urls.clone(),
        RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
    };
    raw_session_bytes
        .and_then(|raw| serde_json::from_slice::<StoredHostAccountSession>(raw).ok())
        .map(|stored| stored.relay_hint(&urls, policy))
        .unwrap_or_default()
}

impl HostCloudSyncManager {
    /// 策略切换使用与冷启动相同的匹配规则，避免信任其他服务的证书。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        let policy = RelayPolicy::Custom(urls.to_vec());
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .map(|sess| sess.relay_hint(urls, &policy))
            .unwrap_or_default()
    }

    /// 按当前策略返回与中继无关的 NAT 发现提示（纯 STUN 服务器部署，审计 P0-02）。
    pub fn nat_discovery_hint_for(&self, policy: &RelayPolicy) -> CustomRelayHint {
        let urls = match policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
        };
        let stored = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone();
        stored
            .map(|sess| sess.relay_hint(&urls, policy))
            .unwrap_or_default()
    }

    /// 通过 `/auth/me` 补全并确认 Host 会话身份，Vault 成功且代次匹配后才更新内存会话。
    pub(crate) async fn recover_account_identity(
        &self,
        expected_gen: u64,
    ) -> Result<String, String> {
        let sess = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            guard
                .session
                .clone()
                .ok_or_else(|| "账号会话已切换，操作已取消".to_string())?
        };
        let me = match self.api.me(&sess.server_url, &sess.token).await {
            Ok(me) => me,
            Err(err) if err.is_unauthorized() => {
                let _ = self.clear_session_if_generation(expected_gen).await;
                return Err(err.to_string());
            }
            Err(err) => {
                return Err(format!("账号身份尚未确认，请联网同步后重试：{err}"));
            }
        };
        let user_id = me.id.trim();
        if user_id.is_empty() {
            return Err("账号身份尚未确认：服务器返回了空用户 ID".to_string());
        }

        let _op_guard = self.session_op_lock.lock().await;
        let resolution = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            let current = guard
                .session
                .clone()
                .ok_or_else(|| "账号会话已切换，操作已取消".to_string())?;
            if let Some(existing) = confirmed_user_id(&current) {
                if existing == user_id {
                    return Ok(existing.to_string());
                }
                None
            } else {
                let mut updated = current;
                updated.user_id = Some(user_id.to_string());
                Some(updated)
            }
        };
        let Some(updated) = resolution else {
            let clear_result = self.clear_session_locked().await;
            drop(_op_guard);
            if let Err(clear_err) = clear_result {
                warn!("服务账号身份不匹配，但清理旧会话失败：{clear_err}");
            }
            return Err("账号身份已变化，请重新登录".to_string());
        };
        let encoded = serde_json::to_vec(&updated)
            .map_err(|err| format!("编码回填服务用户 ID 失败：{err}"))?;
        self.vault
            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("持久化回填服务用户 ID 失败：{err}"))?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
            {
                return Err("账号会话已切换，身份恢复结果已丢弃".to_string());
            }
            guard.session = Some(updated);
        }
        drop(_op_guard);
        self.apply_effective_access_policy()?;
        Ok(user_id.to_string())
    }

    /// 已确认身份直接复用；仅待确认会话进入共享恢复路径。
    pub(crate) async fn ensure_account_identity(
        &self,
        expected_gen: u64,
    ) -> Result<String, String> {
        if self.identity_state() == HostAccountIdentityState::Confirmed {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) == expected_gen
                && let Some(session) = guard.session.as_ref()
                && let Some(user_id) = confirmed_user_id(session)
            {
                return Ok(user_id.to_string());
            }
        }
        self.recover_account_identity(expected_gen).await
    }

    /// 先刷新并恢复中继提示再注册设备，确保首次心跳上报最终绑定的端口；
    /// `health()` 放在 `session_op_lock` 之外避免阻塞并发注销，其余 Vault 读写、内存提交与重启心跳均在锁内核对 `session_generation`（DEFECT-08 / Codex M02）。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let (mut stored, initial_gen) = {
            let _op_guard = self.session_op_lock.lock().await;
            let previous_gen = self.session_generation.load(Ordering::SeqCst);
            if previous_gen != 0 {
                return;
            }
            let Ok(Some(raw)) = self.vault.load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY).await else {
                return;
            };
            if self.session_generation.load(Ordering::SeqCst) != previous_gen {
                return;
            }
            let Ok(parsed) = serde_json::from_slice::<StoredHostAccountSession>(&raw) else {
                warn!("服务 Vault 中的云端账号会话 JSON 损坏，已忽略");
                return;
            };
            let next_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if self.session_generation.load(Ordering::SeqCst) != previous_gen {
                    return;
                }
                guard.install(parsed.clone());
                // 安装恢复会话也推进代次，既阻止重入恢复，也让后续迟到响应有明确的过期边界。
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            (parsed, next_gen)
        };
        if let Ok((health, _)) = self.api.health(&stored.server_url).await {
            let changed = stored.relay_url != health.relay_url
                || stored.relay_quic_port != health.relay_quic_port
                || stored.relay_stun_ports != health.relay_stun_ports
                || stored.relay_quic_cert_pem != health.relay_quic_cert_pem
                || stored.nat_discovery != health.nat_discovery;
            if changed {
                stored.relay_url = health.relay_url;
                stored.relay_quic_port = health.relay_quic_port;
                stored.relay_stun_ports = health.relay_stun_ports;
                stored.relay_quic_cert_pem = health.relay_quic_cert_pem;
                stored.nat_discovery = health.nat_discovery.clone();
                let _op_guard = self.session_op_lock.lock().await;
                if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                    return;
                }
                {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                        return;
                    }
                    guard.session = Some(stored.clone());
                }
                match serde_json::to_vec(&stored) {
                    Ok(encoded) => {
                        if let Err(err) = self
                            .vault
                            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
                            .await
                        {
                            warn!("回写刷新后的服务中继 QAD 元信息至加密 Vault 失败：{err}");
                        }
                    }
                    Err(err) => warn!("编码刷新后的服务账号会话失败：{err}"),
                }
            }
        }
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        // 启动恢复统一走身份 helper；已确认会话保留原有 /auth/me 令牌校验，旧会话离线则保持待确认。
        if let Err(err) = self.recover_account_identity(initial_gen).await {
            if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                return;
            }
            warn!("服务恢复会话暂无法确认用户身份，保留会话后台重试：{err}");
        }
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        if self.identity_state() == HostAccountIdentityState::Confirmed {
            match self.register_and_sync_once().await {
                Ok(count) => {
                    info!(username = %stored.username, devices = count, "系统服务已恢复云端账号登录态并完成本机上线注册")
                }
                Err(err) if !self.session_generation_matches(initial_gen) => {
                    // `recover_account_identity` 已在 `is_unauthorized()` 时清理会话并推进代次。
                    warn!("服务已保存的云端令牌失效或已切换，停止启动恢复：{err}");
                    return;
                }
                Err(err) => {
                    warn!("服务启动同步云端暂不可达，已保留会话由后台 30s 心跳自动重连：{err}")
                }
            }
        } else {
            warn!("服务会话身份尚未确认，跳过本次注册，等待手动同步或心跳恢复");
        }
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        self.restart_heartbeat_task().await;
    }
}
