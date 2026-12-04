//! Wave 1A 无头被控端真实 TCP 端口转发与 64 KiB 流式文件接收测试子集。
//! @author kongweiguang

use super::*;

/// 验证无头被控端真实 TCP 端口转发回环与 64 KiB 流式文件接收（含正常大载荷、篡改摘要拒绝与非法文件名拒绝）。
#[tokio::test]
async fn headless_host_real_tcp_port_forward_and_streaming_file_transfer() -> TestResult {
    // 1. 启动本地真实 TCP Echo 服务端。
    let echo_listener = TcpListener::bind("127.0.0.1:0").await?;
    let echo_port = echo_listener.local_addr()?.port();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = vec![0u8; 4096];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sock.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let tmp = TempDirGuard::new("bulk")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x22u8; 32]));
    let vdisp = Arc::new(MockVirtualDisplay::default());
    let injector_log = Arc::new(Mutex::new(Vec::new()));
    let sys_adapter =
        SystemControlAdapter::with_backend(Arc::new(ConfigurableSystemControlBackend::new(false)));

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        build_test_host_config(
            layout.clone(),
            master_key,
            vdisp,
            sys_adapter,
            injector_log,
            None,
            None,
        ),
    )
    .await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Bulk-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    // 2. 真实 TCP 端口转发回环：打开隧道、双向收发两批载荷并逐字节核验回显。
    let pf_stream = transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await?;
    let stream_id = 42u64;
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id,
            rule_id: Uuid::new_v4(),
            protocol: PortProtocol::Tcp,
            target_host: "127.0.0.1".to_owned(),
            target_port: echo_port,
        }))
        .await?;
    let ack = pf_stream.recv_frame().await?;
    assert_eq!(
        ack,
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
    );

    let msg1 = b"nndesk-real-tcp-tunnel-ping-1".to_vec();
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg1.clone(),
        }))
        .await?;
    let echoed1 = pf_stream.recv_frame().await?;
    assert_eq!(
        echoed1,
        Some(BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg1,
        }))
    );

    let msg2 = vec![0xABu8; 20_000];
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg2.clone(),
        }))
        .await?;
    let mut received_msg2 = Vec::with_capacity(msg2.len());
    while received_msg2.len() < msg2.len() {
        match pf_stream.recv_frame().await? {
            Some(BulkFrame::PortForward(PortForwardFrame::Data {
                stream_id: id,
                payload,
            })) if id == stream_id => {
                received_msg2.extend_from_slice(&payload);
            }
            other => return Err(format!("端口转发回环收到非预期帧：{other:?}").into()),
        }
    }
    assert_eq!(received_msg2, msg2);

    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
            stream_id,
            reason: Some("done".to_owned()),
        }))
        .await?;
    let _ = pf_stream.close().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), echo_task).await;

    // 3. 64 KiB 分块流式文件接收（300 KiB 跨多块 + 增量 BLAKE3 校验 + 原子落盘）。
    let payload: Vec<u8> = (0..300_000usize)
        .map(|i| ((i.wrapping_mul(37) + 11) & 0xFF) as u8)
        .collect();
    let ft_svc = FileTransferService::new();
    let ft_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let completed = ft_svc
        .send_bytes(
            &*ft_stream,
            "streaming-300k.bin".to_owned(),
            "local.bin".to_owned(),
            "streaming-300k.bin".to_owned(),
            &payload,
            Some(64 * 1024),
        )
        .await?;
    assert_eq!(completed.transferred_bytes, payload.len() as u64);
    let _ = ft_stream.close().await;

    let saved_path = layout.root().join("downloads").join("streaming-300k.bin");
    let saved_bytes = tokio::fs::read(&saved_path).await?;
    assert_eq!(saved_bytes, payload);

    // 4. 验证篡改 BLAKE3 摘要的文件被严格拒绝且绝不落盘。
    let bad_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let bad_id = nndesk_domain::TransferId::new();
    let bad_data = b"corrupted-payload".to_vec();
    let wrong_hash = [0xEEu8; 32];
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: bad_id,
            file_name: "corrupted.bin".to_owned(),
            remote_path: "corrupted.bin".to_owned(),
            total_bytes: bad_data.len() as u64,
            chunk_size: 64 * 1024,
            blake3_hash: wrong_hash,
        }))
        .await?;
    assert!(matches!(
        bad_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept { .. }))
    ));
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id: bad_id,
            offset: 0,
            data: bad_data,
        }))
        .await?;
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: bad_id,
            blake3_hash: wrong_hash,
        }))
        .await?;
    assert!(matches!(
        bad_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    assert!(
        !layout
            .root()
            .join("downloads")
            .join("corrupted.bin")
            .exists()
    );
    let _ = bad_stream.close().await;

    // 5. 验证非法穿越文件名在 Accept 前即被 Reject，不创建临时文件。
    let escape_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let esc_id = nndesk_domain::TransferId::new();
    escape_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: esc_id,
            file_name: "../evil.txt".to_owned(),
            remote_path: "../evil.txt".to_owned(),
            total_bytes: 4,
            chunk_size: 64 * 1024,
            blake3_hash: compute_blake3(b"evil"),
        }))
        .await?;
    assert!(matches!(
        escape_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    let _ = escape_stream.close().await;

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}
