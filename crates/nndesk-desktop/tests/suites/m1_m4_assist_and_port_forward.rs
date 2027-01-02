//! 一次性远程协助 `effective_device_id()` 防串台与端口映射断线重连无缝热替换底层连接集成测试（`m1_m4_transfer_and_routing` 子模块）。
//! @author kongweiguang

use super::*;

/// 验证一次性协助（`device_id == None`）合成 `effective_device_id()` 互不串台，
/// 以及 `PortForwardRuntime` 在会话断线重连后无缝热替换底层 `PeerTransport` 不断本地监听端口！
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_time_assist_effective_device_isolation_and_port_forward_transport_hotswap() {
    let temp = TempDir::new().expect("temp");
    let ep_a = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("ep a"),
    );
    let make_assist = |name: &str| {
        LiveViewerSession::create(ViewerSessionInit {
            device_name: name.to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&ep_a) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: ep_a.local_peer_address().expect("addr"),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: b"123456".to_vec(),
                capabilities: h264_software_caps(),
                client_name: "viewer".into(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("create assist")
    };
    let assist_1 = make_assist("assist-1");
    let assist_2 = make_assist("assist-2");
    assert_eq!(assist_1.device_id(), None);
    assert_ne!(
        assist_1.effective_device_id(),
        assist_2.effective_device_id(),
        "两条一次性协助会话必须各自拥有独立合成 DeviceId，严禁串台"
    );

    // 启动本地 TCP Echo 目标服务与真实被控端，验证端口映射断线重连热替换底层传输句柄不断本地端口。
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.expect("echo bind");
    let echo_port = echo_listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                if let Ok(n) = sock.read(&mut buf).await
                    && n > 0
                {
                    let _ = sock.write_all(&buf[..n]).await;
                }
            });
        }
    });

    let harness =
        crate::common::setup_real_host(temp.path().join("dl"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");
    let connect_once = |pin: String| {
        let v_ep = Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>;
        let addr = host_addr.clone();
        async move {
            let orch = ViewerSessionOrchestrator::new(
                v_ep,
                addr.endpoint_id.clone(),
                None,
                AccessMode::FullControl,
                StreamProfile::balanced(),
            )
            .expect("orch");
            orch.connect(
                ViewerConnectRequest {
                    target: addr,
                    device_id: None,
                    access_mode: AccessMode::FullControl,
                    profile: StreamProfile::balanced(),
                    auth_method: AuthMethod::TemporaryPin,
                    credential: pin.into_bytes(),
                    capabilities: CodecCapabilities {
                        supported_codecs: Vec::new(),
                        ..h264_software_caps()
                    },
                    client_name: "pf-viewer".into(),
                    client_os: current_device_os(),
                },
                ShutdownDeadline::from_timeout(Duration::from_secs(10)),
            )
            .await
            .expect("connect pf");
            orch
        }
    };

    let orch_1 = connect_once(harness.pin.clone()).await;
    let transport_1 = orch_1.active_transport().expect("t1");

    let pf_rt = PortForwardRuntime::new();
    let dev_id = DeviceId::new();
    let sid_1 = SessionId::new();
    let free_port = {
        let probe = TcpListener::bind("127.0.0.1:0").await.expect("probe");
        probe.local_addr().expect("addr").port()
    };
    let rule = PortMappingRule {
        id: uuid::Uuid::new_v4(),
        name: "HotSwap-Tunnel".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: free_port,
        target_host: "127.0.0.1".to_owned(),
        target_port: echo_port,
        enabled: true,
    };
    let bound_addr = pf_rt
        .start_tcp_forward_with_owner(
            &tokio::runtime::Handle::current(),
            rule.clone(),
            transport_1,
            ForwardOwnerContext {
                device_id: Some(dev_id),
                session_id: Some(sid_1),
                refresher: None,
            },
        )
        .expect("bind forward");

    // 第一次连接转发正常。
    let mut client_1 = TcpStream::connect(bound_addr).await.expect("connect 1");
    client_1.write_all(b"before-reconnect").await.expect("w1");
    let mut resp_1 = [0u8; 16];
    client_1.read_exact(&mut resp_1).await.expect("r1");
    assert_eq!(&resp_1, b"before-reconnect");

    // 模拟会话 1 闪断并建立新会话 2：调用 `rebind_transport_for_session` 热替换底层连接，本地监听端口保持不变！
    let _ = orch_1
        .disconnect(
            "flash drop",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    let new_pin = harness
        .host_orch
        .rotate_temporary_pin([9, 9, 8, 8, 7, 7, 6, 6], Utc::now(), 300, false)
        .expect("pin2")
        .code()
        .to_owned();
    let orch_2 = connect_once(new_pin).await;
    let transport_2 = orch_2.active_transport().expect("t2");
    let sid_2 = SessionId::new();
    let rebound = pf_rt.rebind_transport_for_session(sid_2, Some(dev_id), transport_2);
    assert_eq!(rebound, 1);
    assert_eq!(pf_rt.local_addr_sync(rule.id), Some(bound_addr));

    let mut client_2 = TcpStream::connect(bound_addr).await.expect("connect 2");
    client_2.write_all(b"after--reconnect").await.expect("w2");
    let mut resp_2 = [0u8; 16];
    client_2.read_exact(&mut resp_2).await.expect("r2");
    assert_eq!(&resp_2, b"after--reconnect");

    pf_rt.shutdown_all().await;
    let _ = orch_2
        .disconnect(
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    let _ = ep_a.shutdown(Instant::now() + Duration::from_secs(2)).await;
    let _ = harness.shutdown().await;
}
