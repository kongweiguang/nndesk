//! 局域网 mDNS 自动发现（`iroh-mdns-address-lookup 0.6`）与连接票据（`nnd1:`）寻址辅助。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::poll_fn,
    net::SocketAddr,
    pin::Pin,
    str::FromStr,
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use futures_core::Stream;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayUrl,
    address_lookup::{
        AddressLookup, EndpointData, Error as AddressLookupError, Item as AddressLookupItem,
        UserData,
    },
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use nndesk_application::{
    AppError,
    directory::{ShareTicket, device_service::SHARE_TICKET_PREFIX},
    ports::transport::{DiscoveredLanPeer, LanDiscovery, PeerAddress},
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// NNDesk 局域网 mDNS 专属服务名，避免与其它 Iroh 应用的广播记录混淆。
pub const NNDESK_MDNS_SERVICE_NAME: &str = "nndesk";

const DEFAULT_MDNS_CADENCE: Duration = Duration::from_millis(700);
const DEFAULT_PEER_TTL: Duration = Duration::from_secs(30);
const USER_DATA_PREFIX: &str = "nnd1|";

/// 局域网 mDNS 发现配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanDiscoveryConfig {
    pub service_name: String,
    pub cadence: Duration,
    pub peer_ttl: Duration,
}

impl Default for LanDiscoveryConfig {
    /// 返回默认局域网发现参数（服务名 `nndesk`、700ms 探测节拍、30 秒节点过期时间）。
    fn default() -> Self {
        Self {
            service_name: NNDESK_MDNS_SERVICE_NAME.to_owned(),
            cadence: DEFAULT_MDNS_CADENCE,
            peer_ttl: DEFAULT_PEER_TTL,
        }
    }
}

#[derive(Clone, Debug)]
struct PeerCacheEntry {
    peer: DiscoveredLanPeer,
    last_seen: Instant,
}

#[derive(Clone, Debug, Default)]
struct SwappableMdnsProxy {
    inner: Arc<StdRwLock<Option<MdnsAddressLookup>>>,
}

impl SwappableMdnsProxy {
    /// 原子替换底层活跃的 `MdnsAddressLookup`，确保旧实例引用计数归零并立即停止广播。
    fn swap(&self, next: Option<MdnsAddressLookup>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
    }
}

impl AddressLookup for SwappableMdnsProxy {
    /// 将端点最新地址变更转发给当前活跃的 mDNS 实例。
    fn publish(&self, data: &EndpointData) {
        let current = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(lookup) = current {
            lookup.publish(data);
        }
    }

    /// 将按 `EndpointId` 发起的地址查询转发给当前活跃的 mDNS 实例。
    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<Pin<Box<dyn Stream<Item = Result<AddressLookupItem, AddressLookupError>> + Send>>>
    {
        let current = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        current.resolve(endpoint_id)
    }
}

struct ActiveMdnsSession {
    shutdown: CancellationToken,
    subscriber_task: JoinHandle<()>,
}

impl ActiveMdnsSession {
    /// 立即取消事件订阅任务。
    fn stop(self) {
        self.shutdown.cancel();
        self.subscriber_task.abort();
    }
}

/// 基于 `iroh-mdns-address-lookup` 的局域网零配置发现实现，支持自动过期清理、防自环过滤与中继切换后端点重挂。
pub struct MdnsLanDiscovery {
    local_id: EndpointIdentity,
    local_raw_id: Option<EndpointId>,
    endpoint: StdMutex<Option<Endpoint>>,
    last_advertise: StdMutex<(bool, Option<UserData>)>,
    proxy: SwappableMdnsProxy,
    config: LanDiscoveryConfig,
    peers: Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    session: AsyncMutex<Option<ActiveMdnsSession>>,
}

impl MdnsLanDiscovery {
    /// 绑定到 `IrohTransportEndpoint` 并自动注册端点热替换钩子：
    /// 无论上层何时调用 `apply_relay_policy_with_hint` 切换中继或“仅局域网模式”，均自动把 mDNS 代理重挂到新端点并刷新端口广播。
    pub async fn attach_to_transport(
        transport: &crate::endpoint::IrohTransportEndpoint,
        config: LanDiscoveryConfig,
    ) -> Result<Arc<Self>, AppError> {
        let raw_endpoint = transport.current_endpoint()?;
        let discovery = Arc::new(Self::attach_to_endpoint(raw_endpoint, config).await?);
        let weak = Arc::downgrade(&discovery);
        transport.set_endpoint_swap_hook(Arc::new(move |new_endpoint| {
            if let Some(live) = weak.upgrade() {
                live.reattach_endpoint(new_endpoint);
            }
        }));
        Ok(discovery)
    }

    /// 绑定到运行中的 `iroh::Endpoint` 并启动被动局域网监听（暂不对外广播设备名）。
    ///
    /// 注意：与 `EndpointConfig::enable_mdns` 二选一，使用本方法前应将 `enable_mdns` 设为 `false`，
    /// 避免同一端点上重复注册两套 mDNS 服务。
    pub async fn attach_to_endpoint(
        endpoint: Endpoint,
        config: LanDiscoveryConfig,
    ) -> Result<Self, AppError> {
        let local_raw_id = endpoint.id();
        let local_id = EndpointIdentity::parse(local_raw_id.to_string())?;
        let proxy = SwappableMdnsProxy::default();
        if let Ok(services) = endpoint.address_lookup() {
            // 仅注册唯一可热替换代理，防止启停广播时重复叠加泄露 mDNS 后台任务。
            services.add(proxy.clone());
        }
        let discovery = Self {
            local_id,
            local_raw_id: Some(local_raw_id),
            endpoint: StdMutex::new(Some(endpoint)),
            last_advertise: StdMutex::new((false, None)),
            proxy,
            config,
            peers: Arc::new(StdMutex::new(BTreeMap::new())),
            session: AsyncMutex::new(None),
        };
        discovery.start_mdns_session(false, None).await?;
        Ok(discovery)
    }

    /// 将当前 mDNS 代理热重挂到中继策略切换后新创建的 `iroh::Endpoint`，并立即按新端口刷新对外广播。
    pub fn reattach_endpoint(&self, new_endpoint: Endpoint) {
        if let Ok(services) = new_endpoint.address_lookup() {
            services.add(self.proxy.clone());
        }
        let (advertise, user_data) = self
            .last_advertise
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        new_endpoint.set_user_data_for_address_lookup(user_data.clone());
        if advertise {
            let mut data = EndpointData::from(new_endpoint.addr());
            data.set_user_data(user_data);
            self.proxy.publish(&data);
        }
        *self
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(new_endpoint);
        debug!(
            endpoint_id = %self.local_id.short_label(),
            advertise,
            "热切换中继端点后已自动重挂 MdnsLanDiscovery 并刷新局域网地址"
        );
    }

    /// 构造纯内存模式的局域网发现表（不打开组播套接字），用于离线与确定性过期测试。
    pub fn in_memory(local_id: EndpointIdentity, config: LanDiscoveryConfig) -> Self {
        Self {
            local_id,
            local_raw_id: None,
            endpoint: StdMutex::new(None),
            last_advertise: StdMutex::new((false, None)),
            proxy: SwappableMdnsProxy::default(),
            config,
            peers: Arc::new(StdMutex::new(BTreeMap::new())),
            session: AsyncMutex::new(None),
        }
    }

    /// 返回当前发现器关联的本机节点标识。
    pub fn local_endpoint_id(&self) -> &EndpointIdentity {
        &self.local_id
    }

    /// 将一条 `DiscoveryEvent` 合并进局域网缓存：自动忽略本机回环并响应过期驱逐事件。
    pub fn ingest_event(
        &self,
        event: DiscoveryEvent,
        observed_at: Instant,
        wall_time: DateTime<Utc>,
    ) {
        apply_discovery_event(&self.local_id, &self.peers, event, observed_at, wall_time);
    }

    /// 直接记录或刷新一条局域网发现节点（自动过滤本机自身）。
    pub fn record_peer_at(&self, peer: DiscoveredLanPeer, observed_at: Instant) {
        if peer.endpoint_id == self.local_id {
            return;
        }
        let mut guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            peer.endpoint_id.clone(),
            PeerCacheEntry {
                peer,
                last_seen: observed_at,
            },
        );
    }

    /// 按指定单调时刻驱逐所有超过 `peer_ttl` 的过期节点并返回清理数量。
    pub fn prune_expired_at(&self, now: Instant) -> usize {
        let mut guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.len();
        let ttl = self.config.peer_ttl;
        guard.retain(|_, entry| now.saturating_duration_since(entry.last_seen) <= ttl);
        before.saturating_sub(guard.len())
    }

    /// 在指定单调时刻返回已过滤过期项后的稳定排序局域网节点快照。
    pub fn discovered_peers_at(&self, now: Instant) -> Vec<DiscoveredLanPeer> {
        let _ = self.prune_expired_at(now);
        let guard = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut list: Vec<DiscoveredLanPeer> =
            guard.values().map(|entry| entry.peer.clone()).collect();
        list.sort_by(|lhs, rhs| {
            lhs.device_name
                .to_lowercase()
                .cmp(&rhs.device_name.to_lowercase())
                .then_with(|| lhs.endpoint_id.cmp(&rhs.endpoint_id))
        });
        list
    }

    /// 启动或重建底层 `MdnsAddressLookup` 会话并订阅其事件流。
    async fn start_mdns_session(
        &self,
        advertise: bool,
        user_data: Option<UserData>,
    ) -> Result<(), AppError> {
        let Some(raw_id) = self.local_raw_id else {
            return Ok(());
        };
        let cadence = if self.config.cadence.is_zero() {
            DEFAULT_MDNS_CADENCE
        } else {
            self.config.cadence
        };

        let lookup = MdnsAddressLookup::builder()
            .advertise(advertise)
            .service_name(self.config.service_name.clone())
            .discovery_cadence(cadence)
            .build(raw_id)
            .map_err(|err| AppError::Transport(format!("启动局域网 mDNS 发现失败：{err}")))?;

        *self
            .last_advertise
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = (advertise, user_data.clone());
        let events = lookup.subscribe().await;
        let current_endpoint = self
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(endpoint) = current_endpoint {
            endpoint.set_user_data_for_address_lookup(user_data.clone());
            if advertise {
                let mut data = EndpointData::from(endpoint.addr());
                data.set_user_data(user_data);
                lookup.publish(&data);
            }
        }
        self.proxy.swap(Some(lookup));

        let shutdown = CancellationToken::new();
        let subscriber_task = tokio::spawn(run_mdns_subscriber(
            self.local_id.clone(),
            Arc::clone(&self.peers),
            events,
            shutdown.clone(),
        ));

        let mut guard = self.session.lock().await;
        if let Some(previous) = guard.replace(ActiveMdnsSession {
            shutdown,
            subscriber_task,
        }) {
            previous.stop();
        }
        Ok(())
    }
}

impl Drop for MdnsLanDiscovery {
    /// 析构时卸载代理中的 mDNS 实例并终止后台订阅任务，确保零句柄与零协程泄漏。
    fn drop(&mut self) {
        self.proxy.swap(None);
        if let Ok(mut guard) = self.session.try_lock()
            && let Some(active) = guard.take()
        {
            active.stop();
        }
    }
}

#[async_trait::async_trait]
impl LanDiscovery for MdnsLanDiscovery {
    /// 启动本机局域网 mDNS 广播，通过 `UserData` 公布设备名称与操作系统类型。
    async fn start_advertising(&self, device_name: &str, os: DeviceOs) -> Result<(), AppError> {
        let user_data = encode_mdns_user_data(device_name, os)?;
        self.start_mdns_session(true, Some(user_data)).await
    }

    /// 停止局域网广播并切回静默被动扫描模式（不再向同网段宣告本机设备信息）。
    async fn stop_advertising(&self) -> Result<(), AppError> {
        let current_ep = self
            .endpoint
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(endpoint) = current_ep {
            endpoint.set_user_data_for_address_lookup(None);
        }
        if self.local_raw_id.is_some() {
            self.start_mdns_session(false, None).await?;
        }
        Ok(())
    }

    /// 返回当前可见且未过期的局域网 NNDesk 设备快照。
    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError> {
        Ok(self.discovered_peers_at(Instant::now()))
    }
}

/// 后台消费 `MdnsAddressLookup::subscribe()` 事件流并刷新发现缓存。
async fn run_mdns_subscriber<S>(
    local_id: EndpointIdentity,
    peers: Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    mut events: S,
    shutdown: CancellationToken,
) where
    S: Stream<Item = DiscoveryEvent> + Unpin + Send + 'static,
{
    loop {
        let next_event = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            item = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)) => item,
        };
        let Some(event) = next_event else {
            debug!("mDNS 事件订阅流已结束");
            break;
        };
        apply_discovery_event(&local_id, &peers, event, Instant::now(), Utc::now());
    }
}

/// 将单条 mDNS 发现/过期事件写入缓存表，过滤本机回环并解析设备名与操作系统提示。
fn apply_discovery_event(
    local_id: &EndpointIdentity,
    peers: &Arc<StdMutex<BTreeMap<EndpointIdentity, PeerCacheEntry>>>,
    event: DiscoveryEvent,
    observed_at: Instant,
    wall_time: DateTime<Utc>,
) {
    match event {
        DiscoveryEvent::Discovered { endpoint_info, .. } => {
            let Ok(peer_id) = EndpointIdentity::parse(endpoint_info.endpoint_id.to_string()) else {
                warn!("忽略无法规范化的 mDNS EndpointId");
                return;
            };
            if &peer_id == local_id {
                return;
            }
            let (device_name, os) = endpoint_info
                .user_data()
                .and_then(|ud| decode_mdns_user_data(ud.as_ref()))
                .unwrap_or_else(|| (peer_id.short_label(), DeviceOs::Unknown));
            let addresses: Vec<String> =
                endpoint_info.ip_addrs().map(ToString::to_string).collect();
            let peer = DiscoveredLanPeer {
                endpoint_id: peer_id.clone(),
                device_name,
                os,
                addresses,
                discovered_at: wall_time,
            };
            let mut guard = peers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                peer_id,
                PeerCacheEntry {
                    peer,
                    last_seen: observed_at,
                },
            );
        }
        DiscoveryEvent::Expired { endpoint_id } => {
            if let Ok(peer_id) = EndpointIdentity::parse(endpoint_id.to_string()) {
                let mut guard = peers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&peer_id);
            }
        }
        _ => {}
    }
}

/// 将设备名与操作系统编码为满足 `UserData::MAX_LENGTH`（245 字节）上限的紧凑 TXT 字符串。
pub fn encode_mdns_user_data(device_name: &str, os: DeviceOs) -> Result<UserData, AppError> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidState(
            "局域网广播设备名称不能为空".to_owned(),
        ));
    }
    let os_tag = match os {
        DeviceOs::Windows => "win",
        DeviceOs::MacOs => "mac",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    };
    let prefix = format!("{USER_DATA_PREFIX}{os_tag}|");
    let max_name_bytes = UserData::MAX_LENGTH.saturating_sub(prefix.len());
    let sanitized: String = trimmed
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    let truncated_name = truncate_utf8_str(&sanitized, max_name_bytes);
    let encoded = format!("{prefix}{truncated_name}");
    UserData::from_str(&encoded)
        .map_err(|err| AppError::InvalidState(format!("构造 mDNS UserData 失败：{err}")))
}

/// 从 mDNS `UserData` 解析设备名称与操作系统类型；不匹配 NNDesk 前缀时返回 `None`。
pub fn decode_mdns_user_data(raw: &str) -> Option<(String, DeviceOs)> {
    let rest = raw.strip_prefix(USER_DATA_PREFIX)?;
    let (os_tag, name) = rest.split_once('|')?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let os = match os_tag {
        "win" => DeviceOs::Windows,
        "mac" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    };
    Some((trimmed.to_owned(), os))
}

/// 从运行中的 `iroh::Endpoint` 提取当前完整直连地址与 Home Relay，构造标准 `PeerAddress`。
pub fn build_peer_address_from_endpoint(endpoint: &Endpoint) -> Result<PeerAddress, AppError> {
    let addr = endpoint.addr();
    let endpoint_id = EndpointIdentity::parse(addr.id.to_string())?;
    let direct_addrs: Vec<String> = addr.ip_addrs().map(ToString::to_string).collect();
    let relay_url = addr.relay_urls().next().map(ToString::to_string);
    Ok(PeerAddress {
        endpoint_id,
        direct_addrs,
        relay_url,
    })
}

/// 将领域/应用层 `PeerAddress` 严格转换为 Iroh 1.x `EndpointAddr`；按中继策略决定是否注入 `RelayUrl`。
pub fn peer_address_to_endpoint_addr(
    peer: &PeerAddress,
    allow_relay: bool,
) -> Result<EndpointAddr, AppError> {
    let id = EndpointId::from_str(peer.endpoint_id.as_str()).map_err(|err| {
        AppError::InvalidState(format!(
            "非法 Iroh EndpointId `{}`：{err}",
            peer.endpoint_id.as_str()
        ))
    })?;
    let mut endpoint_addr = EndpointAddr::new(id);
    for raw_addr in &peer.direct_addrs {
        let trimmed = raw_addr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let socket_addr = SocketAddr::from_str(trimmed).map_err(|err| {
            AppError::InvalidState(format!("非法直连套接字地址 `{trimmed}`：{err}"))
        })?;
        endpoint_addr = endpoint_addr.with_ip_addr(socket_addr);
    }
    if allow_relay && let Some(raw_relay) = peer.relay_url.as_deref() {
        let trimmed = raw_relay.trim();
        if !trimmed.is_empty() {
            let relay_url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法中继地址 `{trimmed}`：{err}"))
            })?;
            endpoint_addr = endpoint_addr.with_relay_url(relay_url);
        }
    }
    Ok(endpoint_addr)
}

/// 构建与 `application::directory::ShareTicket` 100% 互通的 `nnd1:` 分享票据，编码前严格校验所有网络地址。
pub fn build_share_ticket(
    address: PeerAddress,
    device_name: Option<String>,
    os: Option<DeviceOs>,
) -> Result<String, AppError> {
    let _ = peer_address_to_endpoint_addr(&address, true)?;
    ShareTicket {
        address,
        device_name,
        os,
    }
    .encode()
}

/// 解析 `nnd1:` 分享票据或裸 `EndpointId`，并用 Iroh 原生解析器验证全部节点与地址字段合法性。
pub fn parse_share_ticket(raw: &str) -> Result<ShareTicket, AppError> {
    let trimmed = raw.trim();
    let ticket = if trimmed.starts_with(SHARE_TICKET_PREFIX) {
        ShareTicket::decode(trimmed)?
    } else {
        let endpoint_id = EndpointIdentity::parse(trimmed)?;
        ShareTicket {
            address: PeerAddress::from_endpoint(endpoint_id),
            device_name: None,
            os: None,
        }
    };
    let _ = peer_address_to_endpoint_addr(&ticket.address, true)?;
    Ok(ticket)
}

/// 按 UTF-8 字符边界安全截断字符串，避免多字节中文设备名被从中间切断。
fn truncate_utf8_str(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
