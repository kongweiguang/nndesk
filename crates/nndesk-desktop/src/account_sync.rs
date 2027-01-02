//! 自建服务器账号与设备同步管理器（`AccountSyncManager`）：
//! 负责加密保存/恢复 Bearer Token（经 `EncryptedSecretVault`）、登录后自动绑定本机与 30s 心跳、
//! 云端设备在线态与直连地址同步、同账号免 PIN 信任白名单注入及退出注销清理。
//!
//! @author kongweiguang

mod helpers;
#[path = "account_sync_identity.rs"]
mod identity;
#[path = "account_sync_mutations.rs"]
mod mutations;
#[path = "account_sync_names.rs"]
mod names;
mod policy;
#[path = "account_sync_projection.rs"]
mod projection;
#[path = "account_sync_registration.rs"]
mod registration;
#[path = "account_sync_relay.rs"]
mod relay;
mod restore;
#[path = "account_sync_tasks/mod.rs"]
mod tasks;
#[path = "account_sync_trust.rs"]
mod trust;

use helpers::account_scope_from_session;
pub(crate) use helpers::decode_stored_account_session_json;
pub use helpers::resolve_local_self_network_info;
pub use relay::extract_startup_custom_relay_hint;
pub(crate) use trust::strip_dynamic_same_account_trusted_peers;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::AppSettings,
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{AccessPolicy, AccountScope, DeviceInfoItem, EndpointIdentity};
use nndesk_infrastructure::{
    EncryptedSecretVault, HostCloudBindingStateDto, SqliteDeviceRepository, TomlSettingsStore,
};
use nndesk_transport::IrohTransportEndpoint;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::{
    server_client::ServerApiClient, service_host_client::ServiceHostClient,
    shared_peer::resolve_effective_device_name,
};

pub(crate) const ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
/// 显式注销后若无法删除 Vault 条目，则回写该墓碑标记覆盖旧凭据，确保下次启动不会静默恢复已注销会话。
pub(crate) const ACCOUNT_SESSION_LOGOUT_MARKER_JSON: &[u8] = br#"{"state":"logged_out"}"#;
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 同步锁获取前的一次性测试门控；生产路径始终为 `None`，不改变锁语义。
type SyncLockTestHook = Arc<dyn Fn() + Send + Sync + 'static>;

/// 加密存储在 `EncryptedSecretVault` 中的持久化账号会话凭据（新增字段使用 `serde(default)` 兼容旧版本）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAccountSession {
    pub(crate) server_url: String,
    pub(crate) username: String,
    pub(crate) token: String,
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    pub(crate) relay_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_quic_port: Option<u16>,
    #[serde(default)]
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub(crate) relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 最近一次从 `/api/v1/health` 发现的自建中继元信息（含 QAD UDP 端口与证书固定 PEM）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveredRelayInfo {
    pub(crate) relay_url: Option<String>,
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    pub(crate) relay_quic_port: Option<u16>,
    pub(crate) relay_quic_cert_pem: Option<String>,
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 账号身份的显式三态；缺少 `user_id` 的旧会话不得被降级成未登录本地分支。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AccountIdentityState {
    SignedOut {
        generation: u64,
    },
    PendingIdentity {
        generation: u64,
    },
    Confirmed {
        scope: AccountScope,
        generation: u64,
    },
}

/// 本地设备写的双锁守卫；字段仅用于在调用方作用域结束时按相反顺序释放。
pub(crate) struct LocalDeviceMutationGuards<'a> {
    _sync_guard: tokio::sync::MutexGuard<'a, ()>,
    _session_op_guard: tokio::sync::MutexGuard<'a, ()>,
}

/// 账号同步运行时共享内存状态。
#[derive(Default)]
pub(crate) struct AccountRuntimeState {
    pub(crate) session: Option<StoredAccountSession>,
    pub(crate) discovered_relay: DiscoveredRelayInfo,
    pub(crate) last_synced_at: Option<String>,
    pub(crate) last_synced_instant: Option<Instant>,
    pub(crate) last_sync_count: usize,
    pub(crate) peer_hints: HashMap<String, PeerAddress>,
    pub(crate) synced_endpoints: Vec<EndpointIdentity>,
    pub(crate) controller_endpoints: Vec<EndpointIdentity>,
    pub(crate) local_host_unbound: bool,
    pub(crate) more_devices: Vec<DeviceInfoItem>,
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
    pub(crate) service_host: Option<Arc<ServiceHostClient>>,
    pub(crate) state: Mutex<AccountRuntimeState>,
    pub(crate) base_policy: Mutex<AccessPolicy>,
    pub(crate) allow_same_account: Mutex<bool>,
    pub(crate) device_name: Mutex<String>,
    pub(crate) sync_lock: AsyncMutex<()>,
    /// 仅供并发回归测试在锁获取前确定性暂停一次操作，避免依赖定时睡眠猜测排队时序。
    next_sync_lock_hook: Mutex<Option<SyncLockTestHook>>,
    /// 离线恢复完成观察点，仅供测试以通知代替状态轮询。
    next_offline_restore_hook: Mutex<Option<SyncLockTestHook>>,
    /// 串行化 `base_policy` / `allow_same_account` 更新与向 `host_orchestrator` 发布有效策略，
    /// 避免并发云端同步与本地开关竞态导致已关闭的 `allow_incoming` 被旧策略覆盖。
    pub(crate) policy_apply_lock: Mutex<()>,
    pub(crate) settings_save_lock: OnceLock<Arc<AsyncMutex<()>>>,
    pub(crate) runtime_weak: OnceLock<Weak<crate::runtime::DesktopRuntime>>,
    pub(crate) heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
    /// 单调递增的登录会话代次；仅在 `session_op_lock` 保护下切换会话或清理时推进，
    /// 防止旧登录/心跳/预检任务收到的延迟 `401 unauthorized` 误清空更新的登录态。
    pub(crate) session_generation: AtomicU64,
    /// 串行化账号会话 Vault 读写、状态切换与本地清理；
    /// 统一锁序为 `sync_lock -> session_op_lock -> settings_save_lock`，禁止反向获取。
    pub(crate) session_op_lock: AsyncMutex<()>,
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
    pub service_host: Option<Arc<ServiceHostClient>>,
}

impl AccountSyncManager {
    /// 构造账号同步管理器（尚未发起网络请求，随后通过 `restore_saved_session` 按需恢复登录态）。
    pub fn new(init: AccountSyncInit) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&init.device_name);
        init.host_orchestrator.update_host_name(&clean_name);
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle: init.runtime_handle,
            vault: init.vault,
            device_repo: init.device_repo,
            settings_store: init.settings_store,
            cached_settings: init.cached_settings,
            endpoint: init.endpoint,
            host_orchestrator: init.host_orchestrator,
            service_host: init.service_host,
            state: Mutex::new(AccountRuntimeState::default()),
            base_policy: Mutex::new(init.initial_policy),
            allow_same_account: Mutex::new(init.allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            next_sync_lock_hook: Mutex::new(None),
            next_offline_restore_hook: Mutex::new(None),
            policy_apply_lock: Mutex::new(()),
            settings_save_lock: OnceLock::new(),
            runtime_weak: OnceLock::new(),
            heartbeat_cancel: AsyncMutex::new(None),
            session_generation: AtomicU64::new(0),
            session_op_lock: AsyncMutex::new(()),
        }))
    }

    /// 安装下一次同步锁获取前的测试门控；门控取出后自动失效，避免影响后续登录或心跳。
    #[doc(hidden)]
    pub fn set_next_sync_lock_hook_for_test(&self, hook: Arc<dyn Fn() + Send + Sync + 'static>) {
        *self
            .next_sync_lock_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 安装离线恢复完成的一次性测试通知，避免以墙钟轮询猜测异步恢复是否结束。
    #[doc(hidden)]
    pub fn set_next_offline_restore_hook_for_test(
        &self,
        hook: Arc<dyn Fn() + Send + Sync + 'static>,
    ) {
        *self
            .next_offline_restore_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 取出并执行离线恢复完成观察点；生产路径无观察点时为空操作。
    pub(crate) fn run_next_offline_restore_hook_for_test(&self) {
        let hook = self
            .next_offline_restore_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 统一同步锁获取入口，在真实排队前执行一次性测试观察点；生产无观察点时与直接加锁等价。
    pub(crate) async fn lock_sync(&self) -> tokio::sync::MutexGuard<'_, ()> {
        let hook = self
            .next_sync_lock_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(hook) = hook {
            hook();
        }
        self.sync_lock.lock().await
    }

    /// 为本地设备写获取 `sync_lock -> session_op_lock`，阻止检查与 SQLite 提交之间发生会话切换。
    pub(crate) async fn lock_local_device_mutation(&self) -> LocalDeviceMutationGuards<'_> {
        let sync_guard = self.lock_sync().await;
        let session_op_guard = self.session_op_lock.lock().await;
        LocalDeviceMutationGuards {
            _sync_guard: sync_guard,
            _session_op_guard: session_op_guard,
        }
    }

    /// 注入桌面端设置持久化串行锁，保证后台中继自动切换与用户设置保存队列互斥不丢修订。
    pub fn attach_settings_save_lock(&self, lock: Arc<AsyncMutex<()>>) {
        let _ = self.settings_save_lock.set(lock);
    }

    /// 注入所属 `DesktopRuntime` 弱引用，供后台自动切换中继时在持 `settings_save_lock` 期间先排空待落盘 GUI 设置队列。
    pub fn attach_desktop_runtime(&self, runtime: &Arc<crate::runtime::DesktopRuntime>) {
        let _ = self.runtime_weak.set(Arc::downgrade(runtime));
    }

    /// 在同一状态锁内读取身份三态与代次，避免会话切换造成 Scope/代次撕裂。
    pub(crate) fn account_identity_state(&self) -> AccountIdentityState {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let generation = self.session_generation.load(Ordering::SeqCst);
        match guard.session.as_ref() {
            None => AccountIdentityState::SignedOut { generation },
            Some(session) => match account_scope_from_session(session) {
                Some(scope) => AccountIdentityState::Confirmed { scope, generation },
                None => AccountIdentityState::PendingIdentity { generation },
            },
        }
    }

    /// 读取设备写操作上下文；身份待确认时返回可恢复提示，绝不回退本地写删分支。
    pub(crate) fn device_mutation_context(&self) -> Result<(Option<AccountScope>, u64), String> {
        match self.account_identity_state() {
            AccountIdentityState::SignedOut { generation } => Ok((None, generation)),
            AccountIdentityState::Confirmed { scope, generation } => Ok((Some(scope), generation)),
            AccountIdentityState::PendingIdentity { .. } => {
                Err(nndesk_ui::i18n::t("desktop.account.identity_unconfirmed").to_owned())
            }
        }
    }

    /// 在本地提交前复核操作入口的身份与代次，未登录与已确认账号之间发生切换时拒绝旧写入。
    pub(crate) fn ensure_device_mutation_context(
        &self,
        expected_scope: Option<&AccountScope>,
        expected_gen: u64,
    ) -> Result<(), String> {
        let (current_scope, current_gen) = self.device_mutation_context()?;
        if current_gen != expected_gen || current_scope.as_ref() != expected_scope {
            return Err(nndesk_ui::i18n::t("desktop.account.session_switched_retry").to_owned());
        }
        Ok(())
    }

    /// 返回当前登录会话限定的服务器与用户范围；缺少迁移用户 ID 时不猜测账号归属。
    pub fn active_account_scope(&self) -> Option<AccountScope> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.session.as_ref().and_then(account_scope_from_session)
    }

    /// 返回当前会话代次，供运行期设备缓存写入前后原子核验账号隔离。
    pub fn current_session_generation(&self) -> u64 {
        self.session_generation.load(Ordering::SeqCst)
    }

    /// 在同一状态锁内同时读取当前账号范围与会话代次，避免跨锁读到撕裂的账号/代次组合。
    pub(crate) fn current_scope_and_generation(&self) -> (Option<AccountScope>, u64) {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.session.as_ref().and_then(account_scope_from_session),
            self.session_generation.load(Ordering::SeqCst),
        )
    }

    /// 返回注册请求实际使用的桌面端点，供测试 mock 回显服务端响应，避免写死无关端点。
    #[doc(hidden)]
    pub fn registering_endpoint_id_for_test(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    /// 返回当前对外主机端点：委派模式使用系统服务 `H`，独立模式使用桌面进程 `V`。
    pub(crate) fn effective_host_endpoint_id(&self) -> EndpointIdentity {
        self.service_host
            .as_ref()
            .map(|service| service.endpoint_id())
            .unwrap_or_else(|| self.endpoint.local_endpoint_id())
    }

    /// 返回本机主机端点是否已被当前账号解绑，供显式重新绑定入口反馈状态。
    pub fn local_host_unbound(&self) -> bool {
        let service_unbound = self.service_host.as_ref().is_some_and(|svc| {
            svc.snapshot().local_host_binding_state == Some(HostCloudBindingStateDto::Unbound)
        });
        let local_unbound = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .local_host_unbound;
        local_unbound || service_unbound
    }

    /// 判断目标 `EndpointIdentity` 是否归属本机自身（桌面 `V` 或委派系统服务 `H`）。
    pub(crate) fn is_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 若当前处于服务委派模式，将最新账号会话 JSON 非阻塞同步到系统服务。
    pub(crate) fn push_current_session_to_service_host(&self) {
        let Some(ref svc) = self.service_host else {
            return;
        };
        let sess_json = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .and_then(|s| serde_json::to_string(s).ok());
        svc.push_config_async(self.session_sync_patch(sess_json));
    }

    /// 构造纯会话同步补丁；普通会话同步严格不携带任何一次性重绑定标志。
    pub(crate) fn session_sync_patch(
        &self,
        session_json: Option<String>,
    ) -> nndesk_infrastructure::HostServiceConfigPatch {
        nndesk_infrastructure::HostServiceConfigPatch {
            account_session_json: nndesk_infrastructure::PatchValue::from_clearable(session_json),
            ..nndesk_infrastructure::HostServiceConfigPatch::default()
        }
    }

    /// 立即向服务端上报本机心跳并拉取同步账号设备列表，返回同步到的设备总数。
    pub async fn sync_devices(&self) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind(false).await
    }

    /// 应用退出时停止 30s 后台心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }
}
