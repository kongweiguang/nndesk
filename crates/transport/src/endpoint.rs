//! Iroh 1.x 本地传输端点实现：持久/临时 Ed25519 密钥、三态 RelayPolicy、ALPN 路由与有界关闭。
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    str::FromStr,
    sync::{
        RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher as _,
    endpoint::{BindOpts, QuicTransportConfig, VarInt, presets},
    tls::CaTlsConfig,
};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::{EndpointIdentity, TransportPathKind};
use nndesk_protocol::PROTOCOL_ALPN;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use crate::{
    discovery::{
        NNDESK_MDNS_SERVICE_NAME, build_peer_address_from_endpoint, peer_address_to_endpoint_addr,
    },
    multiplexer::IrohPeerTransport,
    proxy::{normalize_http_proxy_url, resolve_system_http_proxy},
    stats::classify_ip_path_kind,
    stun::{StunNatProbeResult, probe_domestic_stun_mapping},
    video_queue::VideoQueueConfig,
};

const DEFAULT_ONLINE_TIMEOUT: Duration = Duration::from_secs(4);
const PRE_DIAL_RELAY_WAIT_CAP: Duration = Duration::from_secs(5);
const POLICY_SWAP_CLOSE_BUDGET: Duration = Duration::from_secs(3);
const DATAGRAM_BUFFER_BYTES: usize = 256 * 1024;
const CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const CONNECTION_SEND_WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const STREAM_RECEIVE_WINDOW_BYTES: u32 = 2 * 1024 * 1024;
const MAX_CONCURRENT_UNI_STREAMS: u32 = 256;
const MAX_CONCURRENT_BIDI_STREAMS: u32 = 64;

/// 经严格校验后的中继运行模式，确保 `Custom` 与 `Disabled` 绝不隐式连接公共 N0 基础设施。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    DefaultN0,
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// 判断当前策略是否允许使用中继转发路径。
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// 校验并解析 `RelayPolicy`：拒绝空列表或非 `http(s)://` 畸形地址，对合法 URL 保序去重。
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::DefaultN0 => Ok(ValidatedRelayMode::DefaultN0),
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "自定义中继模式至少需要提供一个合法的 http(s):// 中继地址".to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// 解析多条或分隔符拼接的自定义 `iroh-relay` 地址并执行协议头校验与去重。
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法自定义中继地址 `{trimmed}`：{err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址必须使用 http:// 或 https:// 协议：`{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址缺少有效主机名：`{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 自定义中继附加连接提示：指定非默认 QUIC QAD UDP 端口及自建服下发的精确固定证书（DER）。
///
/// 通过将自建服 `/api/v1/health` 返回的 `relay_quic_cert_pem` 解码为 DER 注入 `extra_root_certs_der`，
/// 即便裸公网 IP 自建部署未申请公信 CA 证书，客户端也能在严格校验证书的前提下完成 UDP QAD 地址发现与 P2P 打洞。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// 自定义 QUIC 地址发现（QAD）UDP 端口；`None` 时沿用默认端口 `7842`。
    pub quic_port: Option<u16>,
    /// 额外信任的 X.509 证书 DER 字节列表（与内置 Mozilla 根证书合并，绝不跳过 TLS 校验）。
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

/// 本地端点与 Home Relay 的真实连接健康快照（用于状态栏准确呈现与建链失败根因诊断）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    /// 是否已与至少一个 Home Relay 建立活跃连接。
    pub connected: bool,
    /// 当前选定或已连通的 Home Relay URL（禁用中继或尚未选定时为 `None`）。
    pub home_relay_url: Option<String>,
    /// 最近一次连接 Home Relay 的错误详情（已连接或尚未发生错误时为 `None`）。
    pub last_error: Option<String>,
    /// 当前端点已观测到的公网直连候选地址数量（QAD/STUN 探测结果）。
    pub observed_public_addrs: usize,
}

/// 构造 `IrohTransportEndpoint` 所需的启动参数。
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    /// 持久化 32 字节 Ed25519 私钥种子；为 `None` 时自动生成临时密钥。
    pub secret_key: Option<[u8; 32]>,
    /// 中继访问策略（默认 N0 / 自定义私有中继 / 禁用公网中继）。
    pub relay_policy: RelayPolicy,
    /// 自定义中继的 QAD 端口与证书固定提示（仅在 `RelayPolicy::Custom` 下生效）。
    pub custom_relay_hint: CustomRelayHint,
    /// 显式 HTTP/HTTPS 代理 URL；为 `None` 时 `DefaultN0` 模式自动探测环境变量与 Windows 系统代理。
    pub proxy_url: Option<String>,
    /// 是否监听并接受 `PROTOCOL_ALPN = b"nndesk/1"` 入站连接。
    pub accept_incoming: bool,
    /// 是否为端点直接挂载内置 mDNS 地址解析（无 UI 设备列表）。
    ///
    /// 与 `MdnsLanDiscovery::attach_to_endpoint` 二选一：若上层使用 `MdnsLanDiscovery` 获取
    /// 局域网设备列表及动态启停广播，请将此项设为 `false`，避免重复注册两套 mDNS 服务。
    pub enable_mdns: bool,
    /// 启动后等待 Home Relay 预热上线的预算；设为 `Duration::ZERO` 则跳过等待（立即就绪）。
    pub online_timeout: Duration,
    /// 为 `true` 时若超过 `online_timeout` 仍未连上 Home Relay 则直接失败；
    /// 为 `false`（默认）时仅记录告警并允许端点降级启动，由 Iroh 在后台自动重连。
    pub strict_online_check: bool,
    /// 是否在 `DefaultN0` 非环回模式下启用国内 STUN 锥形 NAT 探测并注入真实国内公网直连候选地址。
    ///
    /// 可有效绕过海外代理分流对 N0 QAD 探测的污染，让处于透明代理/旁路由环境下的双国内家庭网秒级打通 P2P 直连。
    pub enable_domestic_stun_probe: bool,
    /// 仅绑定 `127.0.0.1:0` 环回套接字（适用于本机环回与自动化集成测试）。
    pub bind_loopback_only: bool,
    /// Plane 2 视频零积压队列配置，传递给该端点建链后的全部 `IrohPeerTransport`。
    pub video_queue: VideoQueueConfig,
}

impl Default for EndpointConfig {
    /// 返回面向桌面端与宿主服务的默认生产端点配置（非致命预热，弱网/离线也可启动）。
    fn default() -> Self {
        Self {
            secret_key: None,
            relay_policy: RelayPolicy::DefaultN0,
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            enable_mdns: true,
            online_timeout: DEFAULT_ONLINE_TIMEOUT,
            strict_online_check: false,
            enable_domestic_stun_probe: true,
            bind_loopback_only: false,
            video_queue: VideoQueueConfig::default(),
        }
    }
}

impl EndpointConfig {
    /// 构造禁用公网中继且仅绑定本机环回接口的轻量配置，避免测试接触公网 N0。
    pub fn loopback() -> Self {
        Self {
            secret_key: None,
            relay_policy: RelayPolicy::Disabled,
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            enable_mdns: false,
            online_timeout: Duration::ZERO,
            strict_online_check: false,
            enable_domestic_stun_probe: false,
            bind_loopback_only: true,
            video_queue: VideoQueueConfig::default(),
        }
    }

    /// 配置持久化 32 字节 Ed25519 私钥，确保跨重启保持固定 `EndpointIdentity`。
    pub fn with_secret_key(mut self, key_bytes: [u8; 32]) -> Self {
        self.secret_key = Some(key_bytes);
        self
    }

    /// 指定中继策略。
    pub fn with_relay_policy(mut self, policy: RelayPolicy) -> Self {
        self.relay_policy = policy;
        self
    }

    /// 指定自定义中继的 QUIC QAD 端口与证书固定提示。
    pub fn with_custom_relay_hint(mut self, hint: CustomRelayHint) -> Self {
        self.custom_relay_hint = hint;
        self
    }

    /// 显式覆盖 HTTP/HTTPS 代理地址（支持 `http://` / `https://` 或裸 `host:port`）。
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// 配置是否开启局域网 mDNS 发现。
    pub fn with_mdns(mut self, enabled: bool) -> Self {
        self.enable_mdns = enabled;
        self
    }

    /// 配置等待中继上线预热预算。
    pub fn with_online_timeout(mut self, timeout: Duration) -> Self {
        self.online_timeout = timeout;
        self
    }

    /// 配置中继预热超时后是否直接阻断启动（默认 `false`，避免国内弱网/离线时桌面程序静默闪退）。
    pub fn with_strict_online_check(mut self, strict: bool) -> Self {
        self.strict_online_check = strict;
        self
    }

    /// 配置是否启用国内 STUN 锥形 NAT 探测（仅 `DefaultN0` 非环回模式生效）。
    pub fn with_domestic_stun_probe(mut self, enabled: bool) -> Self {
        self.enable_domestic_stun_probe = enabled;
        self
    }

    /// 配置 Plane 2 视频零积压队列参数。
    pub fn with_video_queue(mut self, video_queue: VideoQueueConfig) -> Self {
        self.video_queue = video_queue;
        self
    }
}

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
    pub fn local_peer_address(&self) -> Result<PeerAddress, AppError> {
        let endpoint = self.current_endpoint()?;
        build_peer_address_from_endpoint(&endpoint)
    }

    /// 采样本地端点当前 Home Relay 连接健康状态与已探测公网直连地址数量。
    pub fn relay_connection_snapshot(&self) -> RelayConnectionSnapshot {
        match self.current_endpoint() {
            Ok(endpoint) => inspect_relay_connection(&endpoint),
            Err(_) => RelayConnectionSnapshot::default(),
        }
    }

    /// 在绝对截止时间内向目标节点建立四平面复用连接，返回具象 `IrohPeerTransport` 以便直接观测队列指标。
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
        let allow_relay = !matches!(policy, RelayPolicy::Disabled);
        let endpoint_addr = peer_address_to_endpoint_addr(&target, allow_relay)?;

        // 若启用了中继但本机 Home Relay 尚未连上（如刚启动、刚切网或弱网重连中），
        // 在拨号前最多留出总预算的 1/3（上限 5s）等待 Home Relay 上线，避免无中继路由时白白消耗 QUIC 握手机会。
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
                    &target,
                    &relay_snap,
                    false,
                    Some(&err.to_string()),
                );
                return Err(AppError::Transport(message));
            }
            Err(_) => {
                let relay_snap = inspect_relay_connection(&endpoint);
                let message = diagnose_connect_failure(&policy, &target, &relay_snap, true, None);
                return Err(AppError::Timeout(message));
            }
        };

        match IrohPeerTransport::from_initiator(conn.clone(), self.config.video_queue, budget).await
        {
            Ok(transport) => Ok(transport),
            Err(err) => {
                // Plane 0 初始化失败时显式关闭已建好的底层 QUIC 连接，避免对端滞留半开会话。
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
                // 可能是热切换 RelayPolicy 导致的旧端点关闭，重新获取最新端点继续监听。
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

    /// 原子快照当前活跃 `Endpoint` 与 `RelayPolicy`。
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
    /// 返回本机节点固定公钥标识（热切换中继策略后保持严格不变）。
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    /// 热更新中继策略：先严格校验新策略，再复用同一 `SecretKey` 重建底层端点并有界关闭旧端点。
    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.apply_relay_policy_with_hint(policy, CustomRelayHint::default())
            .await
    }

    /// 在绝对截止时间前发起对目标节点的四平面 QUIC P2P 建链。
    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.connect_peer(target, deadline).await?;
        Ok(Box::new(transport))
    }

    /// 等待并接受下一个入站四平面 P2P 连接。
    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        let transport = self.accept_peer().await?;
        Ok(Box::new(transport))
    }

    /// 在绝对截止时间前优雅关闭本地端点并释放所有 UDP/Relay 资源，绝不无限挂起或泄漏底层端口。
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
            // 零预算场景仍必须异步触发底层端点关闭，防止 `closed == true` 后端口永久泄漏。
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

/// 按校验后的中继策略、国内 STUN 探测与自定义 QAD/证书提示构造底层 `iroh::Endpoint`：
/// - `DefaultN0` 使用 `presets::N0` 并启用官方中继与打洞，自动继承环境变量或 Windows 系统 HTTP 代理，
///   同时在非环回模式下执行国内 STUN 并发探测并复用同一本地 IPv4 端口注入真实国内公网 `external_addr`；
/// - `Custom` / `Disabled` 严格使用 `presets::Minimal`，避免向公共 N0 DNS/Pkarr 或公网 STUN 发起隐式外联；
/// - `Custom` 模式按 `hint` 写入自定义 QAD 端口（缺省为 `7842`）并叠加额外信任根证书用于精确证书固定。
async fn bind_raw_endpoint(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
) -> Result<Endpoint, AppError> {
    let stun_probe = if matches!(mode, ValidatedRelayMode::DefaultN0)
        && !config.bind_loopback_only
        && config.enable_domestic_stun_probe
    {
        probe_domestic_stun_mapping().await
    } else {
        None
    };

    let endpoint = if let Some(probe) = stun_probe {
        let builder = build_endpoint_builder(secret_key, config, mode, hint, Some(probe))?;
        match builder.bind().await {
            Ok(ep) => ep,
            Err(err) => {
                warn!(
                    local_port = probe.local_port,
                    error = %err,
                    "复用 STUN 探测 UDP 端口绑定失败，已自动回退随机端口继续启动"
                );
                build_endpoint_builder(secret_key, config, mode, hint, None)?
                    .bind()
                    .await
                    .map_err(|bind_err| {
                        AppError::Transport(format!("绑定本地 Iroh 端点失败：{bind_err}"))
                    })?
            }
        }
    } else {
        build_endpoint_builder(secret_key, config, mode, hint, None)?
            .bind()
            .await
            .map_err(|err| AppError::Transport(format!("绑定本地 Iroh 端点失败：{err}")))?
    };

    if mode.allows_relay()
        && !config.online_timeout.is_zero()
        && tokio::time::timeout(config.online_timeout, endpoint.online())
            .await
            .is_err()
    {
        if config.strict_online_check {
            // 严格模式下超时后立即关闭刚绑定的端点，防止失败路径泄漏 UDP 套接字与后台任务。
            if tokio::time::timeout(Duration::from_secs(1), endpoint.close())
                .await
                .is_err()
            {
                spawn_bounded_endpoint_close(endpoint);
            }
            return Err(AppError::Timeout("等待 Home Relay 上线超时".to_owned()));
        }
        let snap = inspect_relay_connection(&endpoint);
        warn!(
            wait_ms = config.online_timeout.as_millis() as u64,
            last_error = ?snap.last_error,
            "Home Relay 在预热窗口内尚未完成握手，端点已降级就绪并将由 Iroh 在后台自动重连"
        );
    }

    Ok(endpoint)
}

/// 组装 `iroh::endpoint::Builder`，集中处理代理、自定义中继证书固定、环回与 STUN 端口复用绑定。
fn build_endpoint_builder(
    secret_key: &SecretKey,
    config: &EndpointConfig,
    mode: &ValidatedRelayMode,
    hint: &CustomRelayHint,
    stun_probe: Option<StunNatProbeResult>,
) -> Result<iroh::endpoint::Builder, AppError> {
    let mut builder = match mode {
        ValidatedRelayMode::DefaultN0 => {
            let mut b = Endpoint::builder(presets::N0);
            let proxy = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
                .or_else(resolve_system_http_proxy);
            if let Some(proxy_url) = proxy {
                info!(
                    proxy = %proxy_url,
                    "DefaultN0 端点已自动应用 HTTP/HTTPS 代理，用于加速或连通海外 N0 中继与 Pkarr 发现"
                );
                b = b.proxy_url(proxy_url.into());
            }
            b
        }
        ValidatedRelayMode::Custom(urls) => {
            let relay_configs: Vec<RelayConfig> = urls
                .iter()
                .cloned()
                .map(|url| {
                    let mut cfg = RelayConfig::from(url);
                    if let Some(port) = hint.quic_port
                        && let Some(quic) = cfg.quic.as_mut()
                    {
                        quic.port = port;
                    }
                    cfg
                })
                .collect();
            let relay_map = RelayMap::from_iter(relay_configs);
            let mut b =
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(relay_map));
            if let Some(proxy_url) = config
                .proxy_url
                .as_deref()
                .and_then(normalize_http_proxy_url)
            {
                b = b.proxy_url(proxy_url.into());
            }
            if !hint.extra_root_certs_der.is_empty() {
                let ca_tls = CaTlsConfig::embedded()
                    .with_extra_roots(hint.extra_root_certs_der.iter().cloned().map(Into::into));
                b = b.ca_tls_config(ca_tls);
            }
            b
        }
        ValidatedRelayMode::Disabled => {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        }
    };

    builder = builder
        .secret_key(secret_key.clone())
        .transport_config(build_quic_transport_config());

    if config.accept_incoming {
        builder = builder.alpns(vec![PROTOCOL_ALPN.to_vec()]);
    }

    if config.bind_loopback_only {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .map_err(|err| AppError::Transport(format!("配置环回监听地址失败：{err}")))?;
    } else if let Some(probe) = stun_probe {
        builder = builder
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, probe.local_port))
            .map_err(|err| AppError::Transport(format!("绑定 STUN 复用 IPv4 端口失败：{err}")))?
            .bind_addr_with_opts(
                (Ipv6Addr::UNSPECIFIED, 0),
                BindOpts::default().set_is_required(false),
            )
            .map_err(|err| AppError::Transport(format!("配置可选 IPv6 监听地址失败：{err}")))?
            .external_addr(probe.external_addr);
    }

    if config.enable_mdns {
        builder = builder
            .address_lookup(MdnsAddressLookup::builder().service_name(NNDESK_MDNS_SERVICE_NAME));
    }

    Ok(builder)
}

/// 读取底层 `iroh::Endpoint` 的实时 Home Relay 连接状态与公网直连地址数量。
pub fn inspect_relay_connection(endpoint: &Endpoint) -> RelayConnectionSnapshot {
    let statuses = endpoint.home_relay_status().get();
    let connected_relay = statuses
        .iter()
        .find(|status| status.is_connected())
        .map(|status| status.url().to_string());
    let fallback_relay = statuses.first().map(|status| status.url().to_string());
    let last_error = if connected_relay.is_some() {
        None
    } else {
        statuses
            .iter()
            .find_map(|status| status.last_error().map(|err| format!("{err:#}")))
    };
    let addr = endpoint.addr();
    let observed_public_addrs = addr
        .ip_addrs()
        .filter(|sock| classify_ip_path_kind(sock.ip()) == TransportPathKind::DirectWan)
        .count();
    let home_relay_url = connected_relay
        .clone()
        .or(fallback_relay)
        .or_else(|| addr.relay_urls().next().map(ToString::to_string));

    RelayConnectionSnapshot {
        connected: connected_relay.is_some(),
        home_relay_url,
        last_error,
        observed_public_addrs,
    }
}

/// 根据本机中继健康度、当前策略与目标票据完整度，生成可直接指导排查的中文建链失败原因。
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "连接对端 Iroh 节点超时"
    } else {
        "连接对端 Iroh 节点失败"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（底层错误：{s}）"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return format!(
            "{prefix}：当前已禁用公网中继（仅允许局域网直连），跨网连接请在「设置 → 网络」启用默认 N0 或自建中继{detail_suffix}"
        );
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::DefaultN0 => "海外默认 N0 公共中继",
            RelayPolicy::Custom(_) => "自定义私有中继",
            RelayPolicy::Disabled => "中继",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!("：{e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}：本机尚未连通{relay_kind}{err_hint}。公网跨家庭网连接需双方均连通同一套中继，请检查网络/系统代理或部署国内自建 nndesk-server 中继{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("已连通");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix}（本机中继 {local_host} 已连通，对端中继 {peer_host}）：请确认对端未关闭程序、双方使用同一套中继且对端网络可访问该中继；国内跨家庭网若海外 N0 丢包/受限，建议改用自建 nndesk-server 中继{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix}（本机中继 {local_host} 已连通，但目标未附带中继地址且公网 Pkarr 节点查询未命中）：请让对端刷新并重新复制最新 nnd1: 分享票据，或确认双方均可访问 dns.iroh.link / 改用自建中继{detail_suffix}"
            )
        }
    }
}

/// 提取中继 URL 的主机名（去除 `https://` 与末尾斜杠），避免弹窗文案过长。
fn short_relay_host(url: &str) -> &str {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.trim_end_matches('/').trim_end_matches('.')
}

/// 在调用方预算耗尽或超时后，以独立有界任务继续完成底层 `Endpoint::close()` 回收端口资源。
fn spawn_bounded_endpoint_close(endpoint: Endpoint) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(POLICY_SWAP_CLOSE_BUDGET, endpoint.close()).await;
    });
}

/// 构造适配远程桌面四平面并发与高频 Datagram 的 QUIC 传输参数。
///
/// 设计取舍：
/// - 启用 BBRv3 拥塞控制替代默认 CUBIC，以实测交付速率与最小 RTT 节流发包，避免应用受限实时桌面流
///   在 Wi-Fi/公网上制造周期性丢包与缓冲膨胀，同时提升多路径吞吐平稳度；
/// - 显式将单流接收窗口（2 MiB）限制为连接总窗口（16 MiB）的 1/8，防止大文件流耗尽连接流控信用；
/// - 开启 5 秒周期保活（`keep_alive_interval`）防止 NAT/防火墙静默回收。
fn build_quic_transport_config() -> QuicTransportConfig {
    let mut builder = QuicTransportConfig::builder()
        .congestion_controller_factory(std::sync::Arc::new(
            noq_proto::congestion::Bbr3Config::default(),
        ))
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW_BYTES))
        .send_window(CONNECTION_SEND_WINDOW_BYTES)
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES)
        .max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS))
        .keep_alive_interval(Duration::from_secs(5));
    if let Ok(idle_timeout) = Duration::from_secs(20).try_into() {
        builder = builder.max_idle_timeout(Some(idle_timeout));
    }
    builder.build()
}
