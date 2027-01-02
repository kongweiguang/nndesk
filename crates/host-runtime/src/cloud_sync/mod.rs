//! 无头与系统服务被控端自建云端同步器（`HostCloudSyncManager`）：
//! 复用 `nndesk_infrastructure::cloud::server_client::ServerApiClient`，负责在 `nnDesk.exe` 未打开
//! 或电脑重启停留在 Windows 登录界面时，维持本机 `role = "host"` 的 30s 在线心跳、自建中继 QAD 挂载
//! 以及同账号免 PIN 信任白名单（含入站握手前按需刷新）。
//!
//! @author kongweiguang

mod heartbeat;
#[path = "../cloud_sync_session.rs"]
mod session;
mod sync;

pub use session::{StoredHostAccountSession, extract_startup_custom_relay_hint};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::storage::SecretVault,
};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_infrastructure::{EncryptedSecretVault, cloud::server_client::ServerApiClient};
use nndesk_transport::{IrohTransportEndpoint, RelayPolicy};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::shared_peer::resolve_effective_device_name;


/// 与桌面端共用的加密 Vault 账号会话存储键名，确保身份移交后可直接恢复登录态。
pub const HOST_ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
pub(super) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
pub(super) const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
pub(super) const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

/// Host 侧账号身份三态；缺少 `user_id` 的会话不得被当成已确认账号派生信任。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostAccountIdentityState {
    SignedOut,
    PendingIdentity,
    Confirmed,
}

/// 读取会话中已规范化的用户 ID；缺失或空白都视为身份待确认。
pub(super) fn confirmed_user_id(session: &StoredHostAccountSession) -> Option<&str> {
    session
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 当前活跃云端账号会话及其派生的同步/解绑状态。
/// 所有字段绑定同一会话代次，安装或撤销会话时必须一次性原子重置，避免旧账号的解绑标记或端点残留。
#[derive(Default)]
pub(super) struct ActiveCloudSessionState {
    pub(super) session: Option<StoredHostAccountSession>,
    pub(super) last_synced_instant: Option<Instant>,
    pub(super) synced_endpoints: Vec<EndpointIdentity>,
    pub(super) controller_endpoints: Vec<EndpointIdentity>,
    pub(super) local_host_unbound: bool,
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
    pub(super) base_policy: Mutex<AccessPolicy>,
    pub(super) allow_same_account: Mutex<bool>,
    pub(super) device_name: Mutex<String>,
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
