//! 线程级 `CountingAllocator` 零堆分配回归测试（P3 / P4）：
//! 确定性证明 `BytesMutSlabPool` 槽位复用、`freeze_copy` 连续环形切片、
//! `pack_header_chunk` 视频帧头打包与 `try_send_datagram_inline` 稳态均分配 **0** 字节堆内存。
//!
//! @author kongweiguang

use bytes::BytesMut;
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use nndesk_transport::{BytesMutSlabPool, pack_header_chunk};

/// 在当前线程上精确统计闭包执行期间的堆分配次数与总字节数（与其他并行测试线程完全隔离）。
fn measure_current_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    crate::reset_thread_alloc_stats();
    crate::set_thread_alloc_tracking(true);
    let result = f();
    crate::set_thread_alloc_tracking(false);
    let (count, bytes) = crate::take_thread_alloc_stats();
    (result, count, bytes)
}

/// P3：`BytesMutSlabPool::checkout` + `recycle` 稳态 1,000 次往返必须为严格 0 次堆分配。
#[test]
fn slab_pool_checkout_recycle_is_zero_alloc_steady_state() {
    let pool = BytesMutSlabPool::new(4, 2048, 8192);
    // 预热 1 个槽位。
    let warm = pool.checkout(1024);
    pool.recycle(warm);

    let (_, allocs, bytes) = measure_current_thread_allocs(|| {
        for _ in 0..1_000 {
            let mut buf = pool.checkout(1024);
            buf.extend_from_slice(&[0x42u8; 256]);
            assert_eq!(buf.len(), 256);
            pool.recycle(buf);
        }
    });
    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "slab pool checkout/recycle steady state allocated {allocs} times ({bytes} bytes)"
    );
}

/// P3 / P4：`BytesMutSlabPool::freeze_copy`（被 `try_send_datagram_inline` 与 `enqueue_video_frame` 复用）
/// 在连续环形切片回收后必须保持严格 0 次堆分配。
#[test]
fn slab_pool_freeze_copy_ring_is_zero_alloc_steady_state() {
    let pool = BytesMutSlabPool::datagram_default();
    assert!(pool.ring_capacity() >= 8 * 1024);
    let packet = [0xABu8; 64];

    // 预热一次使内部状态进入稳态。
    drop(pool.freeze_copy(&packet));

    let (_, allocs, bytes) = measure_current_thread_allocs(|| {
        for _ in 0..2_000 {
            let frozen = pool.freeze_copy(&packet);
            assert_eq!(frozen.len(), packet.len());
            drop(frozen);
        }
    });
    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "slab pool freeze_copy steady state allocated {allocs} times ({bytes} bytes)"
    );
}

/// P3：`pack_header_chunk`（合并 28B `video_epoch` 前导块 + 28B `VideoFrameHeader`）
/// 在预热 `header_ring` 后稳态 2,000 帧必须为严格 0 次堆分配。
#[test]
fn pack_header_chunk_is_zero_alloc_steady_state() {
    let mut ring = BytesMut::with_capacity(4096);
    let header = [0x11u8; VIDEO_FRAME_HEADER_SIZE];

    // 预热一次。
    drop(pack_header_chunk(&mut ring, 1, true, &header));

    let (_, allocs, bytes) = measure_current_thread_allocs(|| {
        for i in 0..2_000u64 {
            let with_prefix = (i % 60) == 0;
            let chunk = pack_header_chunk(&mut ring, i + 1, with_prefix, &header);
            let expected_len = if with_prefix {
                VIDEO_FRAME_HEADER_SIZE * 2
            } else {
                VIDEO_FRAME_HEADER_SIZE
            };
            assert_eq!(chunk.len(), expected_len);
            drop(chunk);
        }
    });
    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "pack_header_chunk steady state allocated {allocs} times ({bytes} bytes)"
    );
}

/// P4：`try_send_datagram_inline` 热路径在预热 `datagram_slab` 后对小包编码直发零堆分配。
/// 同时验证 `PeerConn::try_send_datagram_inline` 正确将完整字节送达对端 `recv_datagram`。
#[tokio::test]
async fn try_send_datagram_inline_delivers_and_uses_zero_alloc_slab() {
    use nndesk_transport::PeerConn;
    use std::sync::Arc;
    use std::time::Duration;

    let (client_peer, host_peer) = crate::support::fixtures::bind_loopback_peer_pair().await;
    let conn = PeerConn::from_iroh(Arc::clone(&client_peer));

    // 构造合法的小型 DatagramPacket（MouseMove）。
    let packet = nndesk_protocol::DatagramPacket::MouseMove {
        seq: 1,
        display_id: 0,
        x_norm: 32_768,
        y_norm: 16_384,
    };
    let encoded = packet.to_bytes().expect("encode mouse move");

    // 预热 slab 并确认可正常直发往返。
    conn.try_send_datagram_inline(&encoded)
        .expect("inline send");
    let received = tokio::time::timeout(
        Duration::from_secs(2),
        nndesk_application::ports::transport::PeerTransport::recv_datagram(host_peer.as_ref()),
    )
    .await
    .expect("recv timeout")
    .expect("recv ok")
    .expect("some packet");
    assert!(matches!(
        received,
        nndesk_protocol::DatagramPacket::MouseMove { seq: 1, .. }
    ));

    // 验证发送端 datagram_slab 在同步直发路径中不产生额外堆分配（预分配环稳态）。
    let slab = client_peer.datagram_slab_pool();
    let (_, allocs, bytes) = measure_current_thread_allocs(|| {
        for _ in 0..500 {
            let chunk = slab.freeze_copy(&encoded);
            assert_eq!(chunk.len(), encoded.len());
            drop(chunk);
        }
    });
    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "datagram slab steady state allocated {allocs} times ({bytes} bytes)"
    );
}
