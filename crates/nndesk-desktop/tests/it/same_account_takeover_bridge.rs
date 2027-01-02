//! 桌面端 `LiveViewerSession` 与 `DesktopSessionBridge` 同账号接管桥接回归测试（Issue #74）：
//! 1. 常规建链遭遇 `SessionTakeoverConflict` 后，会话与桥接层均可读出结构化冲突且绝不隐式发送 `SessionTakeoverRequest`；
//! 2. 普通重连（`reconnect_and_restart` / `bridge.reconnect()`）保持 `force_takeover = false`，绝不隐式抢占；
//! 3. 显式接管（`reconnect_and_takeover` / `bridge.reconnect_with_takeover()`）发送
//!    `SessionTakeoverRequest { force_replace_desktop: true }`、成功进入 `Streaming` 并清零 `last_takeover_conflict()`。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, BulkFrame, CodecCapabilities, ControlMessage,
    DisplayDescriptor, FileTransferService, HostPlatformCapabilities, SessionTakeoverConflict,
    ShutdownDeadline, StreamNegotiation, ViewerConnectRequest,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
        RelayPolicy, TransportEndpoint,
    },
};
use nndesk_desktop::{
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity, SessionPhase,
    StreamProfile, TransportPathKind, VideoCodecKind,
};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_ui::SessionCommandBridge;
use tempfile::TempDir;
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// 单次握手尝试在模拟主机侧观测到的控制消息记录。
#[derive(Clone, Debug, Default)]
struct ObservedHandshakeAttempt {
    takeover_requests: Vec<bool>,
}

/// 内存四平面成对传输（仅覆盖桌面端接管握手与流保持所需通道，零真实网络或硬件编解码依赖）。
struct InMemoryPeerTransport {
    remote_id: EndpointIdentity,
    ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    ctrl_rx: AsyncMutex<mpsc::UnboundedReceiver<ControlMessage>>,
    dgram_tx: mpsc::UnboundedSender<DatagramPacket>,
    dgram_rx: AsyncMutex<mpsc::UnboundedReceiver<DatagramPacket>>,
    video_tx: mpsc::UnboundedSender<IncomingVideoFrame>,
    video_rx: AsyncMutex<mpsc::UnboundedReceiver<IncomingVideoFrame>>,
    bulk_tx: mpsc::UnboundedSender<(BulkChannelKind, Box<dyn BulkStream>)>,
    bulk_rx: AsyncMutex<mpsc::UnboundedReceiver<(BulkChannelKind, Box<dyn BulkStream>)>>,
    closed: AtomicBool,
    closed_token: CancellationToken,
}

impl InMemoryPeerTransport {
    /// 创建主控端与模拟主机成对内存传输，并返回粘性关闭令牌（`CancellationToken`）以避免 `close()` 先于等待导致的丢唤醒。
    fn pair(
        viewer_id: EndpointIdentity,
        host_id: EndpointIdentity,
    ) -> (Self, Self, CancellationToken) {
        let (c_a_tx, c_b_rx) = mpsc::unbounded_channel();
        let (c_b_tx, c_a_rx) = mpsc::unbounded_channel();
        let (d_a_tx, d_b_rx) = mpsc::unbounded_channel();
        let (d_b_tx, d_a_rx) = mpsc::unbounded_channel();
        let (v_a_tx, v_b_rx) = mpsc::unbounded_channel();
        let (v_b_tx, v_a_rx) = mpsc::unbounded_channel();
        let (b_a_tx, b_b_rx) = mpsc::unbounded_channel();
        let (b_b_tx, b_a_rx) = mpsc::unbounded_channel();
        let closed_token = CancellationToken::new();

        let viewer = Self {
            remote_id: host_id,
            ctrl_tx: c_a_tx,
            ctrl_rx: AsyncMutex::new(c_a_rx),
            dgram_tx: d_a_tx,
            dgram_rx: AsyncMutex::new(d_a_rx),
            video_tx: v_a_tx,
            video_rx: AsyncMutex::new(v_a_rx),
            bulk_tx: b_a_tx,
            bulk_rx: AsyncMutex::new(b_a_rx),
            closed: AtomicBool::new(false),
            closed_token: closed_token.clone(),
        };
        let host = Self {
            remote_id: viewer_id,
            ctrl_tx: c_b_tx,
            ctrl_rx: AsyncMutex::new(c_b_rx),
            dgram_tx: d_b_tx,
            dgram_rx: AsyncMutex::new(d_b_rx),
            video_tx: v_b_tx,
            video_rx: AsyncMutex::new(v_b_rx),
            bulk_tx: b_b_tx,
            bulk_rx: AsyncMutex::new(b_b_rx),
            closed: AtomicBool::new(false),
            closed_token: closed_token.clone(),
        };
        (viewer, host, closed_token)
    }
}

/// 空批量流实现（满足 `PeerTransport` Trait 约束，本测试仅涉及 Plane 0 控制握手）。
struct NoopBulkStream;

#[async_trait]
impl BulkStream for NoopBulkStream {
    async fn send_frame(&self, _frame: &BulkFrame) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(None)
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

#[async_trait]
impl PeerTransport for InMemoryPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            path_kind: TransportPathKind::DirectLan,
            rtt_ms: 1,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 10_000,
            rx_bitrate_kbps: 10_000,
            remote_addr: None,
            p2p_upgrade_phase: Default::default(),
            p2p_diagnostics: String::new(),
        }
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.ctrl_tx
            .send(message.clone())
            .map_err(|_| AppError::Transport("control peer dropped".to_owned()))
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        let mut rx = self.ctrl_rx.lock().await;
        tokio::select! {
            biased;
            _ = self.closed_token.cancelled() => Ok(None),
            msg = rx.recv() => Ok(msg),
        }
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.dgram_tx
            .send(packet.clone())
            .map_err(|_| AppError::Transport("datagram peer dropped".to_owned()))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        let mut rx = self.dgram_rx.lock().await;
        tokio::select! {
            biased;
            _ = self.closed_token.cancelled() => Ok(None),
            msg = rx.recv() => Ok(msg),
        }
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.video_tx
            .send(IncomingVideoFrame {
                header: *header,
                payload: payload.to_vec(),
            })
            .map_err(|_| AppError::Transport("video peer dropped".to_owned()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        let mut rx = self.video_rx.lock().await;
        tokio::select! {
            biased;
            _ = self.closed_token.cancelled() => Ok(None),
            msg = rx.recv() => Ok(msg),
        }
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let _ = self.bulk_tx.send((kind, Box::new(NoopBulkStream)));
        Ok(Box::new(NoopBulkStream))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut rx = self.bulk_rx.lock().await;
        tokio::select! {
            biased;
            _ = self.closed_token.cancelled() => Ok(None),
            msg = rx.recv() => Ok(msg),
        }
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Release);
        self.closed_token.cancel();
        Ok(())
    }
}

/// 模拟被控端接管冲突行为的内存 `TransportEndpoint`：
/// 未收到 `SessionTakeoverRequest { force_replace_desktop: true }` 前一律返回指定 `SessionTakeoverConflict`，
/// 收到显式接管请求后放行完成协商并保持传输通道存活直至主控端关闭。
struct TakeoverMockHostEndpoint {
    viewer_id: EndpointIdentity,
    host_id: EndpointIdentity,
    conflict: SessionTakeoverConflict,
    attempts: Arc<Mutex<Vec<ObservedHandshakeAttempt>>>,
    host_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl TakeoverMockHostEndpoint {
    /// 创建绑定到指定占用冲突载荷的模拟主机端点。
    fn new(
        viewer_id: EndpointIdentity,
        host_id: EndpointIdentity,
        conflict: SessionTakeoverConflict,
    ) -> Self {
        Self {
            viewer_id,
            host_id,
            conflict,
            attempts: Arc::new(Mutex::new(Vec::new())),
            host_tasks: Mutex::new(Vec::new()),
        }
    }

    /// 拷贝返回迄今已完成的全部握手尝试记录，供测试断言 `SessionTakeoverRequest` 发送与否。
    fn attempts(&self) -> Vec<ObservedHandshakeAttempt> {
        self.attempts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 有界等待全部模拟主机握手后台任务退出，验证断开会话后零后台任务泄漏。
    async fn join_mock_hosts(&self) {
        let tasks = std::mem::take(&mut *self.host_tasks.lock().unwrap_or_else(|p| p.into_inner()));
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("等待模拟主机后台任务退出超时")
                .expect("模拟主机后台任务不得 panic");
        }
    }
}

#[async_trait]
impl TransportEndpoint for TakeoverMockHostEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.viewer_id.clone()
    }

    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        _target: PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let (viewer_t, host_t, closed_token) =
            InMemoryPeerTransport::pair(self.viewer_id.clone(), self.host_id.clone());
        let conflict = self.conflict.clone();
        let attempts = Arc::clone(&self.attempts);
        let handle = tokio::spawn(async move {
            run_mock_host_handshake(host_t, conflict, attempts, closed_token).await;
        });
        self.host_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(handle);
        Ok(Box::new(viewer_t))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport(
            "TakeoverMockHostEndpoint 不支持 accept".to_owned(),
        ))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 在后台模拟单次被控端握手协议流：
/// 鉴权通过后收集 `UpdateProfile` 之前到达的全部控制帧，按是否收到 `force_replace_desktop = true`
/// 决定返回结构化 `SessionTakeoverConflict` 或放行进入 `Streaming`。
async fn run_mock_host_handshake(
    host_t: InMemoryPeerTransport,
    conflict: SessionTakeoverConflict,
    attempts: Arc<Mutex<Vec<ObservedHandshakeAttempt>>>,
    closed_token: CancellationToken,
) {
    let Ok(Some(ControlMessage::Hello(_))) = host_t.recv_control().await else {
        return;
    };
    if host_t
        .send_control(&ControlMessage::AuthChallenge {
            nonce: [0x24; 32],
            methods: vec![AuthMethod::TrustedPeerKey],
        })
        .await
        .is_err()
    {
        return;
    }
    let Ok(Some(ControlMessage::AuthResponse(_))) = host_t.recv_control().await else {
        return;
    };
    if host_t
        .send_control(&ControlMessage::AuthResult {
            accepted: true,
            granted_mode: AccessMode::FullControl,
            reason: None,
        })
        .await
        .is_err()
    {
        return;
    }

    let mut observed = ObservedHandshakeAttempt::default();
    while let Ok(Some(msg)) = host_t.recv_control().await {
        match msg {
            ControlMessage::SessionTakeoverRequest {
                force_replace_desktop,
            } => {
                observed.takeover_requests.push(force_replace_desktop);
            }
            ControlMessage::UpdateProfile(_) => break,
            _ => {}
        }
    }

    let granted_takeover = observed.takeover_requests.contains(&true);
    attempts
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(observed);

    if !granted_takeover {
        let _ = host_t
            .send_control(&ControlMessage::SessionTakeoverConflict(conflict))
            .await;
        return;
    }

    let display = DisplayDescriptor {
        id: 0,
        name: "Primary".to_owned(),
        model_name: None,
        width: 1280,
        height: 720,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    };
    let _ = host_t
        .send_control(&ControlMessage::HostInfo {
            host_os: DeviceOs::Windows,
            host_name: "Home-Desktop".to_owned(),
            capabilities: HostPlatformCapabilities::default(),
        })
        .await;
    let _ = host_t
        .send_control(&ControlMessage::DisplayTopology(vec![display]))
        .await;
    let _ = host_t
        .send_control(&ControlMessage::NegotiateStream(StreamNegotiation {
            display_id: 0,
            selected_codec: VideoCodecKind::H264,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            width: 1280,
            height: 720,
            target_fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_enabled: false,
            true_opus_enabled: false,
            adjustment_reasons: Vec::new(),
        }))
        .await;

    // 保持对端控制通道存活，直到主控端显式关闭会话，避免接收泵在断言前将流标为断线。
    closed_token.cancelled().await;
}

/// 构造仅启用软编 H.264 能力的桌面连接会话与桥接句柄，确保测试无硬件编解码器争用。
fn create_viewer_and_bridge(
    endpoint: Arc<TakeoverMockHostEndpoint>,
    host_id: EndpointIdentity,
    diagnostics_dir: std::path::PathBuf,
) -> (Arc<LiveViewerSession>, Arc<DesktopSessionBridge>) {
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];
    caps.supports_yuv444 = false;
    caps.supports_hdr10 = false;
    caps.supports_opus_audio = false;

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "Home-Desktop".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: endpoint as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: PeerAddress::from_endpoint(host_id),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"same-account-trusted".to_vec(),
            capabilities: caps,
            client_name: "My-Laptop".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir,
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create LiveViewerSession");
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    (viewer, bridge)
}

/// 确定性轮询等待条件满足（仅让渡调度，零固定 sleep），超时立即携带诊断信息失败。
async fn wait_until(timeout: Duration, description: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        assert!(Instant::now() < deadline, "等待条件超时：{description}");
        tokio::task::yield_now().await;
    }
}

/// 回归验证（`LiveViewerSession` 直调路径）：
/// 1. 常规 `connect_and_start` 遇到冲突后，`viewer` 与 `bridge` 均可读出结构化冲突，且主机未收到 `SessionTakeoverRequest`；
/// 2. 普通 `reconnect_and_restart` 仍保持 `force_takeover = false`，绝不发送 `SessionTakeoverRequest`；
/// 3. 显式 `reconnect_and_takeover` 发送 `SessionTakeoverRequest { force_replace_desktop: true }`、进入 `Streaming` 并清零冲突。
#[tokio::test]
async fn live_viewer_session_conflict_ordinary_reconnect_and_explicit_takeover() {
    let temp = TempDir::new().expect("temp dir");
    let viewer_id = EndpointIdentity::parse("desktop-takeover-viewer-direct").expect("viewer id");
    let host_id = EndpointIdentity::parse("desktop-takeover-host-direct").expect("host id");
    let expected_conflict = SessionTakeoverConflict {
        holder_name: "Office-PC".to_owned(),
        takeover_allowed: true,
        reason: "SessionConflict { active_kind: Desktop }".to_owned(),
    };
    let endpoint = Arc::new(TakeoverMockHostEndpoint::new(
        viewer_id,
        host_id.clone(),
        expected_conflict.clone(),
    ));
    let (viewer, bridge) =
        create_viewer_and_bridge(Arc::clone(&endpoint), host_id, temp.path().to_path_buf());
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    // 1. 常规建链遇到冲突：双层可读出结构化冲突，主机未收到 SessionTakeoverRequest。
    let err = viewer
        .connect_and_start(deadline)
        .await
        .expect_err("initial connect must fail with takeover conflict");
    assert!(
        matches!(err, AppError::Conflict(_)),
        "期望返回 Conflict，实际：{err:?}"
    );
    assert_eq!(viewer.snapshot().phase, SessionPhase::Failed);
    assert_eq!(
        viewer.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );
    assert_eq!(
        bridge.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );
    let attempts = endpoint.attempts();
    assert_eq!(attempts.len(), 1);
    assert!(
        attempts[0].takeover_requests.is_empty(),
        "常规建链绝不能发送 SessionTakeoverRequest：{attempts:?}"
    );

    // 2. 普通 reconnect_and_restart 绝不发送 SessionTakeoverRequest（保持 force_takeover = false）。
    let retry_err = viewer
        .reconnect_and_restart("ordinary retry", deadline)
        .await
        .expect_err("ordinary reconnect must still hit conflict without takeover");
    assert!(matches!(retry_err, AppError::Conflict(_)));
    assert_eq!(viewer.snapshot().phase, SessionPhase::Failed);
    assert_eq!(
        viewer.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );
    assert_eq!(bridge.last_takeover_conflict(), Some(expected_conflict));
    let attempts = endpoint.attempts();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts[1].takeover_requests.is_empty(),
        "普通 reconnect_and_restart 绝不能发送 SessionTakeoverRequest：{attempts:?}"
    );

    // 3. 显式 reconnect_and_takeover 发送 SessionTakeoverRequest { force_replace_desktop: true } 并清零冲突。
    let streaming = viewer
        .reconnect_and_takeover("user confirmed takeover", deadline)
        .await
        .expect("explicit takeover must succeed");
    assert_eq!(streaming.phase, SessionPhase::Streaming);
    assert_eq!(viewer.snapshot().phase, SessionPhase::Streaming);
    assert!(
        viewer.last_takeover_conflict().is_none(),
        "接管成功后 LiveViewerSession::last_takeover_conflict 必须已清零"
    );
    assert!(
        bridge.last_takeover_conflict().is_none(),
        "接管成功后 DesktopSessionBridge::last_takeover_conflict 必须已清零"
    );
    let attempts = endpoint.attempts();
    assert_eq!(attempts.len(), 3);
    assert_eq!(
        attempts[2].takeover_requests,
        vec![true],
        "显式接管必须发送 SessionTakeoverRequest {{ force_replace_desktop: true }}"
    );

    drop(bridge);
    viewer
        .disconnect_and_stop("test cleanup", deadline)
        .await
        .expect("clean disconnect");
    endpoint.join_mock_hosts().await;
}

/// 回归验证（`DesktopSessionBridge` UI 命令桥接路径）：
/// 经 `SessionCommandBridge::reconnect()` 触发普通重连绝不发送接管请求；
/// 经 `SessionCommandBridge::reconnect_with_takeover()` 触发显式接管后进入 `Streaming` 且清空冲突状态。
#[tokio::test]
async fn desktop_session_bridge_reconnect_and_reconnect_with_takeover_preserve_explicit_boundary() {
    let temp = TempDir::new().expect("temp dir");
    let viewer_id = EndpointIdentity::parse("desktop-takeover-viewer-bridge").expect("viewer id");
    let host_id = EndpointIdentity::parse("desktop-takeover-host-bridge").expect("host id");
    let expected_conflict = SessionTakeoverConflict {
        holder_name: "Office-PC".to_owned(),
        takeover_allowed: true,
        reason: "SessionConflict { active_kind: Desktop }".to_owned(),
    };
    let endpoint = Arc::new(TakeoverMockHostEndpoint::new(
        viewer_id,
        host_id.clone(),
        expected_conflict.clone(),
    ));
    let (viewer, bridge) =
        create_viewer_and_bridge(Arc::clone(&endpoint), host_id, temp.path().to_path_buf());
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));

    // 1. 常规建链撞上占用冲突，验证桥接层可读出完整结构化冲突。
    assert!(matches!(
        viewer.connect_and_start(deadline).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        viewer.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );
    assert_eq!(
        bridge.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );

    // 2. 通过 DesktopSessionBridge::reconnect() 发起普通重连：主机不得收到 SessionTakeoverRequest。
    bridge.reconnect().expect("bridge reconnect dispatch");
    let mut reconnect_error = None;
    wait_until(
        Duration::from_secs(5),
        "bridge.reconnect() 完成第 2 次冲突握手并写回错误槽",
        || {
            if let Some(err) = bridge.take_reconnect_error() {
                reconnect_error = Some(err);
                true
            } else {
                false
            }
        },
    )
    .await;
    assert!(
        reconnect_error.is_some(),
        "普通重连撞上冲突应回填 reconnect_error 通知 UI 结束加载态"
    );
    assert_eq!(viewer.snapshot().phase, SessionPhase::Failed);
    assert_eq!(
        viewer.last_takeover_conflict(),
        Some(expected_conflict.clone())
    );
    assert_eq!(bridge.last_takeover_conflict(), Some(expected_conflict));
    let attempts = endpoint.attempts();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts[1].takeover_requests.is_empty(),
        "bridge.reconnect() 绝不能发送 SessionTakeoverRequest：{attempts:?}"
    );

    // 3. 通过 DesktopSessionBridge::reconnect_with_takeover() 发起显式接管：成功进入 Streaming 且清零冲突。
    bridge
        .reconnect_with_takeover()
        .expect("bridge reconnect_with_takeover dispatch");
    wait_until(
        Duration::from_secs(5),
        "bridge.reconnect_with_takeover() 进入 Streaming",
        || viewer.snapshot().phase == SessionPhase::Streaming,
    )
    .await;
    assert!(
        viewer.last_takeover_conflict().is_none(),
        "桥接显式接管成功后 LiveViewerSession::last_takeover_conflict 必须清零"
    );
    assert!(
        bridge.last_takeover_conflict().is_none(),
        "桥接显式接管成功后 DesktopSessionBridge::last_takeover_conflict 必须清零"
    );
    assert!(bridge.take_reconnect_error().is_none());
    let attempts = endpoint.attempts();
    assert_eq!(attempts.len(), 3);
    assert_eq!(
        attempts[2].takeover_requests,
        vec![true],
        "bridge.reconnect_with_takeover() 必须发送 SessionTakeoverRequest {{ force_replace_desktop: true }}"
    );

    drop(bridge);
    viewer
        .disconnect_and_stop("bridge test cleanup", deadline)
        .await
        .expect("clean disconnect");
    endpoint.join_mock_hosts().await;
}
