//! `nndesk-testkit` 集成测试与零分配证明入口（`harness = false` 单线程运行，杜绝并行线程污染全局分配器计数）。
//!
//! @author kongweiguang

use std::{alloc::System, time::Duration};

use nndesk_proto::{
    ControlMessage, DatagramPacket, DisplayRecoverySlot, FrameGateInput, StreamingBlake3,
    VideoEpochGate, VideoFrameHeader, encode_epoch_prefix,
};
use nndesk_testkit::{
    CountingAllocator, FakeCapturer, FakeDecoder, FakeEncoder, FakeInputInjector,
    FakeVirtualDisplay, SimLinkProfile, SimPeerPair, VirtualClock, fixtures, measure_allocs,
};

#[global_allocator]
static TEST_ALLOC: CountingAllocator<System> = CountingAllocator::new(System);

/// 单线程按序执行全部零分配证明与确定性仿真测试，确保 `CountingAllocator` 绝无跨线程噪声。
fn main() {
    counting_allocator_verifies_zero_alloc_video_header_encode_decode();
    counting_allocator_verifies_zero_alloc_datagram_epoch_recovery_and_digest();
    virtual_clock_and_sim_peer_pair_deliver_deterministically();
    sim_peer_loss_and_disconnect_behave_deterministically();
    shared_fake_builders_cover_capture_codec_input_and_vdd();
    println!("nndesk-testkit it: 5 passed; 0 failed");
}

fn counting_allocator_verifies_zero_alloc_video_header_encode_decode() {
    let header = fixtures::sample_video_header(0, 42, true, 12_345);
    let mut buf = [0u8; nndesk_proto::VIDEO_FRAME_HEADER_SIZE];
    let (decoded, metrics) = measure_allocs(|| {
        let _ = header.encode_into(&mut buf);
        VideoFrameHeader::decode(&buf)
    });
    assert!(
        metrics.is_zero_alloc(),
        "expected zero allocs for VideoFrameHeader, got {metrics:?}"
    );
    assert_eq!(decoded, Ok(header));
}

fn counting_allocator_verifies_zero_alloc_datagram_epoch_recovery_and_digest() {
    let mut scratch = Vec::with_capacity(64);
    let packets = [
        DatagramPacket::MouseMove {
            seq: 1,
            display_id: 0,
            x_norm: 32_768,
            y_norm: 16_384,
        },
        DatagramPacket::MouseRelative {
            seq: 2,
            dx: -4,
            dy: 8,
        },
        DatagramPacket::TelemetryPing {
            seq: 3,
            client_ts_us: 999_000,
        },
        DatagramPacket::VideoDeliveryFeedback {
            route_epoch: 5,
            display_id: 0,
            latest_frame_seq: 100,
            received_wire_bytes: 512_000,
            receiver_elapsed_us: 33_000,
        },
    ];
    let (_, dg_metrics) = measure_allocs(|| {
        for pkt in &packets {
            let _ = pkt.encode_into(&mut scratch);
            let _ = DatagramPacket::decode(&scratch);
        }
    });
    assert!(
        dg_metrics.is_zero_alloc(),
        "expected zero allocs for DatagramPacket steady-state path, got {dg_metrics:?}"
    );

    let mut epoch_gate = VideoEpochGate::new();
    let (_, epoch_metrics) = measure_allocs(|| {
        let prefix = encode_epoch_prefix(2);
        let _ = epoch_gate.try_consume_prefix(&prefix);
        epoch_gate.observe_wire_epoch(4)
    });
    assert!(
        epoch_metrics.is_zero_alloc(),
        "expected zero allocs for VideoEpochGate, got {epoch_metrics:?}"
    );

    let mut slot = DisplayRecoverySlot::new();
    let (_, recovery_metrics) = measure_allocs(|| {
        let _ = slot.evaluate(FrameGateInput::video(1, true));
        let _ = slot.evaluate(FrameGateInput::video(2, false));
        let _ = slot.evaluate(FrameGateInput::video(1, false));
        let _ = slot.evaluate(FrameGateInput::video(5, false));
        slot.evaluate(FrameGateInput::video(6, true))
    });
    assert!(
        recovery_metrics.is_zero_alloc(),
        "expected zero allocs for DisplayRecoverySlot, got {recovery_metrics:?}"
    );

    let mut hasher = StreamingBlake3::new();
    let chunk = [0x5Au8; 256];
    let (digest, hash_metrics) = measure_allocs(|| {
        hasher.update(&chunk);
        hasher.update(&chunk);
        let d = hasher.finalize();
        hasher.reset();
        d
    });
    assert!(
        hash_metrics.is_zero_alloc(),
        "expected zero allocs for StreamingBlake3, got {hash_metrics:?}"
    );
    assert_ne!(digest, [0u8; 32]);
}

fn virtual_clock_and_sim_peer_pair_deliver_deterministically() {
    let clock = VirtualClock::new();
    let pair = SimPeerPair::new(clock.clone(), SimLinkProfile::constrained_relay_2_6mbps());

    pair.client
        .send_control(ControlMessage::Ping {
            seq: 7,
            client_ts_us: clock.now_us(),
        })
        .expect("control send");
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

fn sim_peer_loss_and_disconnect_behave_deterministically() {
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

fn shared_fake_builders_cover_capture_codec_input_and_vdd() {
    let mut cap = FakeCapturer::new(1, 1920, 1080).push_frame(vec![0u8; 4]);
    let mut enc = FakeEncoder::default();
    let mut dec = FakeDecoder::new().with_fail_non_keyframe(true);
    let mut input = FakeInputInjector::new();
    let mut vdd = FakeVirtualDisplay::new();

    assert!(cap.next_frame().expect("frame").is_some());
    cap.switch_display(2);
    assert_eq!(cap.switch_history, vec![2]);

    let (is_idr, pkt) = enc.encode();
    assert!(is_idr);
    assert!(dec.decode(&pkt, is_idr).is_ok());
    let (is_idr2, pkt2) = enc.encode();
    assert!(!is_idr2);
    assert!(dec.decode(&pkt2, is_idr2).is_err());

    input.inject_mouse_abs(0, 100, 200);
    input.inject_mouse_rel(5, -3);
    input.release_all();
    assert_eq!(input.mouse_moves.len(), 1);
    assert_eq!(input.relative_moves.len(), 1);
    assert_eq!(input.released_all_count, 1);

    let d1 = vdd.attach(2560, 1440, 120);
    assert_eq!(vdd.attached.len(), 1);
    assert!(vdd.detach(d1.id));
    assert_eq!(vdd.attached.len(), 0);
}
