//! 桌面宿主普通物理屏跨对端接管与 `desktop_media_gate` 并发序列化回归测试（Issue #87）。
//!
//! 覆盖：物理屏显式接管冲突、旧会话慢释放与新会话严格串行零 DXGI 重叠、
//! 免视频轻量工具连接不被互斥门阻塞、建泵期间被顶替直接回收不入活跃表。
//!
//! @author kongweiguang

#[path = "../common/exclusive_capture.rs"]
mod exclusive_capture;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use exclusive_capture::{
    ExclusiveCaptureTracker, ExclusiveMockCapturer, NoopInjector, NoopSystemControl, TEST_HEIGHT,
    TEST_WIDTH, physical_display_info,
};
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier, DisplayDescriptor,
    FileTransferService, HostSessionConfig, HostSessionOrchestrator, ShutdownDeadline,
    ViewerConnectOptions, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{PeerAddress, TransportEndpoint},
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    shared_peer::current_device_os,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SAME_ACCOUNT_HOST_TRUST_LABEL,
    SAME_ACCOUNT_MOBILE_TRUST_LABEL, StreamProfile, TrustRecord, VideoCodecKind,
};
use nndesk_infrastructure::SystemControlAdapter;
use nndesk_protocol::{ControlMessage, FEAT_SAME_ACCOUNT_TAKEOVER};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::TempDir;

fn physical_display_desc() -> DisplayDescriptor {
    DisplayDescriptor {
        id: 0,
        name: "Physical-Display-0".to_owned(),
        model_name: None,
        width: TEST_WIDTH,
        height: TEST_HEIGHT,
        refresh_hz: 30,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

fn h264_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

fn tool_only_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: Vec::new(),
        ..CodecCapabilities::default()
    }
}

fn connect_req(target: PeerAddress, name: &str, caps: CodecCapabilities) -> ViewerConnectRequest {
    ViewerConnectRequest {
        target,
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TrustedPeerKey,
        credential: b"trusted-peer".to_vec(),
        capabilities: caps,
        client_name: name.to_owned(),
        client_os: DeviceOs::Windows,
    }
}

fn new_viewer(
    ep: &Arc<IrohTransportEndpoint>,
    host_id: EndpointIdentity,
) -> ViewerSessionOrchestrator {
    ViewerSessionOrchestrator::new(
        Arc::clone(ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer")
}

struct DesktopTakeoverHarness {
    host_ep: Arc<IrohTransportEndpoint>,
    host_orch: Arc<HostSessionOrchestrator>,
    host_service: Arc<HostRuntimeService>,
    _temp: TempDir,
}

impl DesktopTakeoverHarness {
    async fn start(
        tracker: Arc<ExclusiveCaptureTracker>,
        trusted_peers: Vec<(EndpointIdentity, &str)>,
    ) -> Self {
        let temp = TempDir::new().expect("temp dir");
        let download_dir = temp.path().join("downloads");
        let host_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("bind"),
        );
        let mut policy = AccessPolicy::default();
        for (peer, label) in trusted_peers {
            policy.upsert_trust(TrustRecord {
                peer_endpoint: peer,
                display_name: label.to_owned(),
                granted_mode: AccessMode::FullControl,
                trusted_at: Utc::now(),
                expires_at: None,
                revoked: false,
            });
        }
        let host_orch = Arc::new(
            HostSessionOrchestrator::new(
                policy,
                HostSessionConfig {
                    host_name: "phys-host".to_owned(),
                    host_os: current_device_os(),
                    capabilities: h264_caps(),
                    displays: vec![physical_display_desc()],
                    default_profile: StreamProfile::balanced(),
                },
                Arc::new(DefaultHostAuthVerifier),
                None,
            )
            .expect("host orchestrator"),
        );
        let dl_for_resolver = download_dir.clone();
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
                NoopSystemControl,
            ))),
            audio_endpoint: None,
            sleep_inhibitor: None,
            terminal_port: None,
            displays: vec![physical_display_info("Physical-Display-0")],
            download_dir,
            download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(move |_, _| {
                let idx = tracker.acquire()?;
                if tracker.pause_on_create_index.load(Ordering::Acquire) == idx {
                    tracker.pause_entered.notify_waiters();
                    tracker.wait_pause_release();
                }
                Ok(Box::new(ExclusiveMockCapturer {
                    tracker: Arc::clone(&tracker),
                    frame_idx: 0,
                }))
            }),
            injector_builder: Arc::new(|_| Ok(Box::new(NoopInjector))),
            on_sessions_changed: None,
            encoder_override: None,
        };
        let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
        Self {
            host_ep,
            host_orch,
            host_service,
            _temp: temp,
        }
    }

    async fn shutdown(self) {
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));
        self.host_service.shutdown(sd).await.expect("host shutdown");
        self.host_ep
            .shutdown(sd.as_instant())
            .await
            .expect("host ep");
    }
}

/// 回归验证：物理屏跨对端接管触发冲突、慢释放期间串行等待零重叠、免视频工具连接不被阻塞。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_media_gate_serializes_takeover_and_never_blocks_tool_sessions() {
    let ep_a = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("A"),
    );
    let ep_b = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("B"),
    );
    let ep_tool = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("T"),
    );
    let tracker = ExclusiveCaptureTracker::new(400);
    let harness = DesktopTakeoverHarness::start(
        Arc::clone(&tracker),
        vec![
            (ep_a.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
            (ep_b.local_endpoint_id(), SAME_ACCOUNT_MOBILE_TRUST_LABEL),
            (ep_tool.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
        ],
    )
    .await;
    let host_id = harness.host_ep.local_endpoint_id();
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    let va = new_viewer(&ep_a, host_id.clone());
    va.connect(connect_req(host_addr.clone(), "PC-A", h264_caps()), sd)
        .await
        .expect("A ok");
    let wait_a = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 1 {
        assert!(Instant::now() < wait_a, "等待宿主登记会话 A 超时");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let rec_a = harness.host_orch.active_sessions()[0].clone();
    let _ = va
        .active_transport()
        .expect("t")
        .send_control(&ControlMessage::PeerCapabilitiesExt {
            feature_bits: nndesk_protocol::KNOWN_FEATURE_BITS | FEAT_SAME_ACCOUNT_TAKEOVER,
            hw_encode: false,
            capture_backend: String::new(),
        })
        .await;

    let vb_probe = new_viewer(&ep_b, host_id.clone());
    let probe_res = vb_probe
        .connect_with_options(
            connect_req(host_addr.clone(), "Phone-B", h264_caps()),
            ViewerConnectOptions::default(),
            sd,
        )
        .await;
    assert!(matches!(probe_res, Err(AppError::Conflict(_))));
    let conflict = vb_probe
        .last_takeover_conflict()
        .expect("must get takeover conflict");
    assert_eq!(conflict.holder_name, "PC-A");
    assert!(conflict.takeover_allowed);

    let _ = va
        .active_transport()
        .expect("raw_a")
        .close("abrupt close", Instant::now() + Duration::from_secs(2))
        .await;
    tokio::time::timeout(
        Duration::from_secs(3),
        tracker.first_drop_started.notified(),
    )
    .await
    .expect("A 必须开始回收旧采集器");

    let tool_start = Instant::now();
    let v_tool = new_viewer(&ep_tool, host_id.clone());
    let tool_addr = host_addr.clone();
    let tool_task = tokio::spawn(async move {
        v_tool
            .connect(connect_req(tool_addr, "Tool-C", tool_only_caps()), sd)
            .await
            .expect("tool session must not block on desktop_media_gate");
        (v_tool, tool_start.elapsed())
    });

    let vb = new_viewer(&ep_b, host_id);
    vb.connect_with_options(
        connect_req(host_addr, "Phone-B", h264_caps()),
        ViewerConnectOptions {
            force_takeover: true,
        },
        sd,
    )
    .await
    .expect("B must connect cleanly after A releases capturer");

    let (v_tool, tool_elapsed) = tool_task.await.expect("tool join");
    assert!(
        tool_elapsed < Duration::from_millis(320),
        "工具连接不应被阻塞：{tool_elapsed:?}"
    );
    assert!(
        !tracker.overlap_detected.load(Ordering::Acquire),
        "严禁 DXGI 并发重叠"
    );

    let wait_b = Instant::now() + Duration::from_secs(5);
    loop {
        let active = harness.host_orch.active_sessions();
        let has_b = active.iter().any(|r| {
            r.peer_endpoint == ep_b.local_endpoint_id() && r.session_id != rec_a.session_id
        });
        if has_b && harness.host_service.active_session_count().await == 2 {
            break;
        }
        assert!(Instant::now() < wait_b, "等待宿主登记会话 B 与工具会话超时");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _ = v_tool.disconnect("done", sd).await;
    let _ = vb.disconnect("done", sd).await;
    harness.shutdown().await;
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 0);
    let _ = ep_a.shutdown(sd.as_instant()).await;
    let _ = ep_b.shutdown(sd.as_instant()).await;
    let _ = ep_tool.shutdown(sd.as_instant()).await;
}

/// 回归验证：建泵期间被更新会话顶替时，写入 `active_sessions` 前复核归属并立即回收。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn superseded_session_during_spawn_pumps_is_shut_down_without_inserting() {
    let ep_a = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("A"),
    );
    let ep_b = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("B"),
    );
    let tracker = ExclusiveCaptureTracker::new(0);
    tracker.pause_on_create_index.store(0, Ordering::Release);
    let harness = DesktopTakeoverHarness::start(
        Arc::clone(&tracker),
        vec![
            (ep_a.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
            (ep_b.local_endpoint_id(), SAME_ACCOUNT_MOBILE_TRUST_LABEL),
        ],
    )
    .await;
    let host_id = harness.host_ep.local_endpoint_id();
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    let va = new_viewer(&ep_a, host_id.clone());
    let va_addr = host_addr.clone();
    let va_task = tokio::spawn(async move {
        let _ = va
            .connect(connect_req(va_addr, "Slow-A", h264_caps()), sd)
            .await;
        va
    });
    tokio::time::timeout(Duration::from_secs(5), tracker.pause_entered.notified())
        .await
        .expect("A 必须进入 capturer_builder");

    let vb = new_viewer(&ep_b, host_id);
    vb.connect_with_options(
        connect_req(host_addr, "Fast-B", h264_caps()),
        ViewerConnectOptions {
            force_takeover: true,
        },
        sd,
    )
    .await
    .expect("B 握手完成并顶替 A");
    assert_eq!(harness.host_orch.active_sessions().len(), 1);
    assert_eq!(
        harness.host_orch.active_sessions()[0].peer_endpoint,
        ep_b.local_endpoint_id()
    );
    tracker.release_pause();

    let va = va_task.await.expect("va join");
    let wait_b = Instant::now() + Duration::from_secs(5);
    while harness.host_service.active_session_count().await != 1
        || tracker.created_count.load(Ordering::Acquire) < 2
    {
        assert!(
            Instant::now() < wait_b,
            "等待被顶替的 A 回收完毕且 B 完成建泵"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(!tracker.overlap_detected.load(Ordering::Acquire));
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 1);

    let _ = va.disconnect("done", sd).await;
    let _ = vb.disconnect("done", sd).await;
    harness.shutdown().await;
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 0);
    let _ = ep_a.shutdown(sd.as_instant()).await;
    let _ = ep_b.shutdown(sd.as_instant()).await;
}
