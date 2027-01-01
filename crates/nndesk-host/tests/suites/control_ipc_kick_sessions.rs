//! 系统服务控制面 `KickSession` / `KickAllSessions` 真实错误传播与资源回收回归测试：
//! 覆盖单路撤权失败、部分失败仍继续断开其余会话，以及全部成功三条路径。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ReliableInputEvent, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, SessionId, StreamProfile, VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    control_ipc::execute_control_request,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{
    DataDirLayout, HostServiceRequest, HostServiceResponse, MemoryMasterKeyProvider,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::tempdir;

use super::CONTROL_IPC_TEST_LOCK;

const TEST_VERSION_WIDTH: u32 = 320;
const TEST_VERSION_HEIGHT: u32 = 240;

/// 固定单物理屏拓扑，确保无头会话在隔离环境下稳定启动媒体泵。
fn test_displays() -> Vec<DisplayInfo> {
    vec![DisplayInfo {
        id: 0,
        name: "Host-0".to_string(),
        model_name: None,
        width: TEST_VERSION_WIDTH,
        height: TEST_VERSION_HEIGHT,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]
}

/// 零副作用合成采集器，持续输出可编码帧以避免测试依赖真实桌面采集。
struct SyntheticCapturer {
    display_id: u16,
    seq: u32,
}

impl ScreenCapturer for SyntheticCapturer {
    /// 返回固定单屏拓扑，满足会话启动时的显示列表查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(test_displays())
    }

    /// 单屏夹具忽略切屏请求，始终采集显示器 0。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 生成逐帧变化的 BGRA 数据，驱动编码器与无头会话泵稳定运行。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_VERSION_WIDTH * 4;
        let shade = (self.seq.wrapping_mul(13) & 0x7f) as u8;
        self.seq = self.seq.wrapping_add(1);
        let mut data = vec![0u8; (stride * TEST_VERSION_HEIGHT) as usize];
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = shade;
            px[1] = 120;
            px[2] = 200;
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_VERSION_WIDTH,
            height: TEST_VERSION_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 空副作用输入注入器，避免测试向宿主机注入真实键鼠事件。
struct NoopInjector;

impl InputInjector for NoopInjector {
    /// 忽略可靠输入事件，保持测试无系统副作用。
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略绝对鼠标移动，避免触碰真实光标。
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略相对鼠标位移，保持测试隔离。
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略修饰键释放，避免改变宿主机键盘状态。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 可控虚拟显示器端口：按开关决定还原拓扑是否失败，用于确定性触发撤权错误。
struct ControlledVirtualDisplayPort {
    next_id: AtomicU16,
    fail_restore: AtomicBool,
}

impl ControlledVirtualDisplayPort {
    /// 构造指定还原失败行为的虚拟显示器替身。
    fn new(fail_restore: bool) -> Self {
        Self {
            next_id: AtomicU16::new(1),
            fail_restore: AtomicBool::new(fail_restore),
        }
    }
}

impl VirtualDisplayPort for ControlledVirtualDisplayPort {
    /// 返回唯一编号与令牌的合成虚拟屏句柄，避免与物理屏编号冲突。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        Ok(VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!("mock-vdd-{id}"),
        ))
    }

    /// 根据测试开关返回还原成功或注入明确错误，模拟真实拓扑恢复失败。
    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        if self.fail_restore.load(Ordering::SeqCst) {
            Err(AppError::Internal("模拟虚拟显示拓扑恢复失败".to_string()))
        } else {
            Ok(())
        }
    }

    /// 整机还原不注入错误，避免清理阶段干扰用例断言。
    fn restore_all(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 启动隔离的无头系统服务被控端，使用合成采集与可控虚拟屏端口。
async fn start_service_host(
    fail_restore: bool,
) -> (
    tempfile::TempDir,
    Arc<HeadlessHostRuntime>,
    Arc<ControlledVirtualDisplayPort>,
) {
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vdd = Arc::new(ControlledVirtualDisplayPort::new(fail_restore));
    let capturer_factory: CapturerFactoryFn =
        Arc::new(|display_id, _| Ok(Box::new(SyntheticCapturer { display_id, seq: 0 })));
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(NoopInjector)));

    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(test_displays());
    cfg.prefer_hardware_encoder = false;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.virtual_display = Some(Arc::clone(&vdd) as Arc<dyn VirtualDisplayPort>);
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start headless host");
    (dir, host, vdd)
}

/// 将底层传输端点固定为 `ConnectionPurpose::StandaloneApp`，供同对端与桌面会话合法并存（#87）。
/// `HeadlessHostRuntime` 仅在 Windows 交互式桌面会话上宣告 `APP_PROTOCOL_ALPN`，故仅在 Windows 启用。
#[cfg(windows)]
struct StandaloneEndpointAdapter(Arc<IrohTransportEndpoint>);

#[cfg(windows)]
#[async_trait::async_trait]
impl TransportEndpoint for StandaloneEndpointAdapter {
    fn local_endpoint_id(&self) -> nndesk_domain::EndpointIdentity {
        self.0.local_endpoint_id()
    }

    async fn connect(
        &self,
        target: nndesk_transport::PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        self.0
            .connect_with_purpose(
                target,
                nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp,
                deadline,
            )
            .await
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        self.0.accept().await
    }

    async fn apply_relay_policy(
        &self,
        policy: nndesk_transport::RelayPolicy,
    ) -> Result<(), AppError> {
        self.0.apply_relay_policy(policy).await
    }

    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        self.0.shutdown(deadline).await
    }
}

/// 建立一条真实环回 FullControl 主控端连接并返回端点、编排器与活跃控制传输。
async fn connect_viewer(
    host: &Arc<HeadlessHostRuntime>,
) -> (
    Arc<IrohTransportEndpoint>,
    ViewerSessionOrchestrator,
    Arc<dyn PeerTransport>,
) {
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let (orch, transport) =
        connect_viewer_on_endpoint(host, Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>)
            .await;
    (viewer_ep, orch, transport)
}

/// 在复用端点上建立同对端 `StandaloneApp` 交互会话，验证 #87 下合法双交互会话批量断开。
#[cfg(windows)]
async fn connect_standalone_viewer(
    host: &Arc<HeadlessHostRuntime>,
    viewer_ep: &Arc<IrohTransportEndpoint>,
) -> (ViewerSessionOrchestrator, Arc<dyn PeerTransport>) {
    connect_viewer_on_endpoint(
        host,
        Arc::new(StandaloneEndpointAdapter(Arc::clone(viewer_ep))) as Arc<dyn TransportEndpoint>,
    )
    .await
}

/// 使用指定传输端点向无头被控端完成 FullControl 环回握手。
async fn connect_viewer_on_endpoint(
    host: &Arc<HeadlessHostRuntime>,
    endpoint: Arc<dyn TransportEndpoint>,
) -> (ViewerSessionOrchestrator, Arc<dyn PeerTransport>) {
    let pin = host.initial_pin().to_string();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let viewer_orch = ViewerSessionOrchestrator::new(
        endpoint,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    profile.chroma = ChromaSubsampling::Yuv420;
    profile.color_depth = ColorDepth::Bit8;
    let capabilities = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    };
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities,
                client_name: "ctrl-kick-test-viewer".to_string(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(8)),
        )
        .await
        .expect("connect viewer");
    let transport = viewer_orch
        .active_transport()
        .expect("active viewer transport");
    (viewer_orch, transport)
}

/// 等待指定数量的入站会话与媒体泵均已登记，避免控制消息或撤权早于泵启动产生竞态。
async fn wait_for_active_sessions(
    host: &Arc<HeadlessHostRuntime>,
    expected: usize,
) -> Vec<SessionId> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let records = host.orchestrator().active_sessions();
        if records.len() == expected && host.active_session_count().await == expected {
            return records
                .into_iter()
                .map(|record| record.session_id)
                .collect();
        }
        assert!(
            Instant::now() < deadline,
            "等待 {expected} 个活跃入站会话超时：orchestrator={} pumps={}",
            records.len(),
            host.active_session_count().await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 通过真实控制流请求挂载虚拟显示器，并等待归属句柄进入会话槽位。
async fn attach_virtual_display(
    host: &Arc<HeadlessHostRuntime>,
    transport: &Arc<dyn PeerTransport>,
    session_id: SessionId,
) {
    transport
        .send_control(&ControlMessage::RequestVirtualDisplay {
            width: 640,
            height: 480,
            refresh_hz: 60,
            make_primary: false,
        })
        .await
        .expect("send RequestVirtualDisplay");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !host
            .orchestrator()
            .session_virtual_displays(session_id)
            .is_empty()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待会话 {session_id} 挂载虚拟显示器超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 释放双端连接与宿主后台任务，防止测试结束后残留媒体线程。
async fn cleanup_host(
    host: Arc<HeadlessHostRuntime>,
    viewer_eps: Vec<Arc<IrohTransportEndpoint>>,
    viewers: Vec<ViewerSessionOrchestrator>,
) {
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    for viewer in viewers {
        let _ = viewer.disconnect("test done", deadline).await;
    }
    let _ = host.shutdown(deadline).await;
    for endpoint in viewer_eps {
        let _ = endpoint.shutdown(deadline.as_instant()).await;
    }
}

/// 单路 KickSession 遇到编排器撤权/拓扑恢复失败时必须返回 IPC 错误并完成资源回收。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_kick_session_propagates_revoke_failure_and_reclaims() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let (_dir, host, _vdd) = start_service_host(true).await;
    let (viewer_ep, viewer_orch, transport) = connect_viewer(&host).await;
    let sids = wait_for_active_sessions(&host, 1).await;
    let sid = sids[0];
    attach_virtual_display(&host, &transport, sid).await;

    let (response, should_restart) =
        execute_control_request(&host, HostServiceRequest::KickSession { session_id: sid }).await;
    assert!(!should_restart);
    match response {
        HostServiceResponse::Error { message } => {
            assert!(
                message.contains("模拟虚拟显示拓扑恢复失败"),
                "单路失败必须透传底层撤销错误，实际：{message}"
            );
        }
        other => panic!("expected Error response, got {other:?}"),
    }
    assert!(
        host.orchestrator().active_sessions().is_empty(),
        "即使拓扑恢复失败也必须移除已撤权会话"
    );
    assert_eq!(
        host.active_session_count().await,
        0,
        "失败路径仍须回收采集编码泵"
    );

    cleanup_host(host, vec![viewer_ep], vec![viewer_orch]).await;
}

/// KickAllSessions 在首路失败后必须继续断开其余会话、回收全部泵并返回汇总错误。
/// 依赖同对端 `Desktop + StandaloneApp` 合法并存（#87），仅 Windows 交互式宿主开启 `APP_PROTOCOL_ALPN`。
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_kick_all_sessions_collects_partial_failures_and_continues() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let (_dir, host, _vdd) = start_service_host(true).await;
    let (viewer_ep_a, viewer_orch_a, transport_a) = connect_viewer(&host).await;
    let sids_a = wait_for_active_sessions(&host, 1).await;
    let sid_a = sids_a[0];
    // 跨对端交互桌面会话按 #87 互斥：以同对端「Desktop + StandaloneApp」构成合法并发双交互会话。
    let (viewer_orch_b, _transport_b) = connect_standalone_viewer(&host, &viewer_ep_a).await;
    let sids_ab = wait_for_active_sessions(&host, 2).await;
    let _sid_b = sids_ab
        .into_iter()
        .find(|session_id| *session_id != sid_a)
        .expect("second active session");

    // 虚拟屏挂载在桌面会话 `sid_a` 上：无论 `active_sessions()` 遍历顺序如何，`KickAllSessions`
    // 都必须返回汇总错误且不跳过另一路 `StandaloneApp` 会话。
    attach_virtual_display(&host, &transport_a, sid_a).await;

    let (response, should_restart) =
        execute_control_request(&host, HostServiceRequest::KickAllSessions).await;
    assert!(!should_restart);
    match response {
        HostServiceResponse::Error { message } => {
            assert!(
                message.contains("断开全部入站远控连接失败"),
                "批量失败必须返回汇总错误上下文，实际：{message}"
            );
            assert!(
                message.contains("模拟虚拟显示拓扑恢复失败"),
                "批量失败必须包含具体底层撤销错误，实际：{message}"
            );
        }
        other => panic!("expected Error response, got {other:?}"),
    }
    assert!(
        host.orchestrator().active_sessions().is_empty(),
        "部分失败不得跳过其余会话，全部活跃会话都必须被移除"
    );
    assert_eq!(
        host.active_session_count().await,
        0,
        "批量断开后所有采集编码泵都必须回收"
    );

    cleanup_host(host, vec![viewer_ep_a], vec![viewer_orch_a, viewer_orch_b]).await;
}

/// 干净路径下 KickAllSessions 在全部撤权与虚拟屏还原成功后返回 Ok 且回收全部资源。
/// 依赖同对端 `Desktop + StandaloneApp` 合法并存（#87），仅 Windows 交互式宿主开启 `APP_PROTOCOL_ALPN`。
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_kick_all_sessions_succeeds_when_all_disconnect_cleanly() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let (_dir, host, _vdd) = start_service_host(false).await;
    let (viewer_ep_a, viewer_orch_a, transport_a) = connect_viewer(&host).await;
    let sids_a = wait_for_active_sessions(&host, 1).await;
    attach_virtual_display(&host, &transport_a, sids_a[0]).await;
    // 跨对端交互桌面会话按 #87 互斥：以同对端「Desktop + StandaloneApp」构成合法并发双交互会话。
    let (viewer_orch_b, _transport_b) = connect_standalone_viewer(&host, &viewer_ep_a).await;
    wait_for_active_sessions(&host, 2).await;

    let (response, should_restart) =
        execute_control_request(&host, HostServiceRequest::KickAllSessions).await;
    assert!(!should_restart);
    assert_eq!(response, HostServiceResponse::Ok);
    assert!(host.orchestrator().active_sessions().is_empty());
    assert_eq!(host.active_session_count().await, 0);

    cleanup_host(host, vec![viewer_ep_a], vec![viewer_orch_a, viewer_orch_b]).await;
}
