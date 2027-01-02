//! 被控端资源回收与安全门控回归测试（零传输/鉴权 Mock）：
//! 1. 验证正常/异常断连与重复重连后 `RunningHostSession` 自动回收且 `FullControl` 兜底释放修饰键；
//! 2. 验证 `ViewOnly` 会话拦截 Plane 3 文件上传与端口映射，且 Windows 非法文件名/盘符/ADS 全量拒止。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    AuthMethod, BulkChannelKind, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ports::transport::TransportEndpoint,
};
use nndesk_desktop::{
    host_bulk::sanitize_safe_file_name,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, PortProtocol, SessionPhase, StreamProfile};
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use tempfile::TempDir;
use uuid::Uuid;

use crate::common::{h264_software_caps, setup_real_host};

#[tokio::test]
async fn host_reclaims_sessions_across_reconnect_and_releases_modifiers_on_abrupt_drop() {
    let temp = TempDir::new().expect("temp dir");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    // 1. 第一次连接进入推流，确认被控端活跃会话数为 1。
    let v1 = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr.clone(),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-1".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create v1");
    let snap1 = v1
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect v1");
    assert_eq!(snap1.phase, SessionPhase::Streaming);

    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 1 {
        assert!(Instant::now() < deadline, "等待被控端登记会话 #1 超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 2. 模拟远端异常断连（直接关闭底层传输、不发送 SessionClosing），验证被控端自动回收并兜底防卡键。
    let raw_t1 = v1.active_transport().expect("v1 transport");
    let _ = raw_t1
        .close("simulated crash", Instant::now() + Duration::from_secs(2))
        .await;

    let reclaim_deadline = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 0 {
        assert!(
            Instant::now() < reclaim_deadline,
            "异常断连后被控端未自动回收 RunningHostSession"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        *harness
            .release_count
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            >= 1,
        "FullControl 会话异常断连时必须兜底调用 release_all_modifiers()"
    );
    let _ = v1
        .disconnect_and_stop(
            "cleanup v1",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;

    // 3. 再次连接并优雅断开，确认活跃会话计数严格保持 1 -> 0 不累积泄漏。
    let v2 = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-2".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create v2");
    v2.connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect v2");
    let wait_v2 = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 1 {
        assert!(Instant::now() < wait_v2, "重连后活跃会话计数应为 1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    v2.disconnect_and_stop(
        "graceful close",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    )
    .await
    .expect("disconnect v2");
    let wait_zero = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 0 {
        assert!(
            Instant::now() < wait_zero,
            "优雅断开后被控端活跃会话数应归零"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let releases = harness.shutdown().await;
    assert!(releases >= 1);
}

#[tokio::test]
async fn view_only_blocks_plane3_file_transfer_and_port_forward_and_sanitizes_windows_names() {
    // 1. 静态验证 Windows 路径逃逸、盘符相对路径、NTFS ADS 冒号与系统保留名均被拦截。
    assert_eq!(
        sanitize_safe_file_name("report-2026.pdf").expect("normal ascii"),
        "report-2026.pdf"
    );
    assert_eq!(
        sanitize_safe_file_name("设计说明.md").expect("normal utf8"),
        "设计说明.md"
    );
    for dangerous in [
        "",
        ".",
        "..",
        "D:evil.bat",
        "note.txt:ads",
        "C:\\evil.txt",
        "../escape.sh",
        "sub/file.txt",
        "CON.txt",
        "nul",
        "COM1",
        "trailing.",
        "trailing ",
    ] {
        assert!(
            sanitize_safe_file_name(dangerous).is_err(),
            "危险文件名 `{dangerous}` 必须被拒绝"
        );
    }

    // 2. 真实 Iroh ViewOnly 会话：文件上传必须收到拒绝且零落盘，端口映射必须返回 accepted=false。
    let temp = TempDir::new().expect("temp dir");
    let download_dir = temp.path().join("view-only-downloads");
    let harness = setup_real_host(download_dir.clone(), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer_ft = Arc::new(FileTransferService::new());
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::ViewOnly,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-readonly".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::clone(&viewer_ft),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create view-only viewer");
    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect view-only");
    assert_eq!(snap.access_mode, AccessMode::ViewOnly);

    let transport = viewer.active_transport().expect("active transport");
    let file_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await
        .expect("open file bulk");
    let upload_res = viewer_ft
        .send_bytes(
            &*file_stream,
            "blocked.txt".to_owned(),
            "memory://blocked.txt".to_owned(),
            "/incoming/blocked.txt".to_owned(),
            b"must-not-write",
            None,
        )
        .await;
    let _ = file_stream.close().await;
    assert!(
        upload_res.is_err(),
        "ViewOnly 会话上传文件必须被被控端拒绝，实际：{upload_res:?}"
    );
    assert!(
        !download_dir.join("blocked.txt").exists(),
        "ViewOnly 被拒文件绝不允许写入宿主机磁盘"
    );

    let pf_stream = transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await
        .expect("open port forward bulk");
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id: 7,
            rule_id: Uuid::new_v4(),
            protocol: PortProtocol::Tcp,
            target_host: "127.0.0.1".to_owned(),
            target_port: 8080,
        }))
        .await
        .expect("send port forward open");
    let ack = pf_stream.recv_frame().await.expect("recv port forward ack");
    let _ = pf_stream.close().await;
    assert!(
        matches!(
            ack,
            Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: 7,
                accepted: false,
                reason: Some(_),
            }))
        ),
        "ViewOnly 端口映射必须返回 accepted=false 拒绝确认，实际：{ack:?}"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", sd).await;
    let _ = harness.shutdown().await;
}
