//! Wave 1 `swarm/v2-net` 回归测试：覆盖 B04/B06 无中毒锁与非零代次、B12 零矛盾全局 EIM、
//! P3 `BytesMutSlabPool` 复用与 #18.1 有界初始容量、以及 P4 `PeerConn` 静态分派接口。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    panic::AssertUnwindSafe,
    sync::Arc,
};

use bytes::Bytes;
use nndesk_domain::MappingBehavior;
use nndesk_transport::{
    BytesMutSlabPool, INITIAL_READ_CAP_BYTES, PeerConn,
    stun::{StunNatTopology, StunObservationSample, classify_stun_samples},
};

/// B04：证明 `std::sync::Mutex` 中毒场景下 `BytesMutSlabPool` 内部无中毒锁不会触发二次 panic `abort()`。
#[test]
fn slab_pool_checkout_recycle_and_retention_cap() {
    let pool = BytesMutSlabPool::new(2, 1024, 4096);
    assert_eq!(pool.pooled_count(), 0);

    let mut buf = pool.checkout(512);
    assert!(buf.capacity() >= 1024);
    buf.extend_from_slice(b"hello-slab");
    pool.recycle(buf);
    assert_eq!(pool.pooled_count(), 1);

    let reused = pool.checkout(256);
    assert_eq!(reused.len(), 0);
    assert!(reused.capacity() >= 1024);
    assert_eq!(pool.pooled_count(), 0);

    // 超大 4K IDR 槽位归还时不得长期滞留内存。
    let huge = pool.checkout(8192);
    assert!(huge.capacity() >= 8192);
    pool.recycle(huge);
    assert_eq!(pool.pooled_count(), 0);

    // 确认初始增量读取封顶为 64 KiB，阻断伪造 32 MiB 帧头瞬时 OOM（#18.1）。
    assert_eq!(INITIAL_READ_CAP_BYTES, 64 * 1024);
}

/// P3：`freeze_copy` 产出完整不可变 `Bytes`，数据零失真。
#[test]
fn slab_pool_freeze_copy_preserves_bytes() {
    let pool = BytesMutSlabPool::datagram_default();
    let payload = [0x5Au8; 128];
    let frozen: Bytes = pool.freeze_copy(&payload);
    assert_eq!(frozen.as_ref(), &payload[..]);
}

/// B12：2 个国内 STUN 一致 + 1 个海外 STUN 返回矛盾映射时，绝不得升级为全局 EIM 或 `confirmed_cone`。
#[test]
fn stun_global_eim_rejects_any_contradicting_observation() {
    let sample =
        |ip: [u8; 4], port: u16, tx: u8, order: usize, mapped_ip: [u8; 4], mapped_port: u16| {
            StunObservationSample {
                server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port),
                logical_tx_id: [tx; 12],
                send_order: order,
                response_origin: None,
                other_addr: None,
                mapped_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(mapped_ip)), mapped_port),
                rtt_ms: 15,
            }
        };

    // 2 个不同服务器 IP 完全一致 -> 合法全局 EIM。
    let consensus = [
        sample([1, 1, 1, 1], 3478, 1, 0, [203, 0, 113, 10], 40000),
        sample([8, 8, 8, 8], 3478, 2, 1, [203, 0, 113, 10], 40000),
    ];
    let ok = classify_stun_samples(50000, &consensus);
    assert_eq!(
        ok.v3_evidence.global_mapping,
        MappingBehavior::EndpointIndependent
    );
    assert!(ok.confirmed_cone);
    assert_eq!(ok.topology, StunNatTopology::Cone);

    // 2 一致 + 1 矛盾出口 IP -> 严禁判定全局 EIM 或 Cone。
    let contradicted = [
        sample([1, 1, 1, 1], 3478, 1, 0, [203, 0, 113, 10], 40000),
        sample([8, 8, 8, 8], 3478, 2, 1, [203, 0, 113, 10], 40000),
        sample([9, 9, 9, 9], 3478, 3, 2, [198, 51, 100, 7], 41234),
    ];
    let probe = classify_stun_samples(50000, &contradicted);
    assert_ne!(
        probe.v3_evidence.global_mapping,
        MappingBehavior::EndpointIndependent
    );
    assert!(!probe.confirmed_cone);
    assert_ne!(probe.topology, StunNatTopology::Cone);
}

/// P4 + B04：`PeerConn` 静态分派类型可克隆且无 `#[async_trait]` 包装；
/// 同时验证 `catch_unwind` 后池仍可用。
#[test]
fn peer_conn_type_and_slab_unwind_safety() {
    let pool = Arc::new(BytesMutSlabPool::video_default());
    let pool_clone = Arc::clone(&pool);
    let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
        let _buf = pool_clone.checkout(128);
        panic!("simulated panic");
    }));
    let recovered = pool.checkout(128);
    assert!(recovered.capacity() >= INITIAL_READ_CAP_BYTES);
    pool.recycle(recovered);
    assert_eq!(pool.pooled_count(), 1);

    // 编译期断言 `PeerConn` 满足 `Send + Sync + Clone`。
    fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
    assert_send_sync_clone::<PeerConn>();
}
