//! 集成测试共享帧/回调/环回连接构造夹具（消除跨测试文件重复样板）。
//!
//! @author kongweiguang

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    EndpointConfig, IdrNeededCallback, IrohPeerTransport, IrohTransportEndpoint, QueuedVideoFrame,
    RelayPolicy, VideoQueueConfig, bind_resilient_udp_socket,
    oob_quic_sidecar::{EphemeralSidecarIdentity, generate_ephemeral_sidecar_identity},
};
use tokio::net::UdpSocket;

/// 绑定本地环回客户端 UDP 测试套接字（供 NAT/打洞回归测试复用）。
pub async fn loopback_udp_socket() -> UdpSocket {
    bind_resilient_udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .expect("bind loopback udp socket")
}

/// 生成一对临时 sidecar QUIC 证书指纹身份（供 NAT/打洞回归测试复用）。
pub fn sidecar_identity_pair() -> (EphemeralSidecarIdentity, EphemeralSidecarIdentity) {
    (
        generate_ephemeral_sidecar_identity().expect("generate left sidecar id"),
        generate_ephemeral_sidecar_identity().expect("generate right sidecar id"),
    )
}

/// 构造测试用 `VideoFrameHeader`（统一帧头工厂，避免各测试文件重复手写位标志）。
pub fn make_video_header(
    seq: u64,
    display_id: u16,
    codec: WireVideoCodec,
    flags: u8,
    ts_step_us: u64,
    payload_len: usize,
) -> VideoFrameHeader {
    let mut f = FrameFlags::empty();
    if (flags & FrameFlags::KEY_FRAME) != 0 {
        f = f.with(FrameFlags::KEY_FRAME);
    }
    if (flags & FrameFlags::END_OF_ACCESS_UNIT) != 0 {
        f = f.with(FrameFlags::END_OF_ACCESS_UNIT);
    }
    if (flags & FrameFlags::LOSSLESS_STILL) != 0 {
        f = f.with(FrameFlags::LOSSLESS_STILL);
    }
    VideoFrameHeader::new(
        seq,
        seq.saturating_mul(ts_step_us),
        display_id,
        codec,
        f,
        payload_len as u32,
    )
}

/// 构造测试用 `QueuedVideoFrame`。
pub fn make_queued_frame(
    seq: u64,
    display_id: u16,
    codec: WireVideoCodec,
    flags: u8,
    payload_len: usize,
    fill: u8,
    enqueued_at: Instant,
) -> QueuedVideoFrame {
    QueuedVideoFrame {
        header: make_video_header(seq, display_id, codec, flags, 16_666, payload_len),
        payload: Bytes::from(vec![fill; payload_len]),
        enqueued_at,
    }
}

/// 构造带原子计数器的 `IdrNeededCallback`。
pub fn counting_idr_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::AcqRel);
    });
    (callback, count)
}

/// 绑定一对纯本地环回 `IrohPeerTransport`（`RelayPolicy::Disabled`，零外网依赖）。
pub async fn bind_loopback_peer_pair() -> (Arc<IrohPeerTransport>, Arc<IrohPeerTransport>) {
    let bind_cfg = || EndpointConfig {
        relay_policy: RelayPolicy::Disabled,
        video_queue: VideoQueueConfig::default(),
        ..Default::default()
    };
    let host = IrohTransportEndpoint::bind(bind_cfg())
        .await
        .expect("bind host endpoint");
    let client = IrohTransportEndpoint::bind(bind_cfg())
        .await
        .expect("bind client endpoint");
    let host_addr = host.local_peer_address().expect("host addr");
    let accept_task = tokio::spawn(async move { host.accept_peer().await.expect("accept peer") });
    let client_peer = Arc::new(
        client
            .connect_peer(host_addr, Instant::now() + Duration::from_secs(5))
            .await
            .expect("connect peer"),
    );
    let host_peer = Arc::new(accept_task.await.expect("join accept task"));
    (client_peer, host_peer)
}
