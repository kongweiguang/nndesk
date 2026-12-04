//! 线缆协议 v3 编解码与坏包边界测试：覆盖 28 字节视频帧头、Datagram、控制消息与持久化终端批量流。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, DeviceOs, PortProtocol,
    StreamProfile, TerminalSessionInfo, TransferId, VideoCodecKind, VirtualDisplayMode,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload, CodecCapabilities,
    ControlMessage, CursorShapeUpdate, DatagramPacket, DisplayDescriptor, FileTransferFrame,
    FrameFlags, HandshakeHello, HostPlatformCapabilities, IdrReason, KeyState,
    MAX_CONTROL_FRAME_BYTES, MAX_VIDEO_PAYLOAD_BYTES, ModifierFlags, MouseButton, NormalizedCoord,
    PROTOCOL_ALPN, PROTOCOL_VERSION, PortForwardFrame, ProtocolError, ReliableInputEvent,
    RemotePowerAction, RemoteTerminalFrame, StreamNegotiation, SystemControlKind,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec, bulk::compute_blake3,
    compute_frame_delay_ms, decode_bulk_frame, decode_control_frame, encode_bulk_frame,
    encode_control_frame, try_decode_control_frame,
};
use uuid::Uuid;

#[test]
fn video_frame_header_v3_encodes_exact_28_bytes_with_encode_time_and_keepalive_flag() {
    assert_eq!(PROTOCOL_ALPN, b"nndesk/1");
    assert_eq!(PROTOCOL_VERSION, 3);
    assert_eq!(VIDEO_FRAME_HEADER_SIZE, 28);

    let flags = FrameFlags::empty()
        .with(FrameFlags::KEY_FRAME)
        .with(FrameFlags::CHROMA_444)
        .with(FrameFlags::END_OF_ACCESS_UNIT)
        .with(FrameFlags::STILL_KEEPALIVE);
    let header = VideoFrameHeader::new(42, 1_234_567_890, 1, WireVideoCodec::Hevc, flags, 65_536)
        .with_encode_time_us(1_850);

    let mut raw = [0u8; VIDEO_FRAME_HEADER_SIZE];
    header.encode_into(&mut raw).expect("encode header");
    let decoded = VideoFrameHeader::decode(&raw).expect("decode header");
    assert_eq!(decoded, header);
    assert_eq!(decoded.encode_time_us, 1_850);
    assert!((compute_frame_delay_ms(decoded.encode_time_us, 1_350) - 3.20).abs() < 1e-4);
    assert_eq!(decoded.codec_kind().expect("codec"), VideoCodecKind::Hevc);
    assert!(decoded.frame_flags().expect("flags").is_key_frame());
    assert!(decoded.frame_flags().expect("flags").is_chroma_444());
    assert!(decoded.frame_flags().expect("flags").is_still_keepalive());
    assert!(!decoded.frame_flags().expect("flags").is_hdr10());

    // 截断缓冲区拒绝（27 字节不足 28 字节）
    assert!(matches!(
        VideoFrameHeader::decode(&raw[..27]),
        Err(ProtocolError::BufferTooShort {
            expected: 28,
            actual: 27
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
fn datagram_packets_v3_roundtrip_telemetry_encode_us_and_reject_malformed_inputs() {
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
        DatagramPacket::MicAudio {
            seq: 103,
            timestamp_us: 1_009_000,
            channels: 1,
            frame_ms: 10,
            payload: vec![0x55; 80],
        },
        DatagramPacket::TelemetryPing {
            seq: 7,
            client_ts_us: 55_000,
        },
        DatagramPacket::TelemetryPong {
            seq: 7,
            client_ts_us: 55_000,
            host_rx_us: 55_400,
            host_encode_us: 1_650,
        },
    ];

    let mut reusable = Vec::new();
    for packet in packets {
        packet.encode_into(&mut reusable).expect("encode datagram");
        let decoded = DatagramPacket::decode(&reusable).expect("decode datagram");
        assert_eq!(decoded, packet);
    }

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
    assert!(matches!(
        DatagramPacket::decode(&[0x01, 0, 0, 0]),
        Err(ProtocolError::BufferTooShort { .. })
    ));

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
fn control_messages_v3_roundtrip_multi_display_dpi_relay_and_audio_devices() {
    let mut caps = CodecCapabilities::baseline();
    caps.audio_output_devices.push(AudioDeviceBrief {
        id: "out-default".to_owned(),
        name: "Realtek Speakers".to_owned(),
        is_default: true,
        is_virtual: false,
    });
    caps.audio_input_devices.push(AudioDeviceBrief {
        id: "in-vb-cable".to_owned(),
        name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
        is_default: false,
        is_virtual: true,
    });

    let messages = vec![
        ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "bwy-bjb".to_owned(),
            os: DeviceOs::Windows,
            capabilities: caps.clone(),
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
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            width: 2560,
            height: 1440,
            target_fps: 144,
            initial_bitrate_kbps: 30_000,
            display_id: 0,
            audio_enabled: true,
            true_opus_enabled: true,
            adjustment_reasons: vec!["硬件不支持真彩与 HDR 同时启用，已优先保留 HDR".to_owned()],
        }),
        ControlMessage::UpdateProfile(StreamProfile::office_true_color()),
        ControlMessage::RequestIdr {
            display_id: 0,
            reason: IdrReason::PacketLoss,
        },
        ControlMessage::DisplayTopology(vec![DisplayDescriptor {
            id: 0,
            name: "显示屏 1".to_owned(),
            model_name: Some("Q27G2G3R4B".to_owned()),
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 125,
            dpi_scale_percent: 125,
        }]),
        ControlMessage::AttachVirtualDisplay {
            slot: 1,
            width: 3840,
            height: 2160,
            refresh_hz: 120,
            mode: VirtualDisplayMode::Extend,
        },
        ControlMessage::DetachVirtualDisplay { display_id: 101 },
        ControlMessage::SubscribeDisplay {
            display_id: 101,
            profile: StreamProfile::balanced(),
        },
        ControlMessage::UnsubscribeDisplay { display_id: 101 },
        ControlMessage::SetDisplayDpiScale {
            display_id: 0,
            scale_percent: 150,
        },
        ControlMessage::SetForceRelay { enabled: true },
        ControlMessage::SelectAudioOutputDevice {
            device_id: Some("out-default".to_owned()),
        },
        ControlMessage::SelectAudioInputDevice {
            device_id: Some("in-vb-cable".to_owned()),
        },
        ControlMessage::AudioDevicesUpdated {
            output_devices: caps.audio_output_devices,
            input_devices: caps.audio_input_devices,
        },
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
        ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers),
        ControlMessage::ClipboardUpdate(ClipboardPayload::Text("NNDesk".to_owned())),
        ControlMessage::PowerAction(RemotePowerAction::SendCtrlAltDel),
        ControlMessage::HostInfo {
            host_os: DeviceOs::Windows,
            host_name: "Win11-Workstation".to_owned(),
            capabilities: HostPlatformCapabilities {
                supports_privacy_screen: true,
                supports_lock_input: true,
                supports_host_mute: true,
                supports_virtual_display: true,
                supports_ctrl_alt_del: true,
                supports_system_audio: true,
                supports_clipboard: true,
                supports_mic_passthrough: true,
                supports_display_mode_switch: true,
                supports_display_scale_switch: true,
                supports_quick_launch: true,
                supports_remote_terminal: true,
                missing_permissions: Vec::new(),
            },
        },
        ControlMessage::SystemControlAck {
            action: SystemControlKind::ColorFormatMutualExclusion,
            accepted: true,
            detail: Some("已自动切换为常规色彩以启用 HDR".to_owned()),
        },
        ControlMessage::SessionClosing {
            reason: "user exit".to_owned(),
        },
    ];

    for msg in messages {
        let encoded = encode_control_frame(&msg).expect("encode control");
        assert!(
            try_decode_control_frame(&encoded[..encoded.len() - 1])
                .expect("partial frame should not error")
                .is_none()
        );
        let decoded = decode_control_frame(&encoded).expect("decode control");
        assert_eq!(decoded, msg);
    }

    let fake_header = ((MAX_CONTROL_FRAME_BYTES as u32) + 1).to_be_bytes();
    assert!(matches!(
        try_decode_control_frame(&fake_header),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));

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
fn bulk_persistent_terminal_frames_roundtrip_and_enforce_session_cap() {
    let payload = b"nndesk-file-content";
    let digest = compute_blake3(payload);
    let session_meta = TerminalSessionInfo {
        session_id: "pty-1".to_owned(),
        name: "PowerShell 1".to_owned(),
        shell: "pwsh.exe".to_owned(),
        rows: 36,
        cols: 120,
        created_at_unix_secs: 1_700_000_000,
        alive: true,
    };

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
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::ListSessions),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::SessionsListed {
            sessions: vec![session_meta.clone()],
            max_sessions: 5,
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
            session_id: "pty-1".to_owned(),
            name: "PowerShell 1".to_owned(),
            shell: Some("pwsh".to_owned()),
            rows: 36,
            cols: 120,
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Attach {
            session_id: "pty-1".to_owned(),
            rows: 36,
            cols: 120,
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Rename {
            session_id: "pty-1".to_owned(),
            new_name: "构建服务".to_owned(),
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Kill {
            session_id: "pty-1".to_owned(),
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdin {
            session_id: "pty-1".to_owned(),
            data: b"cargo test\r".to_vec(),
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdout {
            session_id: "pty-1".to_owned(),
            is_replay: true,
            data: b"\x1b[32mok\x1b[0m\r\n".to_vec(),
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Resize {
            session_id: "pty-1".to_owned(),
            rows: 42,
            cols: 140,
        }),
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
            session_id: "pty-1".to_owned(),
            exit_code: 0,
            reason: None,
        }),
    ];

    for frame in frames {
        let encoded = encode_bulk_frame(&frame).expect("encode bulk");
        let decoded = decode_bulk_frame(&encoded).expect("decode bulk");
        assert_eq!(decoded, frame);
    }

    // 超过 5 个持久化终端会话必须在编码前拦截
    let too_many = BulkFrame::RemoteTerminal(RemoteTerminalFrame::SessionsListed {
        sessions: (0..6)
            .map(|idx| TerminalSessionInfo {
                session_id: format!("pty-{idx}"),
                ..session_meta.clone()
            })
            .collect(),
        max_sessions: 5,
    });
    assert!(matches!(
        encode_bulk_frame(&too_many),
        Err(ProtocolError::InvalidPayload { .. })
    ));

    assert_eq!(
        BulkChannelKind::from_byte(3).expect("terminal"),
        BulkChannelKind::RemoteTerminal
    );
    let origin = NormalizedCoord::from_unit_f32(-0.5, f32::NAN);
    assert_eq!(origin.to_pixel(2560, 1440), (0, 0));
    let corner = NormalizedCoord::from_unit_f32(1.5, 1.0);
    assert_eq!(corner.to_pixel(2560, 1440), (2559, 1439));
}
