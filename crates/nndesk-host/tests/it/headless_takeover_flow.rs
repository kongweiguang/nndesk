//! 无头宿主（`HeadlessHostRuntime`）普通物理屏接管与 `desktop_media_gate` 并发序列化回归测试（Issue #87）。
//!
//! 覆盖：物理屏冲突裁决、旧会话慢释放与新会话串行零 DXGI 重叠、
//! 免视频工具连接不被互斥门阻塞、建泵期间被顶替直接回收不入活跃表。
//!
//! @author kongweiguang

#[path = "../shared/exclusive_capture.rs"]
mod exclusive_capture;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use chrono::Utc;
use exclusive_capture::{
    ExclusiveCaptureTracker, ExclusiveMockCapturer, NoopInjector, NoopSystemControl,
    physical_display_info,
};
use nndesk_application::{
    AppError, AuthMethod, ShutdownDeadline, ViewerConnectOptions, ViewerConnectRequest,
    ViewerSessionOrchestrator,
    ports::transport::{PeerAddress, TransportEndpoint},
};
use nndesk_domain::{
    AccessMode, DeviceOs, EndpointIdentity, SAME_ACCOUNT_HOST_TRUST_LABEL,
    SAME_ACCOUNT_MOBILE_TRUST_LABEL, StreamProfile, TrustRecord, VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{DataDirLayout, MemoryMasterKeyProvider, SystemControlAdapter};
use nndesk_protocol::{CodecCapabilities, ControlMessage, FEAT_SAME_ACCOUNT_TAKEOVER};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let p = std::env::temp_dir().join(format!("nndesk-hl-87-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

async fn start_headless(
    root: &Path,
    tracker: Arc<ExclusiveCaptureTracker>,
    trusted: Vec<(EndpointIdentity, &str)>,
) -> Arc<HeadlessHostRuntime> {
    let layout = DataDirLayout::from_root(root.to_path_buf()).expect("create data dir layout");
    let capturer_factory: CapturerFactoryFn = Arc::new(move |_, _| {
        let idx = tracker.acquire()?;
        if tracker.pause_on_create_index.load(Ordering::Acquire) == idx {
            tracker.pause_entered.notify_waiters();
            tracker.wait_pause_release();
        }
        Ok(Box::new(ExclusiveMockCapturer {
            tracker: Arc::clone(&tracker),
            frame_idx: 0,
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(NoopInjector)));
    let mut config = HeadlessHostConfig::production(layout, true);
    config.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    config.system_control = Some(SystemControlAdapter::with_backend(Arc::new(
        NoopSystemControl,
    )));
    config.displays_override = Some(vec![physical_display_info("Headless-Physical-0")]);
    config.capturer_factory = Some(capturer_factory);
    config.injector_factory = Some(injector_factory);
    config.prefer_hardware_encoder = false;
    config.prefer_vram_zero_copy = false;
    config.enable_audio_capture = false;
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start headless host");
    let mut policy = host.orchestrator().access_policy();
    for (peer, label) in trusted {
        policy.upsert_trust(TrustRecord {
            peer_endpoint: peer,
            display_name: label.to_owned(),
            granted_mode: AccessMode::FullControl,
            trusted_at: Utc::now(),
            expires_at: None,
            revoked: false,
        });
    }
    host.orchestrator()
        .update_access_policy(policy)
        .expect("update access policy");
    host
}

/// 回归验证（无头宿主）：旧桌面会话释放采集器期间新桌面会话严格串行等待，且工具连接不被阻塞。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_desktop_media_gate_serializes_takeover_and_allows_tool_sessions() {
    let dir = TempDirGuard::new("gate");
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
    let host = start_headless(
        dir.path(),
        Arc::clone(&tracker),
        vec![
            (ep_a.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
            (ep_b.local_endpoint_id(), SAME_ACCOUNT_MOBILE_TRUST_LABEL),
            (ep_tool.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
        ],
    )
    .await;
    let host_id = host.local_endpoint_id();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    let va = new_viewer(&ep_a, host_id.clone());
    va.connect(
        connect_req(host_addr.clone(), "Headless-PC-A", h264_caps()),
        sd,
    )
    .await
    .expect("A ok");
    let wait_a = Instant::now() + Duration::from_secs(5);
    while host.active_session_count().await != 1 {
        assert!(Instant::now() < wait_a, "等待无头宿主登记会话 A 超时");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let rec_a = host.orchestrator().active_sessions()[0].clone();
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
            connect_req(host_addr.clone(), "Headless-Phone-B", h264_caps()),
            ViewerConnectOptions::default(),
            sd,
        )
        .await;
    assert!(matches!(probe_res, Err(AppError::Conflict(_))));
    assert!(
        vb_probe
            .last_takeover_conflict()
            .expect("conflict")
            .takeover_allowed
    );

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
            .connect(
                connect_req(tool_addr, "Headless-Tool", tool_only_caps()),
                sd,
            )
            .await
            .expect("tool session must not block on desktop_media_gate");
        (v_tool, tool_start.elapsed())
    });

    let vb = new_viewer(&ep_b, host_id);
    vb.connect_with_options(
        connect_req(host_addr, "Headless-Phone-B", h264_caps()),
        ViewerConnectOptions {
            force_takeover: true,
        },
        sd,
    )
    .await
    .expect("B connected");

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
        let active = host.orchestrator().active_sessions();
        let has_b = active.iter().any(|r| {
            r.peer_endpoint == ep_b.local_endpoint_id() && r.session_id != rec_a.session_id
        });
        if has_b && host.active_session_count().await == 2 {
            break;
        }
        assert!(
            Instant::now() < wait_b,
            "等待无头宿主登记会话 B 与工具会话超时"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _ = v_tool.disconnect("done", sd).await;
    let _ = vb.disconnect("done", sd).await;
    host.shutdown(sd).await.expect("host shutdown");
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 0);
    let _ = ep_a.shutdown(sd.as_instant()).await;
    let _ = ep_b.shutdown(sd.as_instant()).await;
    let _ = ep_tool.shutdown(sd.as_instant()).await;
}

/// 回归验证（无头宿主）：建泵期间被顶替的会话在插入 `active_sessions` 前被立即关闭回收。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_superseded_session_during_spawn_pumps_is_shut_down() {
    let dir = TempDirGuard::new("superseded");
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
    let host = start_headless(
        dir.path(),
        Arc::clone(&tracker),
        vec![
            (ep_a.local_endpoint_id(), SAME_ACCOUNT_HOST_TRUST_LABEL),
            (ep_b.local_endpoint_id(), SAME_ACCOUNT_MOBILE_TRUST_LABEL),
        ],
    )
    .await;
    let host_id = host.local_endpoint_id();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    let va = new_viewer(&ep_a, host_id.clone());
    let va_addr = host_addr.clone();
    let va_task = tokio::spawn(async move {
        let _ = va
            .connect(connect_req(va_addr, "Headless-Slow-A", h264_caps()), sd)
            .await;
        va
    });
    tokio::time::timeout(Duration::from_secs(5), tracker.pause_entered.notified())
        .await
        .expect("A 必须进入 capturer_factory");

    let vb = new_viewer(&ep_b, host_id);
    vb.connect_with_options(
        connect_req(host_addr, "Headless-Fast-B", h264_caps()),
        ViewerConnectOptions {
            force_takeover: true,
        },
        sd,
    )
    .await
    .expect("B 握手完成并顶替 A");
    assert_eq!(host.orchestrator().active_sessions().len(), 1);
    assert_eq!(
        host.orchestrator().active_sessions()[0].peer_endpoint,
        ep_b.local_endpoint_id()
    );
    tracker.release_pause();

    let va = va_task.await.expect("va join");
    let wait_b = Instant::now() + Duration::from_secs(5);
    while host.active_session_count().await != 1
        || tracker.created_count.load(Ordering::Acquire) < 2
    {
        assert!(Instant::now() < wait_b, "等待无头宿主回收 A 并登记 B");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(!tracker.overlap_detected.load(Ordering::Acquire));
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 1);

    let _ = va.disconnect("done", sd).await;
    let _ = vb.disconnect("done", sd).await;
    host.shutdown(sd).await.expect("host shutdown");
    assert_eq!(tracker.live_count.load(Ordering::Acquire), 0);
    let _ = ep_a.shutdown(sd.as_instant()).await;
    let _ = ep_b.shutdown(sd.as_instant()).await;
}
