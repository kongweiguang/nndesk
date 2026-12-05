//! Iroh 1.x 本地传输端点实现：持久/临时 Ed25519 密钥、三态 RelayPolicy 热更新、
//! 自定义 HTTP 中继双向缺省回填、ALPN 路由与有界关闭。
//!
//! @author kongweiguang

use std::{
    sync::{
        RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{Endpoint, SecretKey, endpoint::VarInt};
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::PROTOCOL_ALPN;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use crate::{
    discovery::{
        build_peer_address_from_endpoint, peer_address_to_endpoint_addr,
        resolve_effective_dial_target,
    },
    endpoint_builder::{POLICY_SWAP_CLOSE_BUDGET, bind_raw_endpoint, spawn_bounded_endpoint_close},
    multiplexer::IrohPeerTransport,
};
pub use crate::{
    endpoint_builder::{
        CustomRelayHint, RelayConnectionSnapshot, ValidatedRelayMode, diagnose_connect_failure,
        inspect_relay_connection, parse_relay_policy_urls, validate_relay_policy,
    },
    endpoint_config::EndpointConfig,
};

const PRE_DIAL_RELAY_WAIT_CAP: Duration = Duration::from_secs(5);

struct ActiveEndpointState {
    endpoint: Endpoint,
    relay_policy: RelayPolicy,
    relay_hint: CustomRelayHint,
}

type EndpointSwapHook = std::sync::Arc<dyn Fn(Endpoint) + Send + Sync>;

/// 基于 Iroh 1.5 的生产级 P2P 传输端点，实现 `application::ports::transport::TransportEndpoint`。
pub struct IrohTransportEndpoint {
    secret_key: SecretKey,
    local_id: EndpointIdentity,
    config: EndpointConfig,
    state: StdRwLock<ActiveEndpointState>,
    endpoint_swap_hook: std::sync::Mutex<Option<EndpointSwapHook>>,
    policy_swap_lock: AsyncMutex<()>,
    closed: AtomicBool,
}

impl IrohTransportEndpoint {
    /// 按给定配置绑定本地 Iroh QUIC 端点；支持持久 Ed25519 私钥或临时密钥启动。
    pub async fn bind(config: EndpointConfig) -> Result<Self, AppError> {
        let validated_mode = validate_relay_policy(&config.relay_policy)?;
        let secret_key = match config.secret_key {
            Some(bytes) => SecretKey::from_bytes(&bytes),
            None => SecretKey::generate(),
        };
        let local_id = EndpointIdentity::parse(secret_key.public().to_string())?;
        let endpoint = bind_raw_endpoint(
            &secret_key,
            &config,
            &validated_mode,
            &config.custom_relay_hint,
        )
        .await?;

        info!(
            endpoint_id = %local_id.short_label(),
            relay_policy = ?config.relay_policy,
            mdns = config.enable_mdns,
            "NNDesk Iroh 传输端点已启动"
        );

        Ok(Self {
            secret_key,
            local_id,
            config: config.clone(),
            state: StdRwLock::new(ActiveEndpointState {
                endpoint,
                relay_policy: config.relay_policy,
                relay_hint: config.custom_relay_hint,
            }),
            endpoint_swap_hook: std::sync::Mutex::new(None),
            policy_swap_lock: AsyncMutex::new(()),
            closed: AtomicBool::new(false),
        })
    }

    /// 注册端点热替换回调（供 `MdnsLanDiscovery::attach_to_transport` 自动保持 mDNS 与最新端点同步）。
    pub fn set_endpoint_swap_hook(&self, hook: EndpointSwapHook) {
        *self
            .endpoint_swap_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    /// 返回当前端点私钥的 32 字节原始种子，便于基础设施层加密持久化到 Vault。
    pub fn secret_key_bytes(&self) -> [u8; 32] {
        self.secret_key.to_bytes()
    }

    /// 返回当前生效的中继策略快照。
    pub fn relay_policy(&self) -> RelayPolicy {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_policy
            .clone()
    }

    /// 返回当前生效的自定义中继 QAD 端口与证书提示快照。
    pub fn custom_relay_hint(&self) -> CustomRelayHint {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .relay_hint
            .clone()
    }

    /// 热更新中继策略并应用自定义 QAD 端口与服务器证书固定提示，保持本机 `EndpointIdentity` 严格不变。
    pub async fn apply_relay_policy_with_hint(
        &self,
        policy: RelayPolicy,
        hint: CustomRelayHint,
    ) -> Result<(), AppError> {
        let validated_mode = validate_relay_policy(&policy)?;
        let _swap_guard = self.policy_swap_lock.lock().await;
        if self.is_closed() {
            return Err(AppError::InvalidState(
                "本地传输端点已关闭，无法更新中继策略".to_owned(),
            ));
        }

        let effective_hint = if matches!(policy, RelayPolicy::Custom(_)) {
            hint
        } else {
            CustomRelayHint::default()
        };

        {
            let guard = self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.relay_policy == policy && guard.relay_hint == effective_hint {
                return Ok(());
            }
        }

        let mut next_config = self.config.clone();
        next_config.relay_policy = policy.clone();
        next_config.custom_relay_hint = effective_hint.clone();
        let new_endpoint = bind_raw_endpoint(
            &self.secret_key,
            &next_config,
            &validated_mode,
            &effective_hint,
        )
        .await?;

        let swapped_new_endpoint = new_endpoint.clone();
        let old_endpoint = {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.is_closed() {
                drop(guard);
                let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, new_endpoint.close()).await;
                return Err(AppError::Cancelled("切换中继策略期间端点已关闭".to_owned()));
            }
            guard.relay_policy = policy.clone();
            guard.relay_hint = effective_hint;
            std::mem::replace(&mut guard.endpoint, new_endpoint)
        };

        let swap_hook = self
            .endpoint_swap_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = swap_hook {
            hook(swapped_new_endpoint);
        }

        debug!(
            endpoint_id = %self.local_id.short_label(),
            new_policy = ?policy,
            "热更新 RelayPolicy 与自定义中继提示成功，开始有界回收旧 Iroh Endpoint"
        );
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, old_endpoint.close()).await;
        Ok(())
    }

    /// 返回当前端点是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// 克隆底层活跃 `iroh::Endpoint` 句柄，供同层 `MdnsLanDiscovery` 挂载事件源。
    pub fn current_endpoint(&self) -> Result<Endpoint, AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState("本地传输端点已关闭".to_owned()));
        }
        Ok(self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone())
    }

    /// 采样本机当前完整可达寻址信息（含 `EndpointIdentity`、直连套接字与活跃中继 URL）。
    ///
    /// 当处于 `RelayPolicy::Custom(urls)` 且底层 `Endpoint` 尚未写入 `relay_url` 时（例如纯 HTTP 自建中继刚初始化），
    /// 自动回填首个已校验自定义中继 URL，确保 `nnd1:` 分享票据与 `nndesk-server` 在线心跳永不遗漏 `relay_url`。
    pub fn local_peer_address(&self) -> Result<PeerAddress, AppError> {
        let (endpoint, policy) = self.snapshot_endpoint_and_policy()?;
        let mut peer_addr = build_peer_address_from_endpoint(&endpoint)?;
        let missing_relay = peer_addr
            .relay_url
            .as_deref()
            .is_none_or(|raw| raw.trim().is_empty());
        if missing_relay && let RelayPolicy::Custom(urls) = &policy {
            peer_addr.relay_url = parse_relay_policy_urls(urls)?
                .into_iter()
                .next()
                .map(|url| url.to_string());
        }
        Ok(peer_addr)
    }

    /// 采样本地端点当前 Home Relay 连接健康状态与已探测公网直连地址数量。
    pub fn relay_connection_snapshot(&self) -> RelayConnectionSnapshot {
        match self.current_endpoint() {
            Ok(endpoint) => inspect_relay_connection(&endpoint),
            Err(_) => RelayConnectionSnapshot::default(),
        }
    }

    /// 在绝对截止时间内向目标节点建立四平面复用连接，返回具象 `IrohPeerTransport`。
    pub async fn connect_peer(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<IrohPeerTransport, AppError> {
        let budget = ShutdownDeadline::at(deadline);
        if budget.is_expired() {
            return Err(AppError::Timeout("建链开始前已超过截止时间".to_owned()));
        }

        let (endpoint, policy) = self.snapshot_endpoint_and_policy()?;
        let (effective_target, allow_relay) = resolve_effective_dial_target(&target, &policy)?;
        let endpoint_addr = peer_address_to_endpoint_addr(&effective_target, allow_relay)?;

        if allow_relay && !inspect_relay_connection(&endpoint).connected {
            let wait_cap = (budget.remaining() / 3).min(PRE_DIAL_RELAY_WAIT_CAP);
            if !wait_cap.is_zero() {
                let _ = tokio::time::timeout(wait_cap, endpoint.online()).await;
            }
        }

        let conn = match tokio::time::timeout(
            budget.remaining(),
            endpoint.connect(endpoint_addr, PROTOCOL_ALPN),
        )
        .await
        {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                let relay_snap = inspect_relay_connection(&endpoint);
                let message = diagnose_connect_failure(
                    &policy,
                    &effective_target,
                    &relay_snap,
                    false,
                    Some(&err.to_string()),
                );
                return Err(AppError::Transport(message));
            }
            Err(_) => {
                let relay_snap = inspect_relay_connection(&endpoint);
                let message =
                    diagnose_connect_failure(&policy, &effective_target, &relay_snap, true, None);
                return Err(AppError::Timeout(message));
            }
        };

        match IrohPeerTransport::from_initiator(conn.clone(), self.config.video_queue, budget).await
        {
            Ok(transport) => Ok(transport),
            Err(err) => {
                conn.close(VarInt::from_u32(2), b"control init failed");
                Err(err)
            }
        }
    }

    /// 等待并接受下一条入站 `nndesk/1` 四平面复用连接，返回具象 `IrohPeerTransport`。
    pub async fn accept_peer(&self) -> Result<IrohPeerTransport, AppError> {
        loop {
            let endpoint = self.current_endpoint()?;
            let Some(incoming) = endpoint.accept().await else {
                if self.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                let current = self.current_endpoint()?;
                if current.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                continue;
            };

            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(err) => {
                    warn!(error = %err, "接受入站 QUIC 握手失败，已忽略并继续监听");
                    continue;
                }
            };

            if conn.alpn() != PROTOCOL_ALPN {
                warn!(
                    alpn = %String::from_utf8_lossy(conn.alpn()),
                    "拒绝非 NNDesk ALPN 的入站连接"
                );
                conn.close(VarInt::from_u32(1), b"unsupported alpn");
                continue;
            }

            return IrohPeerTransport::from_acceptor(conn, self.config.video_queue);
        }
    }

    fn snapshot_endpoint_and_policy(&self) -> Result<(Endpoint, RelayPolicy), AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState("本地传输端点已关闭".to_owned()));
        }
        let guard = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok((guard.endpoint.clone(), guard.relay_policy.clone()))
    }
}

#[async_trait::async_trait]
impl TransportEndpoint for IrohTransportEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.apply_relay_policy_with_hint(policy, CustomRelayHint::default())
            .await
    }

    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.connect_peer(target, deadline).await?;
        Ok(Box::new(transport))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.accept_peer().await?;
        Ok(Box::new(transport))
    }

    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        let budget = ShutdownDeadline::at(deadline);
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        let endpoint = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .endpoint
            .clone();

        let remaining = budget.remaining();
        if remaining.is_zero() {
            spawn_bounded_endpoint_close(endpoint);
            return Err(AppError::Timeout(
                "关闭本地 Iroh 端点前截止时间已耗尽".to_owned(),
            ));
        }

        if tokio::time::timeout(remaining, endpoint.close())
            .await
            .is_err()
        {
            spawn_bounded_endpoint_close(endpoint);
            return Err(AppError::Timeout(
                "关闭本地 Iroh 端点超过有界截止时间".to_owned(),
            ));
        }
        Ok(())
    }
}
