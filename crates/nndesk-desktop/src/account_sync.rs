//! 自建服务器账号与设备同步管理器（`AccountSyncManager`）：
//! 负责加密保存/恢复 Bearer Token（经 `EncryptedSecretVault`）、登录后自动绑定本机与 30s 心跳、
//! 云端设备在线态与直连地址同步、同账号免 PIN 信任白名单注入及退出注销清理。
//!
//! @author kongweiguang

#[path = "account_sync_tasks.rs"]
mod tasks;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::{AppSettings, SecretVault, SettingsStore},
        transport::{PeerAddress, RelayPolicy},
    },
};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_infrastructure::{EncryptedSecretVault, SqliteDeviceRepository, TomlSettingsStore};
use nndesk_transport::{CustomRelayHint, IrohTransportEndpoint};
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::server_client::{
    PatchDeviceRequest, ServerApiClient, ServerHealthResponse, parse_pem_certs_to_der,
};
use tasks::urls_contain_relay;

pub(crate) const ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 加密存储在 `EncryptedSecretVault` 中的持久化账号会话凭据（新增字段使用 `serde(default)` 兼容旧版本）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAccountSession {
    pub(crate) server_url: String,
    pub(crate) username: String,
    pub(crate) token: String,
    pub(crate) relay_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_quic_port: Option<u16>,
    #[serde(default)]
    pub(crate) relay_quic_cert_pem: Option<String>,
}

/// 最近一次从 `/api/v1/health` 发现的自建中继元信息（含 QAD UDP 端口与证书固定 PEM）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveredRelayInfo {
    pub(crate) relay_url: Option<String>,
    pub(crate) relay_quic_port: Option<u16>,
    pub(crate) relay_quic_cert_pem: Option<String>,
}

/// 账号同步运行时共享内存状态。
#[derive(Default)]
pub(crate) struct AccountRuntimeState {
    pub(crate) session: Option<StoredAccountSession>,
    pub(crate) discovered_relay: DiscoveredRelayInfo,
    pub(crate) last_synced_at: Option<String>,
    pub(crate) last_sync_count: usize,
    pub(crate) peer_hints: HashMap<String, PeerAddress>,
    pub(crate) synced_endpoints: Vec<EndpointIdentity>,
}

/// 桌面端自建服务器账号、30s 心跳与同账号免 PIN 信任协调器。
pub struct AccountSyncManager {
    pub(crate) api: ServerApiClient,
    pub(crate) runtime_handle: tokio::runtime::Handle,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) cached_settings: Arc<Mutex<AppSettings>>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    pub(crate) host_orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) state: Mutex<AccountRuntimeState>,
    pub(crate) base_policy: Mutex<AccessPolicy>,
    pub(crate) allow_same_account: Mutex<bool>,
    pub(crate) device_name: Mutex<String>,
    pub(crate) heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
}

/// 构造 `AccountSyncManager` 的结构化初始化参数，保持装配清晰无位置歧义。
pub struct AccountSyncInit {
    pub runtime_handle: tokio::runtime::Handle,
    pub vault: Arc<EncryptedSecretVault>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub cached_settings: Arc<Mutex<AppSettings>>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub initial_policy: AccessPolicy,
    pub allow_same_account: bool,
    pub device_name: String,
}

impl AccountSyncManager {
    /// 构造账号同步管理器（尚未发起网络请求，随后通过 `restore_saved_session` 按需恢复登录态）。
    pub fn new(init: AccountSyncInit) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle: init.runtime_handle,
            vault: init.vault,
            device_repo: init.device_repo,
            settings_store: init.settings_store,
            cached_settings: init.cached_settings,
            endpoint: init.endpoint,
            host_orchestrator: init.host_orchestrator,
            state: Mutex::new(AccountRuntimeState::default()),
            base_policy: Mutex::new(init.initial_policy),
            allow_same_account: Mutex::new(init.allow_same_account),
            device_name: Mutex::new(init.device_name),
            heartbeat_cancel: AsyncMutex::new(None),
        }))
    }

    /// 启动时从 `EncryptedSecretVault` 静默恢复已保存的账号会话，刷新健康检查 QAD 提示并启动 30s 心跳。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let Ok(Some(raw)) = self.vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await else {
            return;
        };
        let Ok(stored) = serde_json::from_slice::<StoredAccountSession>(&raw) else {
            warn!("加密 Vault 中的账号会话 JSON 已损坏，已忽略并保持离线模式");
            return;
        };
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.discovered_relay = DiscoveredRelayInfo {
                relay_url: stored.relay_url.clone(),
                relay_quic_port: stored.relay_quic_port,
                relay_quic_cert_pem: stored.relay_quic_cert_pem.clone(),
            };
            guard.session = Some(stored.clone());
        }
        match self.api.me(&stored.server_url, &stored.token).await {
            Ok(me) => {
                info!(username = %me.username, "已自动恢复自建服务器账号登录态");
                if let Ok((health, _)) = self.api.health(&stored.server_url).await {
                    self.record_discovered_health(&health);
                    self.update_session_relay_metadata(&health);
                }
                self.reapply_matching_custom_relay_hint().await;
                let _ = self.register_local_and_sync().await;
                self.restart_heartbeat_task().await;
            }
            Err(err) if err.contains("unauthorized") => {
                warn!("已保存的账号令牌已失效，自动切回未登录状态：{err}");
                let _ = self.clear_local_session().await;
            }
            Err(err) => {
                warn!("恢复账号态时暂未连通服务器，保留会话并在后台按心跳重试：{err}");
                self.reapply_matching_custom_relay_hint().await;
                self.restart_heartbeat_task().await;
            }
        }
    }

    /// 返回当前面向 UI 的只读账号会话快照（含自建服务器通告的中继地址与 QAD 端口）。
    pub fn snapshot(&self) -> AccountSessionSnapshot {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &guard.session {
            Some(sess) => AccountSessionSnapshot {
                signed_in: true,
                username: Some(sess.username.clone()),
                server_url: sess.server_url.clone(),
                sync_summary: format!("已同步 {} 台账号设备 · 30s 在线心跳", guard.last_sync_count),
                last_synced_at: guard.last_synced_at.clone(),
                advertised_relay_url: sess
                    .relay_url
                    .clone()
                    .or_else(|| guard.discovered_relay.relay_url.clone()),
                relay_quic_port: sess
                    .relay_quic_port
                    .or(guard.discovered_relay.relay_quic_port),
            },
            None => AccountSessionSnapshot::default(),
        }
    }

    /// 根据自定义中继 URL 列表查询匹配的 QAD UDP 端口与固定证书 DER 提示。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let candidate = if guard.discovered_relay.relay_url.is_some() {
            (
                guard.discovered_relay.relay_url.as_deref(),
                guard.discovered_relay.relay_quic_port,
                guard.discovered_relay.relay_quic_cert_pem.as_deref(),
            )
        } else if let Some(sess) = &guard.session {
            (
                sess.relay_url.as_deref(),
                sess.relay_quic_port,
                sess.relay_quic_cert_pem.as_deref(),
            )
        } else {
            (None, None, None)
        };
        let Some(advertised) = candidate.0 else {
            return CustomRelayHint::default();
        };
        if !urls_contain_relay(urls, advertised) {
            return CustomRelayHint::default();
        }
        CustomRelayHint {
            quic_port: candidate.1,
            extra_root_certs_der: parse_pem_certs_to_der(candidate.2),
        }
    }

    /// 按对端 `EndpointId` 查询云端最新同步的直连地址与中继 URL 提示，辅助 P2P 一键建链。
    pub fn peer_address_hint(&self, endpoint_id: &str) -> Option<PeerAddress> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_hints
            .get(endpoint_id)
            .cloned()
    }

    /// 同步用户核心设置变更（设备名与基础 `AccessPolicy`），并重新投影同账号免 PIN 信任列表。
    pub fn update_base_policy_and_name(
        &self,
        policy: AccessPolicy,
        device_name: String,
    ) -> Result<(), String> {
        *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = policy;
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = device_name;
        self.apply_effective_access_policy()
    }

    /// 动态开关「允许同账号设备免密直接控制本机」，实时增删被控端信任白名单。
    pub fn set_allow_same_account_control(&self, allow: bool) -> Result<(), String> {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = allow;
        self.apply_effective_access_policy()
    }

    /// 探测自建服务器 `/api/v1/health` 连通性，缓存 QAD 端口与证书固定信息并返回实测延迟与中继状态。
    pub async fn test_server_connection(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        self.record_discovered_health(&health);
        let relay_status = match (&health.relay_url, health.relay_quic_port) {
            (Some(url), Some(port)) => format!(
                "中继可用：{url}（QAD UDP {port} · 注册模式：{}）",
                health.registration_mode
            ),
            (Some(url), None) => {
                format!("中继可用：{url}（注册模式：{}）", health.registration_mode)
            }
            (None, _) => format!(
                "纯目录/直连模式，未通告内置中继（注册模式：{}）",
                health.registration_mode
            ),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
            relay_url: health.relay_url,
            relay_quic_port: health.relay_quic_port,
        })
    }

    /// 登录自建服务器账号：加密落盘 Token、同步中继地址、绑定本机设备并拉取账号设备清单。
    pub async fn login(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self.api.login(&normalized_url, username, password).await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 在自建服务器注册新账号并直接完成登录、设备注册与同步。
    pub async fn register(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self
            .api
            .register(&normalized_url, username, password, None)
            .await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 退出登录：尽力调用服务端 `/api/v1/auth/logout` 吊销令牌、停止心跳、清理加密 Vault 与白名单。
    pub async fn logout(&self) -> Result<(), String> {
        let active = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone();
        if let Some(sess) = active
            && let Err(err) = self.api.logout(&sess.server_url, &sess.token).await
        {
            debug!("退出登录通知服务端吊销令牌失败（仍继续本地清理）：{err}");
        }
        self.clear_local_session().await
    }

    /// 立即向服务端上报本机心跳并拉取同步账号设备列表，返回同步到的设备总数。
    pub async fn sync_devices(&self) -> Result<usize, String> {
        self.register_local_and_sync().await
    }

    /// 若当前处于登录态，将本地重命名/收藏变更异步同步到服务端（不阻断本地操作）。
    pub fn sync_device_patch_best_effort(
        self: &Arc<Self>,
        endpoint_id: String,
        name: Option<String>,
        favorite: Option<bool>,
    ) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            let req = PatchDeviceRequest { name, favorite };
            if let Err(err) = api
                .patch_device(&sess.server_url, &sess.token, &endpoint_id, &req)
                .await
            {
                debug!(%endpoint_id, "同步设备属性变更至自建服务器失败：{err}");
            }
        });
    }

    /// 若当前处于登录态，将本地设备删除同步到服务端。
    pub fn sync_device_delete_best_effort(self: &Arc<Self>, endpoint_id: String) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            if let Err(err) = api
                .delete_device(&sess.server_url, &sess.token, &endpoint_id)
                .await
            {
                debug!(%endpoint_id, "同步删除设备至自建服务器失败：{err}");
            }
        });
    }

    /// 应用退出时停止 30s 后台心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    /// 登录/注册成功后的公共落盘、中继发现与自动切换、设备同步与心跳启动流程。
    async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        token: String,
    ) -> Result<AccountSessionSnapshot, String> {
        let health_opt = self.api.health(&server_url).await.ok().map(|(h, _)| h);
        if let Some(health) = &health_opt {
            self.record_discovered_health(health);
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
            relay_url: relay_url.clone(),
            relay_quic_port,
            relay_quic_cert_pem,
        };
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码账号会话失败：{err}"))?;
        self.vault
            .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("写入加密 Vault 账号会话失败：{err}"))?;

        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = Some(stored);
        }

        if let Some(url) = &relay_url {
            self.auto_apply_advertised_relay(url).await;
        }

        let _ = self.register_local_and_sync().await?;
        self.restart_heartbeat_task().await;
        Ok(self.snapshot())
    }

    /// 缓存健康检查通告的中继地址、QAD 端口与固定证书 PEM。
    fn record_discovered_health(&self, health: &ServerHealthResponse) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
        };
    }

    /// 刷新已登录会话内存快照中的中继元信息。
    fn update_session_relay_metadata(&self, health: &ServerHealthResponse) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sess) = guard.session.as_mut() {
            sess.relay_url = health.relay_url.clone();
            sess.relay_quic_port = health.relay_quic_port;
            sess.relay_quic_cert_pem = health.relay_quic_cert_pem.clone();
        }
    }

    /// 登录/注册发现自建中继后自动应用或挂载 QAD 提示（尊重用户显式自定义或禁用中继策略）。
    async fn auto_apply_advertised_relay(&self, relay_url: &str) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        let urls = vec![relay_url.to_owned()];
        let hint = self.custom_relay_hint_for(&urls);

        match &current.relay_policy {
            RelayPolicy::DefaultN0 => {
                let mut next = current.clone();
                next.relay_policy = RelayPolicy::Custom(urls);
                if let Ok(saved) = self
                    .settings_store
                    .save_if_revision_matches(&next, current.revision)
                    .await
                {
                    *self
                        .cached_settings
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = saved.clone();
                    let _ = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy, hint)
                        .await;
                    info!(%relay_url, "已从默认 N0 自动切换并持久化为自建中继");
                }
            }
            RelayPolicy::Custom(existing) if urls_contain_relay(existing, relay_url) => {
                let _ = self
                    .endpoint
                    .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                    .await;
            }
            RelayPolicy::Disabled | RelayPolicy::Custom(_) => {}
        }
    }
}
