//! 线缆协议黄金字节向量测试（锁死 `VideoFrameHeader` 28B、`NNDeskEpoch1` 28B、
//! `DatagramPacket` 全部 7 种标签与 `ControlMessage` `postcard` 判别子序号）。
//!
//! 任何枚举变体顺序漂移、字段重排或字节序修改都会立刻触发红灯，
//! 保护现网 `nndesk/1` 全端（Desktop / Mobile / Web / Server）100% 互通。
//!
//! @author kongweiguang

use std::num::NonZeroU16;

use nndesk_proto::{
    AccessMode, AuthMethod, ControlMessage, DatagramPacket, FrameFlags,
    MAX_CONTROL_MESSAGE_DISCRIMINANT, PrivacyScreenMode, RemotePowerAction,
    SessionTakeoverConflict, VIDEO_DELIVERY_FEEDBACK_WIRE_LEN, VIDEO_FRAME_HEADER_SIZE,
    VideoFrameHeader, WireVideoCodec, decode_control_frame, decode_video_epoch_prefix,
    encode_control_frame, encode_epoch_prefix, video_epoch_prefix,
};

/// 锁死 `VideoFrameHeader` 28 字节大端黄金布局。
#[test]
fn golden_video_frame_header_28b() {
    let header = VideoFrameHeader::new(
        0x0102_0304_0506_0708,
        0x1112_1314_1516_1718,
        0x0002,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::HDR10)
            .with(FrameFlags::CHROMA_444)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        0x0001_2345,
    )
    .with_encode_time_us(0x0000_0ABC);

    let encoded = header.to_bytes().expect("encode header");
    let expected: [u8; VIDEO_FRAME_HEADER_SIZE] = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // frame_seq
        0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // capture_timestamp_us
        0x00, 0x02, // display_id
        0x02, // codec = HEVC
        0x0F, // flags = KEY|HDR10|444|EOAU
        0x00, 0x01, 0x23, 0x45, // payload_len
        0x00, 0x00, 0x0A, 0xBC, // encode_time_us
    ];
    assert_eq!(encoded, expected);
    assert_eq!(VideoFrameHeader::decode(&expected).expect("decode"), header);

    // 非法保留位与无损静帧+关键帧组合必须拒绝
    let mut bad = expected;
    bad[19] = 0x80;
    assert!(VideoFrameHeader::decode(&bad).is_err());
    bad[19] = FrameFlags::KEY_FRAME | FrameFlags::LOSSLESS_STILL;
    assert!(VideoFrameHeader::decode(&bad).is_err());
}

/// 锁死 `NNDeskEpoch1` 28 字节路由代次前导黄金布局及与业务帧头互斥性。
#[test]
fn golden_nndesk_epoch1_prefix_28b() {
    let mut expected = [0xFFu8; VIDEO_FRAME_HEADER_SIZE];
    expected[..14].copy_from_slice(b"NNDeskEpoch1\x01\x02");

    let prefix = video_epoch_prefix(NonZeroU16::new(258).expect("nonzero"));
    assert_eq!(prefix, expected);
    assert_eq!(encode_epoch_prefix(257), expected);
    assert_eq!(decode_video_epoch_prefix(&expected), Some(258));
    assert!(VideoFrameHeader::decode(&expected).is_err());

    // 边界代次 1 与 u16::MAX (65535)
    let mut e_max = [0xFFu8; VIDEO_FRAME_HEADER_SIZE];
    e_max[..14].copy_from_slice(b"NNDeskEpoch1\xFF\xFF");
    assert_eq!(encode_epoch_prefix(u64::from(u16::MAX) - 1), e_max);
    assert_eq!(decode_video_epoch_prefix(&e_max), Some(u16::MAX));
    // u16::MAX 之后必须非零回绕至 1，绝不产出 0
    let mut e_wrap = [0xFFu8; VIDEO_FRAME_HEADER_SIZE];
    e_wrap[..14].copy_from_slice(b"NNDeskEpoch1\x00\x01");
    assert_eq!(encode_epoch_prefix(u64::from(u16::MAX)), e_wrap);
    assert_eq!(decode_video_epoch_prefix(&e_wrap), Some(1));
}

/// 锁死全部 7 类 `DatagramPacket` 紧凑大端标签与字节布局。
#[test]
fn golden_datagram_packet_vectors() {
    let cases: Vec<(DatagramPacket, Vec<u8>)> = vec![
        (
            DatagramPacket::MouseMove {
                seq: 0x0102_0304,
                display_id: 0x0001,
                x_norm: 0x4000,
                y_norm: 0x8000,
            },
            vec![
                0x01, 0x01, 0x02, 0x03, 0x04, 0x00, 0x01, 0x40, 0x00, 0x80, 0x00,
            ],
        ),
        (
            DatagramPacket::MouseRelative {
                seq: 9,
                dx: -12,
                dy: 34,
            },
            vec![0x02, 0x00, 0x00, 0x00, 0x09, 0xFF, 0xF4, 0x00, 0x22],
        ),
        (
            DatagramPacket::OpusAudio {
                seq: 1,
                timestamp_us: 2,
                channels: 2,
                frame_ms: 10,
                payload: vec![0xDE, 0xAD],
            },
            vec![
                0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
                0x0A, 0x00, 0x02, 0xDE, 0xAD,
            ],
        ),
        (
            DatagramPacket::TelemetryPing {
                seq: 5,
                client_ts_us: 0x0100,
            },
            vec![
                0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x01, 0x00,
            ],
        ),
        (
            DatagramPacket::TelemetryPong {
                seq: 5,
                client_ts_us: 1,
                host_rx_us: 2,
                host_encode_us: 300,
            },
            vec![
                0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01,
                0x2C,
            ],
        ),
        (
            DatagramPacket::MicAudio {
                seq: 3,
                timestamp_us: 4,
                channels: 1,
                frame_ms: 20,
                payload: vec![0xBE],
            },
            vec![
                0x06, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x01,
                0x14, 0x00, 0x01, 0xBE,
            ],
        ),
        (
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch: 7,
                display_id: 2,
                latest_frame_seq: 11,
                received_wire_bytes: 2048,
                receiver_elapsed_us: 50_000,
            },
            vec![
                0x07, 0x00, 0x07, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0B, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC3,
                0x50,
            ],
        ),
    ];

    for (pkt, expected) in cases {
        let wire = pkt.to_bytes().expect("encode datagram");
        assert_eq!(wire, expected, "wire mismatch for {pkt:?}");
        assert_eq!(DatagramPacket::decode(&wire).expect("decode datagram"), pkt);
    }

    // VideoDeliveryFeedback 长度严格 29 字节且拒绝 route_epoch == 0
    let mut bad_fb = [0u8; VIDEO_DELIVERY_FEEDBACK_WIRE_LEN];
    bad_fb[0] = 0x07;
    assert!(DatagramPacket::decode(&bad_fb).is_err());
}

/// 读取 `postcard` 控制帧 4B 长度头后的首字节 LEB128 判别子，锁死既有枚举变体序号绝不漂移。
fn control_discriminant(msg: &ControlMessage) -> u32 {
    let framed = encode_control_frame(msg).expect("encode control");
    let mut out = 0u32;
    for (i, &b) in framed[4..].iter().take(5).enumerate() {
        out |= u32::from(b & 0x7F) << (7 * i);
        if (b & 0x80) == 0 {
            return out;
        }
    }
    panic!("invalid varint discriminant");
}

/// 锁死 `ControlMessage` 关键变体与末尾最新变体的 `postcard` 判别子序号。
#[test]
fn golden_control_message_postcard_discriminants() {
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 78);

    let anchored: &[(u32, ControlMessage)] = &[
        (
            1,
            ControlMessage::AuthChallenge {
                nonce: [0xAB; 32],
                methods: vec![AuthMethod::TemporaryPin],
            },
        ),
        (
            3,
            ControlMessage::AuthResult {
                accepted: true,
                reason: None,
                granted_mode: AccessMode::FullControl,
            },
        ),
        (8, ControlMessage::SwitchDisplay { display_id: 1 }),
        (12, ControlMessage::RestoreDisplays),
        (18, ControlMessage::PrivacyScreen { enabled: true }),
        (
            20,
            ControlMessage::PowerAction(RemotePowerAction::LockScreen),
        ),
        (
            22,
            ControlMessage::Ping {
                seq: 9,
                client_ts_us: 123,
            },
        ),
        (
            27,
            ControlMessage::SetPrivacyMode {
                mode: PrivacyScreenMode::Off,
            },
        ),
        (36, ControlMessage::SetForceRelay { enabled: false }),
        (51, ControlMessage::ListAppsCatalogV2),
        (
            53,
            ControlMessage::WebRtcSignal {
                kind: nndesk_proto::WebRtcSignalKind::Offer,
                payload: "v=0".to_owned(),
                mid: None,
                mline_index: None,
            },
        ),
        (68, ControlMessage::ListStandaloneApps { request_id: 1 }),
        (
            76,
            ControlMessage::SessionTakeoverRequest {
                force_replace_desktop: true,
            },
        ),
        (
            77,
            ControlMessage::SessionTakeoverConflict(SessionTakeoverConflict {
                holder_name: "phone".to_owned(),
                takeover_allowed: true,
                reason: "busy".to_owned(),
            }),
        ),
        (
            78,
            ControlMessage::SessionTakenOver {
                by_client_name: "laptop".to_owned(),
                reason: "takeover".to_owned(),
            },
        ),
    ];

    for (expected_tag, msg) in anchored {
        let actual_tag = control_discriminant(msg);
        assert_eq!(
            actual_tag, *expected_tag,
            "discriminant shifted for {msg:?}"
        );
        let framed = encode_control_frame(msg).expect("encode");
        assert_eq!(decode_control_frame(&framed).expect("decode"), *msg);
    }
}
