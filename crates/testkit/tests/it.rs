//! `nndesk-testkit` 集成测试入口：验证 `CountingAllocator`、`VirtualClock` 与 `SimPeerPair`。
//!
//! @author kongweiguang

use std::{alloc::System, time::Duration};

use nndesk_proto::{ControlMessage, VideoFrameHeader};
use nndesk_testkit::{
    CountingAllocator, SimLinkProfile, SimPeerPair, VirtualClock, fixtures, measure_allocs,
};

#[global_allocator]
static TEST_ALLOC: CountingAllocator<System> = CountingAllocator::new(System);

static ALLOC_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn counting_allocator_verifies_zero_alloc_video_header_encode_decode() {
    let _serial = ALLOC_SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let header = fixtures::sample_video_header(0, 42, true, 12_345);
    let mut buf = [0u8; nndesk_proto::VIDEO_FRAME_HEADER_SIZE];
    // 预热后稳态编码与解码必须严格 0 次堆分配。
    let (decoded, metrics) = measure_allocs(|| {
        let _ = header.encode_into(&mut buf);
        VideoFrameHeader::decode(&buf)
    });
    assert!(
        metrics.is_zero_alloc(),
        "expected zero allocs, got {metrics:?}"
    );
    assert_eq!(decoded, Ok(header));
}

#[test]
fn virtual_clock_and_sim_peer_pair_deliver_deterministically() {
    let _serial = ALLOC_SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let clock = VirtualClock::new();
    let pair = SimPeerPair::new(clock.clone(), SimLinkProfile::constrained_relay_2_6mbps());

    pair.client
        .send_control(ControlMessage::Ping {
            seq: 7,
            client_ts_us: clock.now_us(),
        })
        .expect("control send");
    // 尚未超过单向基础延迟 45ms，不能提前到达
    pair.step(Duration::from_millis(10));
    assert!(pair.host.recv_control().is_none());

    pair.step(Duration::from_millis(80));
    assert_eq!(
        pair.host.recv_control(),
        Some(ControlMessage::Ping {
            seq: 7,
            client_ts_us: 0
        })
    );
}

#[test]
fn sim_peer_loss_and_disconnect_behave_deterministically() {
    let _serial = ALLOC_SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let clock = VirtualClock::new();
    let pair = SimPeerPair::new(clock, SimLinkProfile::lossy_reorder_mobile());
    for seq in 0..200u32 {
        pair.client
            .send_datagram(fixtures::sample_mouse_move(seq, 0, 100, 200), 11)
            .expect("datagram send");
    }
    pair.step(Duration::from_millis(500));
    let stats = pair.client.outbound_stats();
    assert_eq!(stats.sent, 200);
    assert!(stats.dropped_loss > 0, "expected deterministic packet loss");
    assert!(stats.reordered > 0, "expected deterministic reordering");

    pair.disconnect();
    assert!(
        pair.client
            .send_control(ControlMessage::RestoreDisplays)
            .is_err()
    );
    pair.reconnect();
    assert!(
        pair.client
            .send_control(ControlMessage::RestoreDisplays)
            .is_ok()
    );
}
