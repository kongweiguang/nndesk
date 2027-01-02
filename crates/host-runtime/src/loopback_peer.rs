//! 本机自回环连接与候选地址优先排序辅助（由桌面端与无头被控端共享）。
//!
//! @author kongweiguang

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    time::Instant,
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerPathIdentity,
        PeerTransport, TransportEndpoint,
    },
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_transport::{EndpointConfig, IrohPeerTransport, IrohTransportEndpoint};
use tracing::warn;

use crate::shared_peer::SharedPeerTransport;

type BoxedPeerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 判断采集或远端断线错误是否属于 Windows 安全桌面（UAC/锁屏/非交互会话 `0x80070005`）权限拒绝。
pub fn is_access_denied_or_uac_reason(reason: &str) -> bool {
    nndesk_application::is_windows_access_denied_reason(reason)
}

/// 将实时 mDNS 局域网地址、设备簿私网缓存与云端地址提示智能合并并排序：
/// 1. 实时 mDNS 发现的局域网地址排最前；
/// 2. 其余来源中的局域网私网/环回地址统一稳定置顶在公网地址之前；
/// 3. 保留公网直连候选与缺失的 `relay_url` 置于末尾兜底，跨网时无缝打洞或中转。
pub fn enrich_peer_address_with_hints(
    address: &mut PeerAddress,
    cloud_hint: Option<&PeerAddress>,
    mdns_lan_addrs: &[String],
) {
    let mut lan_bucket: Vec<String> = Vec::new();
    let mut wan_bucket: Vec<String> = Vec::new();
    let push_unique = |bucket: &mut Vec<String>, other: &[String], raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && !bucket.iter().any(|existing| existing == trimmed)
            && !other.iter().any(|existing| existing == trimmed)
        {
            bucket.push(trimmed.to_owned());
        }
    };

    for addr in mdns_lan_addrs {
        push_unique(&mut lan_bucket, &wan_bucket, addr);
    }
    let secondary_iter = address
        .direct_addrs
        .iter()
        .chain(cloud_hint.into_iter().flat_map(|h| h.direct_addrs.iter()));
    for addr in secondary_iter {
        let is_lan = nndesk_transport::has_lan_direct_addr(std::slice::from_ref(addr));
        if is_lan {
            push_unique(&mut lan_bucket, &wan_bucket, addr);
        } else {
            push_unique(&mut wan_bucket, &lan_bucket, addr);
        }
    }
    if let Some(hint) = cloud_hint {
        let missing_relay = address
            .relay_url
            .as_deref()
            .is_none_or(|raw| raw.trim().is_empty());
        if missing_relay {
            address.relay_url = hint.relay_url.clone();
        }
    }
    lan_bucket.extend(wan_bucket);
    address.direct_addrs = lan_bucket;
}

/// 为本机自回环连接重写候选直连地址：将 `127.0.0.1:<port>` 与 `[::1]:<port>` 前置并清空公网中继 URL。
pub fn build_self_loopback_target(
    mut target: PeerAddress,
    local_addr: Option<PeerAddress>,
) -> PeerAddress {
    let mut ipv4_loopbacks = Vec::new();
    let mut ipv6_loopbacks = Vec::new();
    let mut originals = Vec::new();

    for raw in local_addr
        .iter()
        .flat_map(|addr| addr.direct_addrs.iter())
        .chain(target.direct_addrs.iter())
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(sock) = trimmed.parse::<SocketAddr>() {
            let port = sock.port();
            if port > 0 {
                match sock {
                    SocketAddr::V4(_) => {
                        let lo = format!("127.0.0.1:{port}");
                        if !ipv4_loopbacks.contains(&lo) {
                            ipv4_loopbacks.push(lo);
                        }
                    }
                    SocketAddr::V6(_) => {
                        let lo6 = format!("[::1]:{port}");
                        if !ipv6_loopbacks.contains(&lo6) {
                            ipv6_loopbacks.push(lo6);
                        }
                    }
                }
            }
        }
        let owned = trimmed.to_owned();
        if !originals.contains(&owned) {
            originals.push(owned);
        }
    }

    let mut merged = ipv4_loopbacks;
    for addr in ipv6_loopbacks.into_iter().chain(originals) {
        if !merged.contains(&addr) {
            merged.push(addr);
        }
    }
    target.direct_addrs = merged;
    target.relay_url = None;
    target
}

/// 本机自身票据回环连接包装器：持有独立临时客户端 `IrohTransportEndpoint`，避免同节点自连报错并在关闭时回收。
pub struct SelfLoopbackPeerTransport {
    inner: SharedPeerTransport,
    client_endpoint: Arc<IrohTransportEndpoint>,
}

impl SelfLoopbackPeerTransport {
    /// 建立指向本机监听端点的临时客户端 QUIC 连接，返回客户端传输包装器与底层 `Arc<IrohPeerTransport>`。
    pub async fn connect_to_local(
        server_endpoint: &IrohTransportEndpoint,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<(Self, Arc<IrohPeerTransport>), AppError> {
        let local_addr = server_endpoint.local_peer_address().ok();
        let loopback_target = build_self_loopback_target(target, local_addr);

        let mut client_cfg = EndpointConfig::loopback();
        client_cfg.accept_incoming = false;
        client_cfg.bind_loopback_only = false;
        let client_endpoint = Arc::new(IrohTransportEndpoint::bind(client_cfg).await?);

        let peer = match client_endpoint
            .connect_peer(loopback_target, deadline)
            .await
        {
            Ok(peer) => Arc::new(peer),
            Err(err) => {
                warn!(error = %err, "连接本机自回环会话失败");
                let _ = client_endpoint.shutdown(deadline).await;
                return Err(AppError::Transport(
                    "连接本机自回环会话失败，请确认本机远控服务正常监听后重试".to_owned(),
                ));
            }
        };
        let transport = Self {
            inner: SharedPeerTransport::new(Arc::clone(&peer)),
            client_endpoint,
        };
        Ok((transport, peer))
    }
}

impl PeerTransport for SelfLoopbackPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    fn active_path_identity(&self) -> PeerPathIdentity {
        self.inner.active_path_identity()
    }

    fn send_control<'life0, 'life1, 'async_trait>(
        &'life0 self,
        message: &'life1 ControlMessage,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_control(message).await })
    }

    fn recv_control<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<ControlMessage>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_control().await })
    }

    fn send_datagram<'life0, 'life1, 'async_trait>(
        &'life0 self,
        packet: &'life1 DatagramPacket,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_datagram(packet).await })
    }

    fn recv_datagram<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<DatagramPacket>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_datagram().await })
    }

    fn send_video_frame<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        header: &'life1 VideoFrameHeader,
        payload: &'life2 [u8],
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_video_frame(header, payload).await })
    }

    fn recv_video_frame<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<IncomingVideoFrame>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_video_frame().await })
    }

    fn open_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
        kind: BulkChannelKind,
    ) -> BoxedPeerFuture<'async_trait, Result<Box<dyn BulkStream>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.open_bulk_stream(kind).await })
    }

    fn accept_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<
        'async_trait,
        Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.accept_bulk_stream().await })
    }

    fn close<'life0, 'life1, 'async_trait>(
        &'life0 self,
        reason: &'life1 str,
        deadline: Instant,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let res = self.inner.close(reason, deadline).await;
            let _ = self.client_endpoint.shutdown(deadline).await;
            res
        })
    }
}
