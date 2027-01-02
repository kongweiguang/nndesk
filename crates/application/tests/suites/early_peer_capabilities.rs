//! 真实握手顺序与扩展能力交付回归。@author kongweiguang
use crate::support;

use chrono::Utc;
use nndesk_application::{
    ports::transport::{PeerAddress, PeerTransport},
    viewer::handshake::execute_viewer_auth,
    *,
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

/// 使用不同于默认档位的请求，确保提前通告的能力和下一帧配置都被处理。
#[tokio::test]
async fn early_capabilities_configure_transport_and_preserve_profile() {
    let host = HostSessionOrchestrator::new(
        AccessPolicy::default(),
        HostSessionConfig {
            host_name: "host".into(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: vec![DisplayDescriptor::default()],
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .unwrap();
    let now = Utc::now();
    let pin = host.rotate_temporary_pin([1; 8], now, 600, false).unwrap();
    let host_id = EndpointIdentity::parse("nndesk_handshake_host_1234").unwrap();
    let (client, server) = support::MemoryPeerTransport::pair(
        EndpointIdentity::parse("nndesk_handshake_viewer_1234").unwrap(),
        host_id.clone(),
    );
    let configured = server.configured_bits.clone();
    let client: Arc<dyn PeerTransport> = Arc::new(client);
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let profile = StreamProfile::high_refresh_game();
    let bits = nndesk_protocol::FEAT_OOB_P2P_UPGRADE;
    let (_, record) = tokio::join!(
        async {
            let request = ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer".into(),
                client_os: DeviceOs::Windows,
            };
            execute_viewer_auth(&client, &request, deadline)
                .await
                .unwrap();
            client
                .send_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: bits,
                    hw_encode: true,
                    capture_backend: "capture".into(),
                })
                .await
                .unwrap();
            client
                .send_control(&ControlMessage::UpdateProfile(profile.clone()))
                .await
                .unwrap();
        },
        host.handle_incoming_peer(Box::new(server), now, deadline)
    );
    let record = record.unwrap();
    assert_eq!(record.initial_profile, profile);
    assert_eq!(configured.load(Ordering::Acquire), bits);
    assert_eq!(
        host.peer_capabilities_ext(record.session_id),
        Some(PeerCapabilitiesExtInfo {
            feature_bits: bits,
            hw_encode: true,
            capture_backend: "capture".into()
        })
    );
}

/// 回归测试（Issue #63）：覆盖早期/晚到 `PeerCapabilitiesExt`、缺少哨兵位、
/// H.264-only 宿主视频能力投影以及重连时自动清空远端能力与更新本地能力。
#[tokio::test]
async fn early_peer_capabilities_project_host_video_caps_and_clear_on_reconnect() {
    use nndesk_domain::VideoCodecKind;

    struct StaticPairEndpoint {
        slots: std::sync::Mutex<std::collections::VecDeque<support::MemoryPeerTransport>>,
    }

    #[async_trait::async_trait]
    impl nndesk_application::ports::transport::TransportEndpoint for StaticPairEndpoint {
        fn local_endpoint_id(&self) -> EndpointIdentity {
            EndpointIdentity::parse("nndesk_viewer_video_caps_1").unwrap()
        }
        async fn connect(
            &self,
            _target: PeerAddress,
            _deadline: std::time::Instant,
        ) -> Result<Box<dyn PeerTransport>, AppError> {
            self.slots
                .lock()
                .unwrap()
                .pop_front()
                .map(|peer| Box::new(peer) as Box<dyn PeerTransport>)
                .ok_or_else(|| AppError::Transport("no mock peer left".into()))
        }
        async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
            Err(AppError::Transport("unsupported".into()))
        }
        async fn shutdown(&self, _deadline: std::time::Instant) -> Result<(), AppError> {
            Ok(())
        }
        async fn apply_relay_policy(
            &self,
            _policy: nndesk_application::ports::transport::RelayPolicy,
        ) -> Result<(), AppError> {
            Ok(())
        }
    }

    struct SharedMemoryPeer(Arc<support::MemoryPeerTransport>);

    #[async_trait::async_trait]
    impl PeerTransport for SharedMemoryPeer {
        fn connection_purpose(&self) -> nndesk_application::ports::transport::ConnectionPurpose {
            self.0.connection_purpose()
        }
        fn configure_p2p_upgrade(&self, bits: u64) {
            self.0.configure_p2p_upgrade(bits);
        }
        fn remote_endpoint_id(&self) -> EndpointIdentity {
            self.0.remote_endpoint_id()
        }
        fn stats(&self) -> nndesk_application::ports::transport::PeerConnectionStats {
            self.0.stats()
        }
        async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
            self.0.send_control(message).await
        }
        async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
            self.0.recv_control().await
        }
        async fn send_datagram(
            &self,
            packet: &nndesk_protocol::DatagramPacket,
        ) -> Result<(), AppError> {
            self.0.send_datagram(packet).await
        }
        async fn recv_datagram(&self) -> Result<Option<nndesk_protocol::DatagramPacket>, AppError> {
            self.0.recv_datagram().await
        }
        async fn send_video_frame(
            &self,
            header: &nndesk_protocol::VideoFrameHeader,
            payload: &[u8],
        ) -> Result<(), AppError> {
            self.0.send_video_frame(header, payload).await
        }
        async fn recv_video_frame(
            &self,
        ) -> Result<Option<nndesk_application::ports::transport::IncomingVideoFrame>, AppError>
        {
            self.0.recv_video_frame().await
        }
        async fn open_bulk_stream(
            &self,
            kind: BulkChannelKind,
        ) -> Result<Box<dyn nndesk_application::ports::transport::BulkStream>, AppError> {
            self.0.open_bulk_stream(kind).await
        }
        async fn accept_bulk_stream(
            &self,
        ) -> Result<
            Option<(
                BulkChannelKind,
                Box<dyn nndesk_application::ports::transport::BulkStream>,
            )>,
            AppError,
        > {
            self.0.accept_bulk_stream().await
        }
        async fn close(&self, reason: &str, deadline: std::time::Instant) -> Result<(), AppError> {
            self.0.close(reason, deadline).await
        }
    }

    async fn serve_handshake_with_ext(
        host: Arc<HostSessionOrchestrator>,
        server: support::MemoryPeerTransport,
        now: chrono::DateTime<Utc>,
        ext: Option<PeerCapabilitiesExtInfo>,
        send_early: bool,
    ) -> Arc<support::MemoryPeerTransport> {
        let server_arc = Arc::new(server);
        if send_early {
            // 模拟真实主机在 AuthResult 之后、NegotiateStream 之前发送早期 PeerCapabilitiesExt。
            let _hello = server_arc.recv_control().await.unwrap().unwrap();
            let nonce = [0x11_u8; 32];
            server_arc
                .send_control(&ControlMessage::AuthChallenge {
                    nonce,
                    methods: vec![AuthMethod::TemporaryPin],
                })
                .await
                .unwrap();
            let _resp = server_arc.recv_control().await.unwrap().unwrap();
            server_arc
                .send_control(&ControlMessage::AuthResult {
                    accepted: true,
                    reason: None,
                    granted_mode: AccessMode::FullControl,
                })
                .await
                .unwrap();
            let _claim = server_arc.recv_control().await.unwrap().unwrap();
            let _update_profile = server_arc.recv_control().await.unwrap().unwrap();
            if let Some(ref early) = ext {
                server_arc.send_control(&early.to_message()).await.unwrap();
            }
            let neg = negotiate_stream_parameters(
                &StreamProfile::balanced(),
                &CodecCapabilities::baseline(),
                &host.host_capabilities(),
                &[DisplayDescriptor::default()],
            );
            server_arc
                .send_control(&ControlMessage::NegotiateStream(neg))
                .await
                .unwrap();
            return server_arc;
        }
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _record = host
            .handle_incoming_peer(
                Box::new(SharedMemoryPeer(Arc::clone(&server_arc))),
                now,
                deadline,
            )
            .await
            .unwrap();
        if let Some(ref late) = ext {
            server_arc.send_control(&late.to_message()).await.unwrap();
        }
        server_arc
    }

    let host_id = EndpointIdentity::parse("nndesk_host_video_caps_1").unwrap();
    let viewer_id = EndpointIdentity::parse("nndesk_viewer_video_caps_1").unwrap();
    let host_caps_h264 = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        ..CodecCapabilities::baseline()
    };
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "host".into(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps_h264.clone(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .unwrap(),
    );
    let now = Utc::now();
    let pin = host.rotate_temporary_pin([7; 8], now, 600, false).unwrap();

    let (client1, server1) = support::MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let (client2, server2) = support::MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let (client3, server3) = support::MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let endpoint = Arc::new(StaticPairEndpoint {
        slots: std::sync::Mutex::new([client1, client2, client3].into_iter().collect()),
    });
    let viewer = ViewerSessionOrchestrator::new(
        endpoint,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .unwrap();

    let viewer_caps_full = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        supports_yuv444: true,
        supports_hdr10: true,
        ..CodecCapabilities::baseline()
    };
    let req_full = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_id.clone()),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.code().as_bytes().to_vec(),
        capabilities: viewer_caps_full,
        client_name: "viewer".into(),
        client_os: DeviceOs::Windows,
    };

    // 1. 早期 ext 携带哨兵位与 H.264-only 能力。
    let h264_ext = PeerCapabilitiesExtInfo {
        feature_bits: encode_host_video_capability_bits(&host_caps_h264),
        hw_encode: false,
        capture_backend: "DXGI".into(),
    };
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let (snap1, _srv1) = tokio::join!(
        viewer.connect(req_full.clone(), deadline),
        serve_handshake_with_ext(Arc::clone(&host), server1, now, Some(h264_ext), true),
    );
    let snap1 = snap1.unwrap();
    assert!(snap1.local_supports_hevc);
    assert!(snap1.local_supports_yuv444);
    assert!(snap1.local_supports_hdr10);
    assert_eq!(
        snap1.remote_video_capabilities,
        Some(HostVideoCapabilities {
            supports_hevc: false,
            supports_yuv444: false,
            supports_hdr10: false,
        })
    );

    // 2. 晚到 ext 升级为 HEVC+444+HDR10。
    let full_host_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        supports_hdr10: true,
        ..CodecCapabilities::baseline()
    };
    viewer
        .update_remote_capabilities_ext(
            snap1.generation,
            PeerCapabilitiesExtInfo {
                feature_bits: encode_host_video_capability_bits(&full_host_caps),
                hw_encode: true,
                capture_backend: "DXGI".into(),
            },
        )
        .unwrap();
    assert_eq!(
        viewer.snapshot().remote_video_capabilities,
        Some(HostVideoCapabilities {
            supports_hevc: true,
            supports_yuv444: true,
            supports_hdr10: true,
        })
    );

    // 3. 重连至缺少哨兵位的旧版宿主时，旧远端视频能力必须清空为 None，且本地能力按新请求刷新。
    let mut req_h264_only = req_full.clone();
    req_h264_only.capabilities.supported_codecs = vec![VideoCodecKind::H264];
    req_h264_only.capabilities.supports_yuv444 = false;
    req_h264_only.capabilities.supports_hdr10 = false;
    let legacy_no_sentinel = PeerCapabilitiesExtInfo {
        feature_bits: KNOWN_FEATURE_BITS | FEAT_HOST_HEVC_ENCODE | FEAT_HOST_YUV444_ENCODE,
        hw_encode: true,
        capture_backend: "DXGI".into(),
    };
    let (snap2, _srv2) = tokio::join!(
        viewer.reconnect("upgrade", req_h264_only, deadline),
        serve_handshake_with_ext(
            Arc::clone(&host),
            server2,
            now,
            Some(legacy_no_sentinel),
            false,
        ),
    );
    let snap2 = snap2.unwrap();
    assert!(!snap2.local_supports_hevc);
    assert!(!snap2.local_supports_yuv444);
    assert!(!snap2.local_supports_hdr10);
    assert_eq!(snap2.remote_video_capabilities, None);

    // 4. 晚到无哨兵 ext 不得误报能力；无 ext 重连仍保持 None。
    let (snap3, _srv3) = tokio::join!(
        viewer.reconnect("plain", req_full, deadline),
        serve_handshake_with_ext(Arc::clone(&host), server3, now, None, false),
    );
    let snap3 = snap3.unwrap();
    assert_eq!(snap3.remote_video_capabilities, None);
    let _ = viewer.disconnect("done", deadline).await;
}
