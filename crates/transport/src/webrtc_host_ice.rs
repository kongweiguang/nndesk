//! `webrtc-host` 纯 Rust Sans-IO `str0m` 实例配置、RFC 3758 PR-SCTP 通道参数、
//! 物理网卡 IPv4 + 原生公网 IPv6 候选绑定及同端口快速 STUN `srflx` 收集模块。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{WEBRTC_DC_BULK, WEBRTC_DC_CTRL, WEBRTC_DC_MEDIA};
use str0m::{
    Candidate, Rtc, RtcConfig,
    channel::{ChannelConfig, ChannelId, Reliability},
    net::Protocol,
};
use tokio::net::{UdpSocket, lookup_host};
use tracing::debug;
use uuid::Uuid;

use crate::{
    net_env::{is_unusable_direct_ip, local_global_ipv6s, local_routable_ipv4s},
    stats::classify_ip_path_kind,
    stun::{
        DEFAULT_DOMESTIC_STUN_SERVERS, FALLBACK_OVERSEAS_STUN_SERVERS, build_stun_binding_request,
        parse_stun_binding_response,
    },
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error},
};

/// 单条 WebRTC SCTP 关联允许缓存的最大待发字节数（4 MiB）。
pub const WEBRTC_SCTP_MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;
/// `str0m` 内部 ICE/PeerStats 统计事件采样周期（250ms），驱动真实 ICE STUN RTT 与吞吐更新。
const WEBRTC_PEER_STATS_INTERVAL: Duration = Duration::from_millis(250);
/// 同端口快速 STUN `srflx` DNS 解析预算（180ms）。
const FAST_SRFLX_DNS_BUDGET: Duration = Duration::from_millis(180);
/// 同端口快速 STUN `srflx` 单轮首包响应预算（240ms），保证国内 Answer SDP 在 ~300ms 内极速返回。
const FAST_SRFLX_RECV_BUDGET: Duration = Duration::from_millis(240);
/// 国内首轮 + 海外回退快速 `srflx` 共享总预算（900ms），为 1.8s 初始憋帧窗口预留充足 ICE 连通时间。
const FAST_SRFLX_TOTAL_BUDGET: Duration = Duration::from_millis(900);

/// 已绑定并注册为 `str0m` 本地 ICE `host` 候选的 UDP 套接字描述。
pub struct BoundIceSocket {
    pub socket: Arc<UdpSocket>,
    pub local_addr: SocketAddr,
    pub is_primary_v4: bool,
}

/// 使用纯 Rust `str0m-rust-crypto` 加密提供者构造启用了 250ms ICE RTT 统计的 `str0m::Rtc` 实例。
pub fn new_str0m_rtc(now: Instant) -> Rtc {
    let crypto = Arc::new(str0m::crypto::from_feature_flags());
    RtcConfig::new()
        .set_crypto_provider(crypto)
        .set_sctp_max_buffered_amount(WEBRTC_SCTP_MAX_BUFFERED_BYTES)
        .set_stats_interval(Some(WEBRTC_PEER_STATS_INTERVAL))
        .build(now)
}

/// 构造有序可靠 DataChannel 配置（供 `nndesk-ctrl` 与 `nndesk-bulk` 使用）。
pub fn ordered_reliable_channel_config(label: &str) -> ChannelConfig {
    ChannelConfig {
        label: label.to_owned(),
        ordered: true,
        reliability: Reliability::Reliable,
        negotiated: None,
        protocol: String::new(),
    }
}

/// 构造 `nndesk-media` 专用的 RFC 3758 PR-SCTP 无序零重传配置（`ordered = false, maxRetransmits = 0`），
/// 彻底消除无线弱网下 SCTP 丢包重传造成的跨帧队头阻塞（Head-of-Line Blocking）。
pub fn media_pr_sctp_channel_config() -> ChannelConfig {
    ChannelConfig {
        label: WEBRTC_DC_MEDIA.to_owned(),
        ordered: false,
        reliability: Reliability::MaxRetransmits { retransmits: 0 },
        negotiated: None,
        protocol: String::new(),
    }
}

/// 在 Offer 端（如端到端联调测试中的模拟浏览器 `Rtc`）一键挂载三条契约冻结的 NNDesk DataChannel：
/// 返回 `(ctrl_id, media_id, bulk_id)`。
pub fn add_standard_offer_channels(
    sdp_api: &mut str0m::change::SdpApi<'_>,
) -> (ChannelId, ChannelId, ChannelId) {
    let ctrl = sdp_api.add_channel_with_config(ordered_reliable_channel_config(WEBRTC_DC_CTRL));
    let media = sdp_api.add_channel_with_config(media_pr_sctp_channel_config());
    let bulk = sdp_api.add_channel_with_config(ordered_reliable_channel_config(WEBRTC_DC_BULK));
    (ctrl, media, bulk)
}

/// 绑定被控端 ICE UDP 候选套接字并注入 `str0m::Rtc`：
/// 1. 优先按物理网卡在前、虚拟网卡在后的顺序绑定本机私网 IPv4（同局域网 `<2ms` P2P）；
/// 2. 优先绑定物理网卡的原生公网 IPv6，并保留宿主网桥地址以支持 Hyper-V 等桥接环境。
/// 3. 绑定 `127.0.0.1:0` 环回套接字（同机浏览器联调）；
/// 4. 在主物理 IPv4 存活套接字上**原位零重绑**执行快速 STUN 探测并注入 `srflx` 候选。
pub async fn bind_host_ice_sockets(
    rtc: &mut Rtc,
    enable_stun: bool,
) -> Result<(Vec<BoundIceSocket>, Option<SocketAddr>), AppError> {
    let mut bound = Vec::new();
    let mut primary_v4_idx: Option<usize> = None;

    for ip in local_routable_ipv4s() {
        if let Ok(sock) = bind_resilient_udp_socket(SocketAddr::new(IpAddr::V4(ip), 0)).await
            && let Ok(local_addr) = sock.local_addr()
            && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
        {
            rtc.add_local_candidate(cand);
            let is_primary = primary_v4_idx.is_none();
            if is_primary {
                primary_v4_idx = Some(bound.len());
            }
            bound.push(BoundIceSocket {
                socket: Arc::new(sock),
                local_addr,
                is_primary_v4: is_primary,
            });
        }
    }

    for ip6 in local_global_ipv6s() {
        if let Ok(sock) = bind_resilient_udp_socket(SocketAddr::new(IpAddr::V6(ip6), 0)).await
            && let Ok(local_addr) = sock.local_addr()
            && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
        {
            rtc.add_local_candidate(cand);
            bound.push(BoundIceSocket {
                socket: Arc::new(sock),
                local_addr,
                is_primary_v4: false,
            });
        }
    }

    if let Ok(sock) =
        bind_resilient_udp_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await
        && let Ok(local_addr) = sock.local_addr()
        && let Ok(cand) = Candidate::host(local_addr, Protocol::Udp)
    {
        rtc.add_local_candidate(cand);
        bound.push(BoundIceSocket {
            socket: Arc::new(sock),
            local_addr,
            is_primary_v4: false,
        });
    }

    if bound.is_empty() {
        return Err(AppError::Transport(
            "WebRTC 被控端无法绑定任何本地 UDP ICE 套接字".to_owned(),
        ));
    }

    let mut srflx_addr = None;
    if enable_stun && let Some(idx) = primary_v4_idx {
        let base_addr = bound[idx].local_addr;
        if let Some(ext_addr) = probe_fast_srflx_on_socket(&bound[idx].socket).await
            && let Ok(srflx) = Candidate::server_reflexive(ext_addr, base_addr, Protocol::Udp)
        {
            debug!(%ext_addr, %base_addr, "WebRTC 被控端同端口原位收集到 STUN srflx 候选");
            rtc.add_local_candidate(srflx);
            srflx_addr = Some(ext_addr);
        }
    }

    Ok((bound, srflx_addr))
}

/// 在已绑定的物理网卡 IPv4 `UdpSocket` 上国内优先、海外回退地探测首包 STUN `srflx` 公网映射（零 `drop` 再 `bind` 竞态）。
async fn probe_fast_srflx_on_socket(socket: &UdpSocket) -> Option<SocketAddr> {
    probe_fast_srflx_routes(
        socket,
        &DEFAULT_DOMESTIC_STUN_SERVERS,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
        FAST_SRFLX_TOTAL_BUDGET,
    )
    .await
}

/// 同端口两阶段快速收集首个合法公网 `srflx` 地址：
/// 国内首轮命中即刻返回（不引入海外延迟）；未命中时在同一套接字上向海外池回退并跳过已查询 IP。
async fn probe_fast_srflx_routes(
    socket: &UdpSocket,
    domestic: &[&str],
    overseas: &[&str],
    total_budget: Duration,
) -> Option<SocketAddr> {
    let overall_deadline = tokio::time::Instant::now() + total_budget;
    let (primary_addr, queried_ips) =
        probe_fast_srflx_round(socket, domestic, &[], overall_deadline).await;
    if primary_addr.is_some()
        || overseas.is_empty()
        || tokio::time::Instant::now() >= overall_deadline
    {
        return primary_addr;
    }
    probe_fast_srflx_round(socket, overseas, &queried_ips, overall_deadline)
        .await
        .0
}

/// 执行单轮快速 STUN `srflx` 探测，校验回包来源地址与公网直连属性，并返回本轮已发包 IP 供下轮去重。
async fn probe_fast_srflx_round(
    socket: &UdpSocket,
    servers: &[&str],
    skip_ips: &[IpAddr],
    overall_deadline: tokio::time::Instant,
) -> (Option<SocketAddr>, Vec<IpAddr>) {
    let mut dns_set = tokio::task::JoinSet::new();
    for &host in servers {
        let owned = host.to_owned();
        dns_set.spawn(async move {
            lookup_host(owned).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = (tokio::time::Instant::now() + FAST_SRFLX_DNS_BUDGET).min(overall_deadline);
    let mut sent_targets: Vec<(SocketAddr, [u8; 12])> = Vec::with_capacity(servers.len());
    let mut sent_ips: Vec<IpAddr> = Vec::with_capacity(servers.len());
    while !dns_set.is_empty() {
        let rem = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, dns_set.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if skip_ips.contains(&target.ip()) || sent_ips.contains(&target.ip()) {
                    continue;
                }
                sent_ips.push(target.ip());
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
                let req = build_stun_binding_request(tx_id);
                if matches!(
                    tokio::time::timeout_at(dns_deadline, socket.send_to(&req, target)).await,
                    Ok(Ok(_))
                ) {
                    sent_targets.push((target, tx_id));
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_set.abort_all();
    if sent_targets.is_empty() {
        return (None, sent_ips);
    }

    let recv_deadline =
        (tokio::time::Instant::now() + FAST_SRFLX_RECV_BUDGET).min(overall_deadline);
    let mut buf = [0u8; 256];
    while tokio::time::Instant::now() < recv_deadline {
        let rem = recv_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (len, source) = match tokio::time::timeout(rem, socket.recv_from(&mut buf)).await {
            Ok(Ok(packet)) => packet,
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => break,
        };
        for &(server_addr, ref tx_id) in &sent_targets {
            if server_addr != source {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(&buf[..len], tx_id)
                && !is_unusable_direct_ip(mapped.ip())
                && classify_ip_path_kind(mapped.ip()) == TransportPathKind::DirectWan
            {
                return (Some(mapped), sent_ips);
            }
        }
    }
    (None, sent_ips)
}

#[cfg(test)]
mod tests;
