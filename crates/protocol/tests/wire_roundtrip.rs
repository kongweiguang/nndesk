//! 线缆协议编解码与坏包边界测试：覆盖 24 字节视频帧头、Datagram、控制消息与批量流。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, PortProtocol, StreamProfile, TransferId,
    VideoCodecKind,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload, CodecCapabilities,
    ControlMessage, CursorShapeUpdate, DatagramPacket, DisplayDescriptor, FileTransferFrame,
    FrameFlags, HandshakeHello, HostPlatformCapabilities, IdrReason, KeyState,
    MAX_CONTROL_FRAME_BYTES, MAX_VIDEO_PAYLOAD_BYTES, ModifierFlags, MouseButton, NormalizedCoord,
    PROTOCOL_ALPN, PROTOCOL_VERSION, PortForwardFrame, ProtocolError, ReliableInputEvent,
    RemotePowerAction, RemoteTerminalFrame, StreamNegotiation, SystemControlKind,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec, bulk::compute_blake3,
    decode_bulk_frame, decode_control_frame, encode_bulk_frame, encode_control_frame,
    try_decode_control_frame,
};
use uuid::Uuid;

#[test]
fn video_frame_header_encodes_exact_24_bytes_and_rejects_corrupted_headers() {
    assert_eq!(PROTOCOL_ALPN, b"nndesk/1");
    assert_eq!(PROTOCOL_VERSION, 2);
    assert_eq!(VIDEO_FRAME_HEADER_SIZE, 24);

    let flags = FrameFlags::empty()
        .with(FrameFlags::KEY_FRAME)
        .with(FrameFlags::CHROMA_444)
        .with(FrameFlags::END_OF_ACCESS_UNIT);
    let header = VideoFrameHeader::new(42, 1_234_567_890, 1, WireVideoCodec::Hevc, flags, 65_536);

    let mut raw = [0u8; VIDEO_FRAME_HEADER_SIZE];
    header.encode_into(&mut raw).expect("encode header");
    let decoded = VideoFrameHeader::decode(&raw).expect("decode header");
    assert_eq!(decoded, header);
    assert_eq!(decoded.codec_kind().expect("codec"), VideoCodecKind::Hevc);
    assert!(decoded.frame_flags().expect("flags").is_key_frame());
    assert!(decoded.frame_flags().expect("flags").is_chroma_444());
    assert!(!decoded.frame_flags().expect("flags").is_hdr10());

    // 截断缓冲区拒绝
    assert!(matches!(
        VideoFrameHeader::decode(&raw[..23]),
        Err(ProtocolError::BufferTooShort {
            expected: 24,
            actual: 23
        })
    ));

    // 未知编解码器字节拒绝
    let mut bad_codec = raw;
    bad_codec[18] = 0x7F;
    assert!(matches!(
        VideoFrameHeader::decode(&bad_codec),
        Err(ProtocolError::InvalidTag {
            kind: "video_codec",
            tag: 0x7F
        })
    ));

    // 未定义标志位拒绝
    let mut bad_flags = raw;
    bad_flags[19] = 0x80;
    assert!(matches!(
        VideoFrameHeader::decode(&bad_flags),
        Err(ProtocolError::InvalidFlags { bits: 0x80 })
    ));

    // 超限视频载荷长度拒绝
    let mut oversized = raw;
    oversized[20..24].copy_from_slice(&(MAX_VIDEO_PAYLOAD_BYTES + 1).to_be_bytes());
    assert!(matches!(
        VideoFrameHeader::decode(&oversized),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}

#[test]
fn datagram_packets_roundtrip_and_reject_malformed_inputs() {
    let packets = vec![
        DatagramPacket::MouseMove {
            seq: 100,
            display_id: 2,
            x_norm: 32_768,
            y_norm: 65_535,
        },
        DatagramPacket::MouseRelative {
            seq: 101,
            dx: -120,
            dy: 45,
        },
        DatagramPacket::OpusAudio {
            seq: 102,
            timestamp_us: 999_000,
            channels: 2,
            frame_ms: 10,
            payload: vec![0xAA; 160],
        },
        DatagramPacket::TelemetryPing {
            seq: 7,
            client_ts_us: 55_000,
        },
        DatagramPacket::TelemetryPong {
            seq: 7,
            client_ts_us: 55_000,
            host_rx_us: 55_400,
        },
    ];

    let mut reusable = Vec::new();
    for packet in packets {
        packet.encode_into(&mut reusable).expect("encode datagram");
        let decoded = DatagramPacket::decode(&reusable).expect("decode datagram");
        assert_eq!(decoded, packet);
    }

    // 空包与非法标签
    assert!(matches!(
        DatagramPacket::decode(&[]),
        Err(ProtocolError::BufferTooShort { .. })
    ));
    assert!(matches!(
        DatagramPacket::decode(&[0xFF]),
        Err(ProtocolError::InvalidTag {
            kind: "datagram",
            tag: 0xFF
        })
    ));

    // 截断的 MouseMove
    assert!(matches!(
        DatagramPacket::decode(&[0x01, 0, 0, 0]),
        Err(ProtocolError::BufferTooShort { .. })
    ));

    // 超 MTU 的音频包拒绝编码
    let too_big = DatagramPacket::OpusAudio {
        seq: 1,
        timestamp_us: 1,
        channels: 2,
        frame_ms: 20,
        payload: vec![0u8; 1_300],
    };
    assert!(matches!(
        too_big.to_bytes(),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}

#[test]
fn control_messages_roundtrip_stream_framing_and_cursor_validation() {
    let messages = vec![
        ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "bwy-bjb".to_owned(),
            os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            requested_mode: AccessMode::FullControl,
        }),
        ControlMessage::AuthChallenge {
            nonce: [0x11; 32],
            methods: vec![AuthMethod::TemporaryPin, AuthMethod::TrustedPeerKey],
        },
        ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TemporaryPin,
            proof_bytes: b"123456".to_vec(),
            client_nonce: [0x22; 16],
        }),
        ControlMessage::AuthResult {
            accepted: true,
            reason: None,
            granted_mode: AccessMode::FullControl,
        },
        ControlMessage::NegotiateStream(StreamNegotiation {
            selected_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit10,
            width: 2560,
            height: 1440,
            target_fps: 144,
            initial_bitrate_kbps: 30_000,
            display_id: 0,
            audio_enabled: true,
        }),
        ControlMessage::UpdateProfile(StreamProfile::office_true_color()),
        ControlMessage::RequestIdr {
            display_id: 0,
            reason: IdrReason::PacketLoss,
        },
        ControlMessage::DisplayTopology(vec![DisplayDescriptor {
            id: 0,
            name: "显示器 1".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 125,
        }]),
        ControlMessage::CursorShape(CursorShapeUpdate {
            shape_id: 9,
            visible: true,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![255; 16],
        }),
        ControlMessage::InputReliable(ReliableInputEvent::Key {
            scancode: 0x1E,
            hid_usage: Some(0x04),
            state: KeyState::Pressed,
            modifiers: ModifierFlags::default().with(ModifierFlags::CTRL),
        }),
        ControlMessage::InputReliable(ReliableInputEvent::MouseButton {
            button: MouseButton::Left,
            state: KeyState::Released,
            display_id: 0,
            pos: Some(NormalizedCoord::from_unit_f32(0.5, 0.25)),
        }),
        ControlMessage::InputReliable(ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: -1,
            high_resolution: false,
        }),
        ControlMessage::InputReliable(ReliableInputEvent::MouseWheel {
            delta_x: 30,
            delta_y: 120,
            high_resolution: true,
        }),
        ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers),
        ControlMessage::ClipboardUpdate(ClipboardPayload::Text("NNDesk".to_owned())),
        ControlMessage::PowerAction(RemotePowerAction::SendCtrlAltDel),
        ControlMessage::MuteHostAudio { muted: true },
        ControlMessage::MuteHostAudio { muted: false },
        ControlMessage::HostInfo {
            host_os: DeviceOs::MacOs,
            host_name: "MacBook-Pro".to_owned(),
            capabilities: HostPlatformCapabilities {
                supports_privacy_screen: false,
                supports_lock_input: false,
                supports_host_mute: true,
                supports_virtual_display: false,
                supports_ctrl_alt_del: false,
                supports_system_audio: true,
                supports_clipboard: true,
                supports_mic_passthrough: false,
                supports_display_mode_switch: true,
                supports_display_scale_switch: true,
                supports_quick_launch: true,
                missing_permissions: vec!["ScreenRecording".to_owned()],
            },
        },
        ControlMessage::SetPrivacyMode {
            mode: nndesk_domain::PrivacyScreenMode::BlackoutCurtain,
        },
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect: true,
        },
        ControlMessage::SetMicPassthrough { enabled: true },
        ControlMessage::SetHardwareCodec { enabled: false },
        ControlMessage::ListDisplayModes { display_id: 0 },
        ControlMessage::DisplayModesList {
            display_id: 0,
            modes: vec![nndesk_protocol::DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            }],
        },
        ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        },
        ControlMessage::SetDisplayScale {
            display_id: 0,
            scale_percent: 150,
        },
        ControlMessage::ListInstalledApps,
        ControlMessage::InstalledAppsList {
            apps: vec![nndesk_protocol::InstalledAppDescriptor {
                name: "Microsoft Edge".to_owned(),
                executable_path: "msedge.exe".to_owned(),
                icon_key: Some("browser".to_owned()),
            }],
        },
        ControlMessage::LaunchRemoteApp {
            name: "Microsoft Edge".to_owned(),
            executable_path: "msedge.exe".to_owned(),
            args: vec!["--new-window".to_owned()],
        },
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PowerAction(RemotePowerAction::LockScreen),
            accepted: true,
            detail: None,
        },
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PrivacyScreen,
            accepted: false,
            detail: Some("当前平台不支持隐私黑屏".to_owned()),
        },
        ControlMessage::SessionClosing {
            reason: "user exit".to_owned(),
        },
    ];

    for msg in messages {
        let encoded = encode_control_frame(&msg).expect("encode control");
        // 半包返回 Ok(None)
        assert!(
            try_decode_control_frame(&encoded[..encoded.len() - 1])
                .expect("partial frame should not error")
                .is_none()
        );
        let decoded = decode_control_frame(&encoded).expect("decode control");
        assert_eq!(decoded, msg);
    }

    // 超限长度前缀必须在分配前被拒绝
    let fake_header = ((MAX_CONTROL_FRAME_BYTES as u32) + 1).to_be_bytes();
    assert!(matches!(
        try_decode_control_frame(&fake_header),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));

    // 光标 RGBA 长度不匹配必须被拒绝
    let bad_cursor = ControlMessage::CursorShape(CursorShapeUpdate {
        shape_id: 1,
        visible: true,
        width: 4,
        height: 4,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0u8; 8],
    });
    assert!(matches!(
        encode_control_frame(&bad_cursor),
        Err(ProtocolError::InvalidPayload { .. })
    ));
}

#[test]
fn bulk_frames_and_normalized_coords_behave_accurately() {
    let payload = b"nndesk-file-content";
    let digest = compute_blake3(payload);
    let frames = vec![
        BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: TransferId::new(),
            file_name: "demo.bin".to_owned(),
            remote_path: "/tmp/demo.bin".to_owned(),
            total_bytes: payload.len() as u64,
            chunk_size: 65_536,
            blake3_hash: digest,
        }),
        BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id: 1,
            rule_id: Uuid::new_v4(),
            protocol: PortProtocol::Tcp,
            target_host: "127.0.0.1".to_owned(),
            target_port: 8080,
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
            terminal_id: 7,
            cols: 120,
            rows: 36,
            shell: Some("pwsh".to_owned()),
        }),
    ];

    for frame in frames {
        let encoded = encode_bulk_frame(&frame).expect("encode bulk");
        let decoded = decode_bulk_frame(&encoded).expect("decode bulk");
        assert_eq!(decoded, frame);
    }

    assert_eq!(
        BulkChannelKind::from_byte(1).expect("file transfer"),
        BulkChannelKind::FileTransfer
    );
    assert!(BulkChannelKind::from_byte(99).is_err());

    let origin = NormalizedCoord::from_unit_f32(-0.5, f32::NAN);
    assert_eq!(origin.to_pixel(2560, 1440), (0, 0));
    let corner = NormalizedCoord::from_unit_f32(1.5, 1.0);
    assert_eq!(corner.to_pixel(2560, 1440), (2559, 1439));
}
