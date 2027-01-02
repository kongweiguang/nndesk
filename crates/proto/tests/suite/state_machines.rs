//! `nndesk-proto` 核心状态机、票据编解码、流式哈希与预审计安全回归测试。
//!
//! @author kongweiguang

use nndesk_proto::{
    ConnectTarget, DisplayRecoverySlot, FrameGateAction, FrameGateInput, FrameRecoveryGate,
    StreamingBlake3, VideoEpochGate, WebRtcChannelKind, WebRtcChunkHeader, WebRtcReassembler,
    WireSeqObservation, blake3_hash, format_connect_uri, parse_connect_uri,
};

#[test]
fn b08_webrtc_out_of_order_p_frame_and_restart_across_three_platforms() {
    let mut gate = FrameRecoveryGate::new();
    // 场景 1：主屏收到 IDR 100，随后 101 正常到达，再迟到 99 不得回退基线
    assert!(
        gate.evaluate(0, FrameGateInput::video(100, true))
            .is_accepted()
    );
    assert!(
        gate.evaluate(0, FrameGateInput::video(101, false))
            .is_accepted()
    );
    assert_eq!(
        gate.evaluate(0, FrameGateInput::video(99, false)),
        FrameGateAction::Drop {
            observation: WireSeqObservation::OutOfOrder
        }
    );
    assert_eq!(gate.last_seq(0), Some(101));

    // 场景 2：副屏独立序号从 1 开始，绝不干扰主屏
    assert!(
        gate.evaluate(1, FrameGateInput::video(1, true))
            .is_accepted()
    );
    assert!(
        gate.evaluate(0, FrameGateInput::video(102, false))
            .is_accepted()
    );

    // 场景 3：副屏发生分片重组丢包后锁定等待 IDR，普通 P 帧与无损静帧均被拦截
    assert!(gate.on_reassembly_drop(1, 1));
    assert!(!gate.on_reassembly_drop(1, 1)); // 不重复触发 IDR 风暴
    assert!(
        !gate
            .evaluate(1, FrameGateInput::video(2, false))
            .is_accepted()
    );
    assert!(
        !gate
            .evaluate(1, FrameGateInput::lossless_still(3))
            .is_accepted()
    );
    // 被控端编码泵重启回 1 的真 IDR 必须重锚解锁
    assert!(
        gate.evaluate(1, FrameGateInput::video(1, true))
            .is_accepted()
    );
    assert!(
        gate.evaluate(1, FrameGateInput::video(2, false))
            .is_accepted()
    );
}

#[test]
fn single_display_recovery_slot_handles_leading_p_frame_gracefully() {
    let mut slot = DisplayRecoverySlot::new();
    assert_eq!(
        slot.evaluate(FrameGateInput::video(5, false)),
        FrameGateAction::DropAndRequestIdr { missing: 0 }
    );
    assert!(slot.is_awaiting_idr());
    assert!(slot.evaluate(FrameGateInput::video(6, true)).is_accepted());
    assert!(!slot.is_awaiting_idr());
}

#[test]
fn video_epoch_gate_enforces_nonzero_half_ring_order() {
    let mut gate = VideoEpochGate::new();
    assert_eq!(gate.current_wire_epoch(), 1);
    assert!(gate.observe_wire_epoch(2).did_advance());
    assert!(gate.observe_wire_epoch(2).is_accepted());
    assert!(!gate.observe_wire_epoch(1).is_accepted());
    assert!(!gate.observe_wire_epoch(0).is_accepted());
}

#[test]
fn ticket_uri_and_streaming_blake3_roundtrip() {
    let hex = "01".repeat(32);
    let parsed =
        parse_connect_uri(&format!("nndesk://connect/{hex}?source=test")).expect("parse uri");
    assert!(matches!(parsed, ConnectTarget::Endpoint(_)));
    let formatted = format_connect_uri(&parsed).expect("format uri");
    assert_eq!(formatted, format!("nndesk://connect/{hex}"));

    let mut hasher = StreamingBlake3::new();
    hasher.update(b"hello ");
    hasher.update(b"nndesk");
    assert_eq!(hasher.finalize(), blake3_hash(b"hello nndesk"));
    assert!(hasher.matches(&blake3_hash(b"hello nndesk")));
}

/// 回归预审计 #17：多片 WebRTC 消息携带空载荷分片必须被拒绝，防止绕过 `pending_bytes` 放大槽位内存。
#[test]
fn webrtc_reassembler_rejects_empty_chunk_in_multipart_message() {
    let mut r = WebRtcReassembler::default();
    let header = WebRtcChunkHeader {
        kind: WebRtcChannelKind::Video,
        message_id: 42,
        index: 0,
        total: 100,
    };
    let empty_multipart = header.encode();
    assert!(r.push(&empty_multipart).is_err());
    assert_eq!(r.pending_messages(), 0);
    assert_eq!(r.pending_bytes(), 0);
}
