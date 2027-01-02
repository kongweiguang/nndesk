//! 无头与系统服务被控端自建云端同步器（`HostCloudSyncManager`）：
//! 复用 `nndesk_infrastructure::cloud::server_client::ServerApiClient`，负责在 `nnDesk.exe` 未打开
//! 或电脑重启停留在 Windows 登录界面时，维持本机 `role = "host"` 的 30s 在线心跳、自建中继 QAD 挂载
//! 以及同账号免 PIN 信任白名单（含入站握手前按需刷新）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::SecretVault,
        transport::{RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, EndpointIdentity, SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL,
    SAME_ACCOUNT_HOST_TRUST_LABEL, TrustRecord, is_dynamic_same_account_trust_label,
};
use nndesk_infrastructure::{
    EncryptedSecretVault, HostCloudBindingStateDto,
    cloud::{
        is_device_unbound_error,
        server_client::{
            HeartbeatDeviceRequest, RegisterDeviceRequest, ServerApiClient,
            ServerDevicesListResponse, device_os_to_api, is_controller_device_view,
            is_host_device_view_for_endpoint,
        },
    },
};
use nndesk_transport::{CustomRelayHint, IrohTransportEndpoint};
#[path = "cloud_sync_session.rs"]
mod session;
pub use session::{StoredHostAccountSession, extract_startup_custom_relay_hint};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::shared_peer::{current_device_os, resolve_effective_device_name};

/// 与桌面端共用的加密 Vault 账号会话存储键名，确保身份移交后可直接恢复登录态。
pub const HOST_ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

/// Host 侧账号身份三态；缺少 `user_id` 的会话不得被当成已确认账号派生信任。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostAccountIdentityState {
    SignedOut,
    PendingIdentity,
    Confirmed,
}

/// 读取会话中已规范化的用户 ID；缺失或空白都视为身份待确认。
fn confirmed_user_id(session: &StoredHostAccountSession) -> Option<&str> {
    session
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 当前活跃云端账号会话及其派生的同步/解绑状态。
/// 所有字段绑定同一会话代次，安装或撤销会话时必须一次性原子重置，避免旧账号的解绑标记或端点残留。
#[derive(Default)]
struct ActiveCloudSessionState {
    session: Option<StoredHostAccountSession>,
    last_synced_instant: Option<Instant>,
    synced_endpoints: Vec<EndpointIdentity>,
    controller_endpoints: Vec<EndpointIdentity>,
    local_host_unbound: bool,
}

impl ActiveCloudSessionState {
    /// 原子安装新会话并清空所有旧会话派生态：新账号默认视为已绑定，直到服务端明确返回解绑。
    fn install(&mut self, session: StoredHostAccountSession) {
        self.session = Some(session);
        self.local_host_unbound = false;
        self.last_synced_instant = None;
        self.synced_endpoints.clear();
        self.controller_endpoints.clear();
    }

    /// 原子撤销会话并重置全部会话派生态。
    fn clear(&mut self) {
        self.session = None;
        self.local_host_unbound = false;
        self.last_synced_instant = None;
        self.synced_endpoints.clear();
        self.controller_endpoints.clear();
    }
}

/// 可合并去重的云端后台同步与中继热切换调度状态：同一时刻至多存在一个执行中的后台工作循环，
/// 连续配置变更仅保留最新目标中继策略并合并为单次后续云端同步，绝不阻塞控制面 IPC 或因旧端点 `close()` 超时。
#[derive(Default)]
struct CoalescedCloudSync {
    pending_relay_policy: Option<RelayPolicy>,
    pending: bool,
    restart_heartbeat: bool,
    worker_running: bool,
}

/// 系统服务 / 无头宿主云端心跳与同账号免密白名单管理器。
pub struct HostCloudSyncManager {
    api: ServerApiClient,
    runtime_handle: tokio::runtime::Handle,
    vault: Arc<EncryptedSecretVault>,
    endpoint: Arc<IrohTransportEndpoint>,
    orchestrator: Arc<HostSessionOrchestrator>,
    state: Mutex<ActiveCloudSessionState>,
    base_policy: Mutex<AccessPolicy>,
    allow_same_account: Mutex<bool>,
    device_name: Mutex<String>,
    sync_lock: AsyncMutex<()>,
    /// 串行化跨 Vault 读写/删除、切换账号与恢复/注销清理操作，避免并发交错覆盖状态。
    pub(crate) session_op_lock: AsyncMutex<()>,
    /// 串行化有效访问策略重算与对 `orchestrator` 的发布，避免乱序覆盖。
    policy_apply_lock: Mutex<()>,
    heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
    coalesced_sync: Mutex<CoalescedCloudSync>,
    /// 单调递增的会话变更代次：每次外部/内部主动写入或清除会话时递增，
    /// 供启动异步 `restore_saved_session` 跨 `.await` 核验并发竞态（DEFECT-08）。
    session_generation: AtomicU64,
}

impl HostCloudSyncManager {
    /// 构造云端同步器（尚未发起网络请求，调用 `restore_saved_session` 或 `apply_session` 启动心跳）。
    pub fn new(
        runtime_handle: tokio::runtime::Handle,
        vault: Arc<EncryptedSecretVault>,
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        initial_policy: AccessPolicy,
        allow_same_account: bool,
        device_name: String,
    ) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&device_name);
        orchestrator.update_host_name(&clean_name);
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle,
            vault,
            endpoint,
            orchestrator,
            state: Mutex::new(ActiveCloudSessionState::default()),
            base_policy: Mutex::new(initial_policy),
            allow_same_account: Mutex::new(allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            session_op_lock: AsyncMutex::new(()),
            policy_apply_lock: Mutex::new(()),
            heartbeat_cancel: AsyncMutex::new(None),
            coalesced_sync: Mutex::new(CoalescedCloudSync::default()),
            session_generation: AtomicU64::new(0),
        }))
    }

    /// 在同一状态锁内读取 Host 身份三态，供恢复、同步与策略合成统一判断。
    fn identity_state(&self) -> HostAccountIdentityState {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match guard.session.as_ref() {
            None => HostAccountIdentityState::SignedOut,
            Some(session) if confirmed_user_id(session).is_some() => {
                HostAccountIdentityState::Confirmed
            }
            Some(_) => HostAccountIdentityState::PendingIdentity,
        }
    }

    /// 判断当前内存会话是否与给定会话完全一致（供配置事务在写 Vault 前判重）。
    pub(crate) fn is_same_session(&self, stored: &StoredHostAccountSession) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .session
            .as_ref()
            .is_some_and(|existing| same_stored_session(existing, stored))
    }

    /// 在调用方已持有 `session_op_lock` 且完成 Vault 落盘后提交新会话内存态；
    /// 若账号身份（`server_url` 或 `username`）发生变更，立即清空旧账号动态白名单并重算有效策略。
    pub(crate) fn commit_stored_session_memory_with_guard(
        &self,
        _op_guard: &tokio::sync::MutexGuard<'_, ()>,
        stored: StoredHostAccountSession,
    ) -> Result<bool, String> {
        let unchanged = self.is_same_session(&stored);
        if unchanged {
            return Ok(false);
        }
        self.apply_stored_session_memory(stored)?;
        Ok(true)
    }

    /// 在调用方已持有 `session_op_lock` 且完成 Vault 清理后撤销内存会话、心跳与同账号免密白名单。
    pub(crate) async fn commit_cleared_session_memory_with_guard(
        &self,
        _op_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        self.revoke_session_memory_locked().await
    }

    /// 更新内存中的云端会话；若与原会话账号身份不同（或原本无会话但残留端点），
    /// 立即清空动态信任端点并重算有效访问策略，防止旧账号设备越权保留至新账号。
    fn apply_stored_session_memory(&self, stored: StoredHostAccountSession) -> Result<(), String> {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            // 安装/替换会话必须无条件重置全部会话派生态，绝不能沿用旧账号的未绑定标记或端点。
            guard.install(stored);
        }
        // 会话安装会启用同账号免密策略，必须立即重算并清除旧账号动态信任。
        self.apply_effective_access_policy()?;
        Ok(())
    }

    /// 仅将最新云端账号会话加密落盘并写入内存态（不立即上报注册），供调用方在完成中继策略/端点热切换后再统一触发上线注册，
    /// 避免在端点重绑定前把旧 UDP 监听端口误上报给服务端。
    pub async fn store_session_without_sync(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<(), String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.store_session_without_sync_locked(stored).await
    }

    /// 在 `session_op_lock` 保护下执行会话落盘与内存切换：先推进代次阻断并发恢复/迟到响应，再写 Vault 并刷新动态白名单。
    async fn store_session_without_sync_locked(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<(), String> {
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码服务账号会话失败：{err}"))?;
        self.vault
            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("写入服务加密 Vault 账号会话失败：{err}"))?;
        self.apply_stored_session_memory(stored)
    }

    /// 仅在云端账号会话实际发生变化时加密落盘并写入内存态，返回是否发生变更；
    /// 用于避免未变化的配置重放或局部同步重复触发云端注册请求。
    pub async fn store_session_without_sync_if_changed(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if self.is_same_session(&stored) {
            return Ok(false);
        }
        self.store_session_without_sync_locked(stored).await?;
        Ok(true)
    }

    /// 调度一次可合并去重的后台云端同步（绝不在控制面 IPC 关键路径上同步等待远端 HTTP）；
    /// 若当前已有后台同步任务运行，则仅置位挂起标志，由同一任务在结束后顺带消费最新状态。
    pub fn schedule_background_sync(self: &Arc<Self>, restart_heartbeat: bool) {
        self.schedule_relay_rebind_and_sync(None, true, restart_heartbeat);
    }

    /// 在独立合并后台循环中串行执行中继端点热切换（含旧端点有界关闭）与可选的云端同步/心跳重启，
    /// 确保控制面 2s IPC 确认路径不被长达数秒的 `old_endpoint.close()` 拖垮，同时保证连续切换按最新策略生效。
    pub fn schedule_relay_rebind_and_sync(
        self: &Arc<Self>,
        relay_policy: Option<RelayPolicy>,
        sync_cloud: bool,
        restart_heartbeat: bool,
    ) {
        let effective_sync = sync_cloud && self.has_session();
        if relay_policy.is_none() && !effective_sync {
            return;
        }
        let should_spawn = {
            let mut guard = self
                .coalesced_sync
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(policy) = relay_policy {
                guard.pending_relay_policy = Some(policy);
            }
            if effective_sync {
                guard.pending = true;
            }
            guard.restart_heartbeat |= restart_heartbeat;
            if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            loop {
                let (next_relay_policy, do_sync, restart_hb) = {
                    let mut guard = mgr.coalesced_sync.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.pending_relay_policy.is_none() && !guard.pending {
                        guard.worker_running = false;
                        break;
                    }
                    (
                        guard.pending_relay_policy.take(),
                        std::mem::take(&mut guard.pending),
                        std::mem::take(&mut guard.restart_heartbeat),
                    )
                };
                if let Some(policy) = next_relay_policy {
                    mgr.apply_relay_policy_with_matching_hint(&policy).await;
                }
                if !do_sync || !mgr.has_session() {
                    continue;
                }
                let _ = mgr.register_and_sync_once().await;
                if restart_hb && mgr.has_session() {
                    mgr.restart_heartbeat_task().await;
                }
            }
        });
    }

    /// 判断当前是否已持有登录态云端会话。
    pub fn has_session(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some()
    }

    /// 在中继策略与端点热切换就绪后立即执行一次本机设备注册/云端同步并重启 30s 心跳。
    pub async fn sync_and_restart_heartbeat(self: &Arc<Self>) {
        if !self.has_session() {
            return;
        }
        let _ = self.register_and_sync_once().await;
        self.restart_heartbeat_task().await;
    }

    /// 接收来自桌面端控制管道同步的最新云端账号会话：先加密落盘并按当前策略挂载匹配中继提示，再调度后台上线同步。
    pub async fn apply_session(
        self: &Arc<Self>,
        session: Option<StoredHostAccountSession>,
    ) -> Result<(), String> {
        let Some(stored) = session else {
            return self.clear_session().await;
        };
        self.store_session_without_sync(stored).await?;
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        self.schedule_background_sync(true);
        Ok(())
    }

    /// 清空本地内存与 Vault 中的云端会话，停止后台心跳并立即剔除同账号免密白名单（不主动调用服务端 `/logout`，避免与桌面端竞态）。
    pub async fn clear_session(&self) -> Result<(), String> {
        let _op_guard = self.session_op_lock.lock().await;
        self.clear_session_locked().await
    }

    /// 仅当当前会话代次仍等于 `expected_gen` 时才清理本地内存与 Vault 会话，返回是否实际执行了清理；
    /// 防止旧会话异步请求返回 `unauthorized` 时误清已切换的新账号会话。
    pub async fn clear_session_if_generation(&self, expected_gen: u64) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return Ok(false);
        }
        self.clear_session_locked().await?;
        Ok(true)
    }

    /// 立即推进会话代次、撤销内存会话与动态白名单并停掉心跳，但不触碰 Vault 持久层。
    async fn revoke_session_memory_locked(&self) -> Result<(), String> {
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = self
                .coalesced_sync
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.pending = false;
            guard.restart_heartbeat = false;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.session_generation.fetch_add(1, Ordering::SeqCst);
            guard.clear();
        }
        self.shutdown().await;
        self.apply_effective_access_policy()
    }

    /// 在 `session_op_lock` 保护下执行完整会话清理：先立即撤销内存信任与心跳，再严格删除 Vault 会话并向上透传 Vault 错误。
    async fn clear_session_locked(&self) -> Result<(), String> {
        let policy_res = self.revoke_session_memory_locked().await;
        self.vault
            .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .map_err(|err| format!("清除服务 Vault 云端会话失败：{err}"))?;
        policy_res
    }

    /// 仅在本地更新基础访问策略、同账号免密开关与设备名称并重算白名单，返回是否需要触发云端同步
    /// （基础策略/设备名称变更或启用同账号免密；仅关闭同账号免密已在本地立即撤除白名单，无需远端重注册）；
    /// 由调用方在全事务完成后统一按需调度可合并后台同步，避免局部或无变更补丁反复触发远端请求。
    pub(crate) fn apply_policy_and_name_local(
        &self,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<bool, String> {
        let effective = resolve_effective_device_name(&device_name);
        let policy_changed = {
            let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != policy {
                *guard = policy;
                true
            } else {
                false
            }
        };
        let (allow_changed, allow_enabled) = if let Some(allow) = allow_same_account {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *guard != allow {
                *guard = allow;
                (true, allow)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        let name_changed = {
            let mut guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != effective {
                *guard = effective.clone();
                true
            } else {
                false
            }
        };
        if name_changed {
            self.orchestrator.update_host_name(&effective);
        }
        if policy_changed || allow_changed {
            self.apply_effective_access_policy()?;
        }
        // 设备名是本地展示偏好：用户改名由桌面端服务端优先 PATCH 完成，服务不再用注册覆盖云端名称。
        Ok(policy_changed || allow_enabled)
    }

    /// 更新基础访问策略、可选同账号免密开关（`None` 时保留现有设置）与设备名称，仅在实际变更时调度后台同步。
    pub fn update_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<(), String> {
        let changed = self.apply_policy_and_name_local(policy, allow_same_account, device_name)?;
        if changed && self.has_session() {
            self.schedule_background_sync(false);
        }
        Ok(())
    }

    /// 返回当前是否允许同账号免密控制本机（供控制面与测试校验）。
    pub fn allow_same_account(&self) -> bool {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 应用中继策略并按已保存云端会话自动匹配挂载自建 STUN 站点与逐中继 QAD 提示。
    pub async fn apply_relay_policy_with_matching_hint(&self, policy: &RelayPolicy) {
        let hint = if matches!(policy, RelayPolicy::Disabled) {
            CustomRelayHint::default()
        } else {
            // STUN 站点与中继无关，纯 STUN 服务器（无 `relay_url`）也必须生效。
            self.nat_discovery_hint_for(policy)
        };
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy.clone(), hint)
            .await
        {
            debug!("服务应用中继策略与 QAD 提示失败：{err}");
        }
    }

    /// 入站连接握手前按需短超时刷新同账号信任白名单（兼顾新登录秒连与退出即时吊销）。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if *peer == self.endpoint.local_endpoint_id() {
            return;
        }
        if !*self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return;
        }
        if self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked)
        {
            return;
        }
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.local_host_unbound
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return;
            }
        }
        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            if guard.local_host_unbound || confirmed_user_id(&sess).is_none() {
                return;
            }
            let known =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known {
                KNOWN_PEER_SYNC_DEBOUNCE
            } else {
                UNKNOWN_PEER_SYNC_DEBOUNCE
            };
            if guard
                .last_synced_instant
                .is_some_and(|ts| ts.elapsed() < debounce)
            {
                return;
            }
            (self.session_generation.load(Ordering::SeqCst), sess)
        };
        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api.list_devices_full(&sess.server_url, &sess.token),
        )
        .await
        {
            Ok(Ok(list)) => {
                if self.update_cloud_endpoints_if_generation(expected_gen, &list)
                    && let Err(err) = self.apply_effective_access_policy()
                {
                    warn!("服务入站预检后发布有效访问策略失败：{err}");
                }
            }
            Ok(Err(err)) if err.contains("unauthorized") => {
                drop(_sync_guard);
                let _ = self.clear_session_if_generation(expected_gen).await;
            }
            Ok(Err(err)) => debug!("服务握手前刷新云端白名单暂不可用：{err}"),
            Err(_) => debug!("服务握手前刷新云端白名单超时，沿用最近缓存"),
        }
    }

    /// 停止后台 30s 心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    /// 持同步锁向云端注册本机并拉取账号设备列表；`rebind` 仅用于显式登录/重新绑定。
    /// 被解绑后绝不自动重注册，但仍允许拉取列表维护同账号信任白名单。
    async fn register_and_sync_once(&self) -> Result<usize, String> {
        self.register_and_sync_once_with_rebind(false, None).await
    }

    /// 显式重绑定入口：仅登录/重新绑定携带 `rebind: true`，心跳与恢复始终普通注册。
    async fn register_and_sync_once_with_rebind(
        &self,
        force_rebind: bool,
        expected_target: Option<(&str, Option<&str>)>,
    ) -> Result<usize, String> {
        self.register_and_sync_once_with_rebind_at_generation(force_rebind, expected_target, None)
            .await
            .map(|(count, _)| count)
    }

    /// 注册/同步并返回本次校验通过的会话代次，供显式重绑定在重启心跳前复核是否发生账号切换。
    /// 设计约束：重绑定目标校验与会话代次复核必须在持有 `sync_lock` 后执行，确保排队期间账号切换
    /// 不会把旧请求的 `rebind: true` 注册发送给新账号。
    async fn register_and_sync_once_with_rebind_at_generation(
        &self,
        force_rebind: bool,
        expected_target: Option<(&str, Option<&str>)>,
        expected_generation: Option<u64>,
    ) -> Result<(usize, u64), String> {
        let _guard = self.sync_lock.lock().await;
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(session) = guard.session.as_ref() else {
                return Err(if expected_target.is_some() {
                    "系统服务当前未登录自建服务器账号，无法重新绑定本机".to_string()
                } else {
                    "服务未配置云端会话".to_string()
                });
            };
            let expected_gen = self.session_generation.load(Ordering::SeqCst);
            if let Some(expected) = expected_generation
                && expected_gen != expected
            {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            (expected_gen, session.clone())
        };
        // 只有普通同步允许先补身份；显式重绑定必须在网络请求前已经满足完整目标约束。
        if expected_target.is_none() && !force_rebind && confirmed_user_id(&sess).is_none() {
            self.ensure_account_identity(expected_gen).await?;
        }
        let (expected_gen, sess, local_unbound) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(session) = guard.session.as_ref() else {
                return Err("账号会话已切换，操作已取消".to_string());
            };
            let current_gen = self.session_generation.load(Ordering::SeqCst);
            if current_gen != expected_gen
                || expected_generation.is_some_and(|expected| expected != current_gen)
            {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            (current_gen, session.clone(), guard.local_host_unbound)
        };
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }

        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        // 仅记录本次注册确认；动态信任要等注册后的权威清单提交后才恢复。
        let mut rebind_confirmed = false;
        if force_rebind || !local_unbound {
            let reg_req = RegisterDeviceRequest {
                endpoint_id: local_id.as_str().to_owned(),
                name,
                os: device_os_to_api(current_device_os()).to_owned(),
                role: Some("host".to_owned()),
                favorite: None,
                wol_mac: None,
                wol_broadcast: None,
                wol_port: None,
                host_endpoint_id: None,
                client_kind: Some("desktop".to_owned()),
                rebind: force_rebind,
                relay_url,
                direct_addrs,
            };
            if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
                return Ok((0, expected_gen));
            }
            match self
                .api
                .register_device(&sess.server_url, &sess.token, &reg_req)
                .await
            {
                Ok(view) => {
                    let Ok(view_endpoint) = EndpointIdentity::parse(&view.endpoint_id) else {
                        return Err("服务器返回了无效的注册端点，未确认本机绑定".to_string());
                    };
                    if view_endpoint != local_id {
                        return Err("服务器返回的注册端点与本机不一致，未确认本机绑定".to_string());
                    }
                    if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
                        return Ok((0, expected_gen));
                    }
                    if force_rebind {
                        rebind_confirmed = true;
                    }
                    self.apply_pulled_host_name_if_generation(&view.name, expected_gen);
                }
                Err(err) if is_device_unbound_error(&err) => {
                    let still_current = self.session_generation_matches(expected_gen);
                    if still_current {
                        self.set_local_host_unbound_if_generation(expected_gen, true)?;
                    }
                    if !still_current && force_rebind {
                        return Err("账号会话已切换，操作已取消".to_owned());
                    }
                    if force_rebind {
                        return Err(format!("服务本机仍被账号解绑：{err}"));
                    }
                }
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_guard);
                        let _ = self.clear_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
        }
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }
        let list = match self
            .api
            .list_devices_full(&sess.server_url, &sess.token)
            .await
        {
            Ok(list) => list,
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_guard);
                    let _ = self.clear_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        };
        if rebind_confirmed {
            let host_confirmed = list
                .devices
                .iter()
                .any(|item| is_host_device_view_for_endpoint(item, &local_id));
            if !host_confirmed {
                // 清单未确认目标 Host 时失败关闭，旧端点即使仍在内存中也不得恢复动态信任。
                self.set_local_host_unbound_if_generation(expected_gen, true)?;
                return Err("重绑定后的权威设备清单未包含本机主机，请稍后重试".to_string());
            }
        }
        let endpoints_updated = if rebind_confirmed {
            self.update_cloud_endpoints_after_rebind_if_generation(expected_gen, &list)
        } else {
            self.update_cloud_endpoints_if_generation(expected_gen, &list)
        };
        if !endpoints_updated {
            if force_rebind {
                return Err("账号会话已切换，操作已取消".to_owned());
            }
            return Ok((0, expected_gen));
        }
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }
        self.apply_effective_access_policy()?;
        Ok((list.devices.len(), expected_gen))
    }

    /// 在 HTTP 前与提交前统一核验代次、已确认身份及显式重绑目标。
    fn ensure_register_context(
        &self,
        expected_gen: u64,
        expected_target: Option<(&str, Option<&str>)>,
        force_rebind: bool,
    ) -> Result<bool, String> {
        let validation = (|| {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            let session = guard
                .session
                .as_ref()
                .ok_or_else(|| "账号会话已切换，操作已取消".to_string())?;
            if confirmed_user_id(session).is_none() {
                return Err("账号身份尚未确认，请联网同步后重试".to_string());
            }
            if let Some((server_url, user_id)) = expected_target {
                Self::validate_rebind_target_for_session(session, server_url, user_id)?;
            }
            Ok(())
        })();
        match validation {
            Ok(()) => Ok(true),
            Err(err) if force_rebind || expected_target.is_some() => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 在代次匹配时变更绑定状态，并立即重算绑定派生的动态信任。
    fn set_local_host_unbound_if_generation(
        &self,
        expected_gen: u64,
        unbound: bool,
    ) -> Result<(), String> {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
                || guard.local_host_unbound == unbound
            {
                false
            } else {
                guard.local_host_unbound = unbound;
                true
            }
        };
        if changed {
            self.apply_effective_access_policy()?;
        }
        Ok(())
    }

    /// 核验当前登录会话仍存在且代次等于 `expected_gen`，避免旧账号响应污染新会话。
    fn session_generation_matches(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 将服务端对本机主机的权威名称应用到本地展示与被控编排器，不触发任何写回。
    /// 设计约束：在状态锁内原子核验会话代次与登录态并更新内存名称，释放全部锁后再回调编排器，
    /// 既关闭账号切换竞态覆盖新账号名称的窗口，也避免持锁回调形成锁序倒置。
    fn apply_pulled_host_name_if_generation(&self, server_name: &str, expected_gen: u64) -> bool {
        let trimmed = server_name.trim();
        if trimmed.is_empty() || nndesk_application::is_placeholder_device_name(trimmed) {
            return false;
        }
        let clean: String = trimmed.chars().take(64).collect();
        let committed = {
            let state_guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || state_guard.session.is_none()
            {
                return false;
            }
            let mut name_guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
            if *name_guard == clean {
                None
            } else {
                *name_guard = clean.clone();
                Some(clean)
            }
        };
        if let Some(clean) = committed {
            self.orchestrator.update_host_name(&clean);
            true
        } else {
            false
        }
    }

    /// 显式重新绑定本机主机并重启心跳：仅由 `RebindLocalHost` 控制面请求调用，
    /// 实际等待服务端确认并向上返回真实结果，绝不以一次性 JSON 标志隐式触发。
    async fn rebind_local_host_and_restart_heartbeat_impl(
        self: &Arc<Self>,
        operation_id: String,
        expected_target: Option<(&str, Option<&str>)>,
    ) -> Result<(), String> {
        let expected_generation = self.session_generation.load(Ordering::SeqCst);
        let (_, expected_gen) = match self
            .register_and_sync_once_with_rebind_at_generation(
                true,
                expected_target,
                Some(expected_generation),
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(%operation_id, "系统服务显式重新绑定本机失败：{err}");
                return Err(err);
            }
        };
        if !self.session_generation_matches(expected_gen) {
            let err = "账号会话已切换，操作已取消".to_string();
            warn!(%operation_id, "系统服务显式重新绑定本机失败：{err}");
            return Err(err);
        }
        if self.has_session() {
            self.restart_heartbeat_task().await;
        }
        Ok(())
    }

    pub async fn rebind_local_host_and_restart_heartbeat(
        self: &Arc<Self>,
        operation_id: impl Into<String>,
    ) -> Result<(), String> {
        self.rebind_local_host_and_restart_heartbeat_impl(operation_id.into(), None)
            .await
    }

    /// 显式重绑定并携带请求目标，在 `sync_lock` 内校验目标与当前会话一致后才允许注册。
    pub async fn rebind_local_host_and_restart_heartbeat_for_target(
        self: &Arc<Self>,
        operation_id: impl Into<String>,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        self.rebind_local_host_and_restart_heartbeat_impl(
            operation_id.into(),
            Some((server_url, user_id)),
        )
        .await
    }
    /// 重启后台 30s 云端心跳任务，并在每次上报与拉取设备列表前后校验会话代次。
    async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if !self.has_session() {
                return;
            }
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let expected_gen = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            if guard.session.is_none() {
                                break;
                            }
                            mgr.session_generation.load(Ordering::SeqCst)
                        };
                        if let Err(err) = mgr.ensure_account_identity(expected_gen).await {
                            if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                                break;
                            }
                            debug!("服务心跳身份确认暂未完成，下轮重试：{err}");
                            continue;
                        }
                        let (sess, local_unbound) = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, guard.local_host_unbound)
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        if !local_unbound {
                            let hb_req = HeartbeatDeviceRequest {
                                endpoint_id: local_id.as_str().to_owned(),
                                relay_url: local_addr
                                    .as_ref()
                                    .and_then(|a| a.relay_url.clone())
                                    .or_else(|| sess.relay_url.clone()),
                                direct_addrs: local_addr
                                    .map(|a| a.direct_addrs)
                                    .unwrap_or_default(),
                            };
                            match mgr.api.heartbeat_device(&sess.server_url, &sess.token, &hb_req).await {
                                Ok(_) => {}
                                Err(err) if err.contains("unauthorized") => {
                                    warn!("服务 30s 心跳检测到账号令牌失效，清理会话：{err}");
                                    if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                        || !mgr.has_session()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                Err(err) if is_device_unbound_error(&err) => {
                                    warn!("服务心跳发现本机主机已被账号解绑，停止自动重绑：{err}");
                                    if let Err(policy_err) =
                                        mgr.set_local_host_unbound_if_generation(expected_gen, true)
                                    {
                                        warn!("服务解绑后立即撤销动态信任失败：{policy_err}");
                                    }
                                }
                                Err(err) if err.contains("not_found") => {
                                    if mgr.session_generation.load(Ordering::SeqCst) == expected_gen {
                                        let _ = mgr.register_and_sync_once().await;
                                    }
                                    continue;
                                }
                                Err(err) => {
                                    debug!("服务 30s 心跳上报失败：{err}");
                                    continue;
                                }
                            }
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            continue;
                        }
                        let _guard = mgr.sync_lock.lock().await;
                        match mgr.ensure_register_context(expected_gen, None, false) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(err) => {
                                debug!("服务心跳同步上下文已失效：{err}");
                                continue;
                            }
                        }
                        match mgr.api.list_devices_full(&sess.server_url, &sess.token).await {
                            Ok(list) => {
                                if mgr.update_cloud_endpoints_if_generation(expected_gen, &list)
                                    && let Err(err) = mgr.apply_effective_access_policy()
                                {
                                    warn!("服务心跳后发布有效访问策略失败：{err}");
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                drop(_guard);
                                if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                    || !mgr.has_session()
                                {
                                    break;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        });
    }

    /// 仅当内存会话仍存在且代次匹配 `expected_gen` 时才更新云端同步端点白名单，返回是否已采纳。
    fn update_cloud_endpoints_if_generation(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> bool {
        self.update_cloud_endpoints_inner(expected_gen, cloud, false)
    }

    /// 重绑定 fresh list 专用入口，端点更新与清解绑必须在同一状态锁内原子完成。
    fn update_cloud_endpoints_after_rebind_if_generation(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> bool {
        self.update_cloud_endpoints_inner(expected_gen, cloud, true)
    }

    /// 根据调用路径决定是否清解绑，普通心跳和列表刷新绝不能意外恢复重绑定信任。
    fn update_cloud_endpoints_inner(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
        clear_local_host_unbound: bool,
    ) -> bool {
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return false;
            }
        }
        let local_id = self.endpoint.local_endpoint_id();
        let mut controller_eps = Vec::new();
        for raw in &cloud.controller_endpoint_ids {
            if let Ok(ep) = EndpointIdentity::parse(raw)
                && ep != local_id
                && !controller_eps.contains(&ep)
            {
                controller_eps.push(ep);
            }
        }
        let mut synced_eps = Vec::new();
        let mut pulled_host_name = None;
        for item in &cloud.devices {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if ep == local_id {
                if !is_controller_device_view(item) {
                    pulled_host_name = Some(item.name.clone());
                }
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_eps.contains(&ep) {
                    controller_eps.push(ep);
                }
            } else if !synced_eps.contains(&ep) {
                synced_eps.push(ep);
            }
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return false;
            }
            guard.synced_endpoints = synced_eps;
            guard.controller_endpoints = controller_eps;
            if clear_local_host_unbound {
                guard.local_host_unbound = false;
            }
            guard.last_synced_instant = Some(Instant::now());
        }
        if let Some(name) = pulled_host_name {
            self.apply_pulled_host_name_if_generation(&name, expected_gen);
        }
        true
    }

    /// 返回当前云端绑定状态，供控制面快照让桌面端准确决定是否展示「重新绑定本机」。
    pub fn binding_state(&self) -> HostCloudBindingStateDto {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match (&guard.session, guard.local_host_unbound) {
            (None, _) => HostCloudBindingStateDto::Unauthenticated,
            (Some(_), true) => HostCloudBindingStateDto::Unbound,
            (Some(_), false) => HostCloudBindingStateDto::Bound,
        }
    }

    /// 在已持有状态锁时校验会话与显式重绑定目标是否一致。
    fn validate_rebind_target_for_session(
        session: &StoredHostAccountSession,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let normalize = |url: &str| url.trim().trim_end_matches('/').to_ascii_lowercase();
        if normalize(&session.server_url) != normalize(server_url) {
            return Err("重新绑定目标服务器与当前登录服务器不一致".to_owned());
        }
        let requested_user = user_id.map(str::trim).filter(|value| !value.is_empty());
        let current_user = confirmed_user_id(session);
        match (requested_user, current_user) {
            (Some(requested), Some(current)) if requested == current => Ok(()),
            (Some(_), Some(_)) => Err("重新绑定目标账号与当前登录账号不一致".to_string()),
            (_, None) => Err("当前账号身份尚未确认，请联网同步后重试".to_string()),
            (None, Some(_)) => Err("重新绑定请求缺少 user_id，无法确认目标账号".to_string()),
        }
    }

    /// 校验当前活跃会话与显式重绑定目标；双方 user_id 必须同时存在且完全匹配，缺失任一方都失败。
    pub fn ensure_rebind_target(
        &self,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = guard.session.as_ref() else {
            return Err("系统服务当前未登录自建服务器账号，无法重新绑定本机".to_owned());
        };
        Self::validate_rebind_target_for_session(session, server_url, user_id)
    }

    /// 串行汇总基础访问策略与同账号免密端点并发布到 `HostSessionOrchestrator`。
    fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        policy
            .trusted_peers
            .retain(|tp| tp.revoked || !is_dynamic_same_account_trust_label(&tp.display_name));
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let local_id = self.endpoint.local_endpoint_id();
        let (identity_confirmed, local_unbound, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some()),
                guard.local_host_unbound,
                guard.synced_endpoints.clone(),
                guard.controller_endpoints.clone(),
            )
        };
        if identity_confirmed && allow_same && !local_unbound {
            let now = Utc::now();
            for (ep, label) in synced_eps
                .into_iter()
                .map(|ep| (ep, SAME_ACCOUNT_HOST_TRUST_LABEL))
                .chain(
                    controller_eps
                        .into_iter()
                        .map(|ep| (ep, SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL)),
                )
            {
                if ep == local_id {
                    continue;
                }
                if !policy.trusted_peers.iter().any(|tp| tp.peer_endpoint == ep) {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: label.to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }
        self.orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新服务被控端访问策略失败：{err}"))
    }
}

/// 逐字段比对云端账号会话是否完全一致，用于避免未变更会话触发冗余注册与中继重绑。
fn same_stored_session(a: &StoredHostAccountSession, b: &StoredHostAccountSession) -> bool {
    a.server_url == b.server_url
        && a.username == b.username
        && a.user_id == b.user_id
        && a.token == b.token
        && a.relay_url == b.relay_url
        && a.relay_quic_port == b.relay_quic_port
        && a.relay_stun_ports == b.relay_stun_ports
        && a.relay_quic_cert_pem == b.relay_quic_cert_pem
        && a.nat_discovery == b.nat_discovery
}
