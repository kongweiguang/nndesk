//! Issue #55 系统服务无头被控端 `SetHardwareCodec(true)` 无硬编拒绝回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, ReliableInputEvent, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, StreamProfile, VideoCodecKind};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    control_ipc::apply_hardware_codec_reprobe_report_for_platform,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{DataDirLayout, MemoryMasterKeyProvider};
use nndesk_media::{
    EncoderBackendChoice, EncoderFactory, EncoderSelectionOverride, HardwareCodecGuardState,
    clear_hardware_codec_probe_unavailable, hardware_codec_block_reason,
    platform_supports_hardware_codecs, set_guard_state_snapshot,
    set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_user_enabled, software_only_codec_probe_report,
};
use nndesk_protocol::SystemControlKind;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint, TransportEndpoint};
use tempfile::TempDir;

const EXPECTED_NO_HW_ENCODER_REASON: &str =
    "被控端未检测到可用 GPU 硬件编码器，当前使用 OpenH264 软件编码";
const EXPECTED_PLATFORM_UNSUPPORTED_REASON: &str =
    "被控端当前平台暂不支持 GPU 硬件编解码，当前使用 OpenH264 软件编解码";

/// 按当前编译目标是否支持 GPU 硬件编解码返回预期的拒绝原因，确保 Linux 与 Windows/macOS 断言均确定性成立。
fn expected_hw_reject_reason() -> &'static str {
    if platform_supports_hardware_codecs() {
        EXPECTED_NO_HW_ENCODER_REASON
    } else {
        EXPECTED_PLATFORM_UNSUPPORTED_REASON
    }
}

/// 有界轮询等待无头宿主登记活跃会话，避免 `viewer_orch.connect` 返回瞬间尚未完成入表触发偶发失败。
async fn wait_for_active_session_id(
    host: &Arc<HeadlessHostRuntime>,
    timeout: Duration,
) -> nndesk_domain::SessionId {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(record) = host.orchestrator().active_sessions().into_iter().next() {
            return record.session_id;
        }
        assert!(
            Instant::now() < deadline,
            "等待无头宿主登记活跃会话超时（{timeout:?}）"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// 复用 `it.rs` 进程级共享锁，避免与同二进制内其它硬编护盾测试套件并发踩踏全局状态。
use crate::CODEC_GUARD_TEST_LOCK as HOST_HW_REJECT_LOCK;

/// 确保用例退出或 panic 后恢复全局硬件护盾状态，避免影响同进程其它用例。
struct GuardResetOnDrop;

impl Drop for GuardResetOnDrop {
    /// 清除所有策略覆盖并恢复底层护盾快照为默认无硬编态。
    fn drop(&mut self) {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    }
}

/// 空副作用输入注入器，避免测试触碰宿主机真实键鼠。
struct DummyInjector;

impl InputInjector for DummyInjector {
    /// 忽略可靠键鼠注入事件，避免无头宿主测试污染真实桌面输入。
    fn inject_reliable(
        &mut self,
        _event: &ReliableInputEvent,
    ) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
    /// 忽略绝对鼠标移动事件，避免测试移动真实光标。
    fn inject_mouse_move(
        &mut self,
        _: u16,
        _: u16,
        _: u16,
    ) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
    /// 忽略相对鼠标位移事件，保持测试完全无系统副作用。
    fn inject_mouse_relative(
        &mut self,
        _: i16,
        _: i16,
    ) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
    /// 忽略修饰键兜底释放请求，测试不修改真实键盘状态。
    fn release_all_modifiers(&mut self) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
}

/// 确定性单屏合成采集器，供无头宿主回环测试在无物理显示器下稳定出帧。
struct SyntheticCapturer {
    seq: Arc<AtomicU32>,
}

impl ScreenCapturer for SyntheticCapturer {
    /// 返回固定的单屏测试拓扑，满足无头宿主启动时的显示枚举查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, nndesk_application::AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Host-0".to_owned(),
            model_name: None,
            width: 320,
            height: 240,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }])
    }
    /// 忽略测试切屏请求，单屏合成夹具固定采集显示器 0。
    fn select_display(&mut self, _display_id: u16) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
    /// 按递增序号生成变化的 BGRA 合成帧，确保 OpenH264 编码线程持续输出有效首帧。
    fn capture_next(
        &mut self,
        _timeout_ms: u32,
    ) -> Result<CaptureOutcome, nndesk_application::AppError> {
        let width = 320u32;
        let height = 240u32;
        let stride = width * 4;
        let v = (self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) * 13) as u8;
        let mut data = vec![0u8; (stride * height) as usize];
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = v;
            px[1] = 128;
            px[2] = 200;
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 验证无硬编（`SoftwareOnlyNoHardware` 且无 `encoder_override`）下，无头宿主收到
/// `SetHardwareCodec(true)` 时诚实回发拒绝回执并保持 `prefer_hardware_encoder == false`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_host_rejects_enable_hw_codec_without_gpu_encoder() {
    let _lock = HOST_HW_REJECT_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);

    let dir = TempDir::new().expect("temp");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let seq = Arc::new(AtomicU32::new(0));
    let seq_cap = Arc::clone(&seq);
    let capturer_factory: CapturerFactoryFn = Arc::new(move |_, _| {
        Ok(Box::new(SyntheticCapturer {
            seq: Arc::clone(&seq_cap),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(DummyInjector)));

    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(vec![DisplayInfo {
        id: 0,
        name: "Host-0".to_owned(),
        model_name: None,
        width: 320,
        height: 240,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    cfg.prefer_hardware_encoder = true;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);
    cfg.encoder_override = None;

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");
    // 开发机若带真实 GPU，启动期隔离环境探针会返回硬编可用；
    // 启动后再注入纯软编探测报告与无硬编快照，确保精准命中“策略放行但无硬编”的拒绝分支。
    let sw_report = software_only_codec_probe_report();
    apply_hardware_codec_reprobe_report_for_platform(
        &host,
        &sw_report,
        platform_supports_hardware_codecs(),
    );
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    if platform_supports_hardware_codecs() {
        assert_eq!(
            hardware_codec_block_reason(),
            None,
            "支持平台必须绕过策略拦截，精准覆盖无硬编能力拒绝分支"
        );
    } else {
        assert_eq!(
            hardware_codec_block_reason().as_deref(),
            Some(EXPECTED_PLATFORM_UNSUPPORTED_REASON),
            "不支持平台（Linux）必须命中 PlatformUnsupported 原因"
        );
    }
    assert!(
        !host.prefer_hardware_encoder(),
        "无硬编报告发布后有效偏好必须为 false"
    );

    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    let h264_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: h264_caps,
                client_name: "issue55-host-viewer".to_owned(),
                client_os: nndesk_domain::DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(8)),
        )
        .await
        .expect("connect");

    // 等待启动期媒体泵完成 `commit_effective_stream`，既消除启动并发竞态，
    // 又让拒绝前的 `effective_fallback` 为非空约束，确保断言能真实捕获误清空问题（B1）。
    let sid = wait_for_active_session_id(&host, Duration::from_secs(5)).await;
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        host.orchestrator().session_effective_fallback(sid),
        Some(Some(_))
    ) {
        assert!(
            Instant::now() < settle_deadline,
            "等待无头宿主启动期提交初始 effective_fallback 超时：{:?}",
            host.orchestrator().session_effective_fallback(sid)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let before_pref = host.orchestrator().session_prefers_hardware_codec(sid);
    let before_fallback = host.orchestrator().session_effective_fallback(sid);
    let before_neg = host
        .orchestrator()
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session before reject")
        .negotiated;
    assert_eq!(before_pref, Some(false));
    assert!(
        matches!(before_fallback, Some(Some(_))),
        "拒绝前应已持有启动期提交的非空 effective_fallback，确保 B1 断言非空洞"
    );

    let transport = viewer_orch.active_transport().expect("transport");
    transport
        .send_control(&ControlMessage::SetHardwareCodec { enabled: true })
        .await
        .expect("send SetHardwareCodec(true)");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rejected_detail = None;
    while Instant::now() < deadline {
        if let Ok(Ok(Some(ControlMessage::SystemControlAck {
            action: SystemControlKind::HardwareCodec,
            accepted,
            detail,
        }))) = tokio::time::timeout(Duration::from_millis(200), transport.recv_control()).await
        {
            assert!(!accepted, "无硬编宿主不得假回报开启硬件编解码成功");
            rejected_detail = detail;
            break;
        }
    }
    assert_eq!(
        rejected_detail.as_deref(),
        Some(expected_hw_reject_reason())
    );
    assert_eq!(
        host.orchestrator().session_prefers_hardware_codec(sid),
        before_pref,
        "拒绝 SetHardwareCodec(true) 后不得篡改权威 prefer_hardware_codec"
    );
    assert_eq!(
        host.orchestrator().session_effective_fallback(sid),
        before_fallback,
        "拒绝 SetHardwareCodec(true) 后不得清空权威 effective_fallback"
    );
    let after_neg = host
        .orchestrator()
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session after reject")
        .negotiated;
    assert_eq!(
        after_neg, before_neg,
        "拒绝 SetHardwareCodec(true) 后不得重算或修改权威 negotiated"
    );
    assert!(
        !host.prefer_hardware_encoder(),
        "拒绝后不得篡改宿主机硬编偏好状态"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", sd).await;
    let _ = host.shutdown(sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
}

/// 在超时窗口内等待无头主控端收到 `SystemControlAck::HardwareCodec` 回执。
async fn wait_for_hw_codec_ack(transport: &dyn PeerTransport) -> (bool, Option<String>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Ok(Some(ControlMessage::SystemControlAck {
            action: SystemControlKind::HardwareCodec,
            accepted,
            detail,
        }))) = tokio::time::timeout(Duration::from_millis(200), transport.recv_control()).await
        {
            return (accepted, detail);
        }
    }
    panic!("等待无头宿主 HardwareCodec 回执超时");
}

/// 验证无头端 `SetHardwareCodec` 在持有非空 `effective_fallback` 时遭遇重建失败会完整回滚：
/// 权威 `prefer_hardware_codec`、`effective_fallback` 与 `negotiated` 三者零变化，
/// 且支持平台上按代次成功提交偏好后仍保留既有非空 `effective_fallback`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_host_hardware_codec_toggle_failure_preserves_orchestrator_state() {
    let _lock = HOST_HW_REJECT_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    let fail_all = Arc::new(AtomicBool::new(false));
    let fail_all_ctor = Arc::clone(&fail_all);
    let encoder_override: EncoderSelectionOverride = Arc::new(move |candidate| {
        if fail_all_ctor.load(Ordering::SeqCst) {
            return Err(AppError::Media(
                "injected headless rebuild failure".to_owned(),
            ));
        }
        match candidate.backend {
            EncoderBackendChoice::Hardware => Err(AppError::Media(
                "simulated headless hw init failure".to_owned(),
            )),
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let dir = TempDir::new().expect("temp");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let seq = Arc::new(AtomicU32::new(0));
    let seq_cap = Arc::clone(&seq);
    let capturer_factory: CapturerFactoryFn = Arc::new(move |_, _| {
        Ok(Box::new(SyntheticCapturer {
            seq: Arc::clone(&seq_cap),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(DummyInjector)));

    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(vec![DisplayInfo {
        id: 0,
        name: "Host-0".to_owned(),
        model_name: None,
        width: 320,
        height: 240,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    cfg.prefer_hardware_encoder = true;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);
    cfg.encoder_override = Some(encoder_override);

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    let h264_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: h264_caps,
                client_name: "issue55-host-rollback-viewer".to_owned(),
                client_os: nndesk_domain::DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(8)),
        )
        .await
        .expect("connect");

    let sid = wait_for_active_session_id(&host, Duration::from_secs(5)).await;
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        host.orchestrator().session_effective_fallback(sid),
        Some(Some(_))
    ) {
        assert!(
            Instant::now() < settle_deadline,
            "等待无头宿主启动期提交初始 effective_fallback 超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let session_gen = host
        .orchestrator()
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session record")
        .session_generation;

    // 若运行环境无硬编导致启动期 reasons 为空，显式提交非空回退约束以杜绝空洞断言。
    if !matches!(
        host.orchestrator().session_effective_fallback(sid),
        Some(Some(ref c)) if !c.reasons.is_empty()
    ) {
        let mut neg = host
            .orchestrator()
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session for fallback")
            .negotiated;
        neg.adjustment_reasons
            .push("硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned());
        host.orchestrator()
            .commit_effective_stream(sid, session_gen, neg)
            .expect("commit deterministic non-empty fallback");
    }

    let before_pref = host.orchestrator().session_prefers_hardware_codec(sid);
    let before_fallback = host.orchestrator().session_effective_fallback(sid);
    let before_neg = host
        .orchestrator()
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session before fail-off")
        .negotiated;
    assert!(
        matches!(before_fallback, Some(Some(ref c)) if !c.reasons.is_empty()),
        "无头回滚测试必须持有非空 effective_fallback"
    );

    let transport = viewer_orch.active_transport().expect("transport");
    fail_all.store(true, Ordering::SeqCst);
    transport
        .send_control(&ControlMessage::SetHardwareCodec { enabled: false })
        .await
        .expect("send failing SetHardwareCodec(false)");
    let (accepted, _) = wait_for_hw_codec_ack(transport.as_ref()).await;
    assert!(!accepted);
    assert_eq!(
        host.orchestrator().session_prefers_hardware_codec(sid),
        before_pref
    );
    assert_eq!(
        host.orchestrator().session_effective_fallback(sid),
        before_fallback
    );
    let after_off_fail_neg = host
        .orchestrator()
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session after fail-off")
        .negotiated;
    assert_eq!(after_off_fail_neg, before_neg);

    if platform_supports_hardware_codecs() {
        fail_all.store(false, Ordering::SeqCst);
        transport
            .send_control(&ControlMessage::SetHardwareCodec { enabled: false })
            .await
            .expect("send succeeding SetHardwareCodec(false)");
        let (ok_off, _) = wait_for_hw_codec_ack(transport.as_ref()).await;
        assert!(ok_off);
        assert_eq!(
            host.orchestrator().session_prefers_hardware_codec(sid),
            Some(false)
        );
        assert_eq!(
            host.orchestrator().session_effective_fallback(sid),
            before_fallback,
            "无头宿主按代次提交偏好不得清空既有 effective_fallback"
        );

        let before_on_neg = host
            .orchestrator()
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session before fail-on")
            .negotiated;
        fail_all.store(true, Ordering::SeqCst);
        transport
            .send_control(&ControlMessage::SetHardwareCodec { enabled: true })
            .await
            .expect("send failing SetHardwareCodec(true)");
        let (ok_on, _) = wait_for_hw_codec_ack(transport.as_ref()).await;
        assert!(!ok_on);
        assert_eq!(
            host.orchestrator().session_prefers_hardware_codec(sid),
            Some(false)
        );
        assert_eq!(
            host.orchestrator().session_effective_fallback(sid),
            before_fallback
        );
        let after_on_fail_neg = host
            .orchestrator()
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session after fail-on")
            .negotiated;
        assert_eq!(after_on_fail_neg, before_on_neg);
    }

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", sd).await;
    let _ = host.shutdown(sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
}

/// 包装 OpenH264 并上报 `is_hardware() == true`，供无头端并发交叠测试零真实 GPU 依赖运行。
#[cfg(any(windows, target_os = "macos"))]
struct HeadlessFakeHwH264Encoder {
    inner: Box<dyn nndesk_application::ports::media::VideoEncoder>,
}

#[cfg(any(windows, target_os = "macos"))]
impl nndesk_application::ports::media::VideoEncoder for HeadlessFakeHwH264Encoder {
    /// 返回被包装编码器标准（H.264）。
    fn kind(&self) -> VideoCodecKind {
        self.inner.kind()
    }
    /// 声明为硬件编码器以进入硬编提交路径。
    fn is_hardware(&self) -> bool {
        true
    }
    /// 透传热重配到内部编码器。
    fn reconfigure(
        &mut self,
        cfg: &nndesk_application::ports::media::EncoderConfig,
    ) -> Result<(), AppError> {
        self.inner.reconfigure(cfg)
    }
    /// 透传 H.264 档次提示。
    fn set_h264_profile_hint(&mut self, hint: nndesk_application::ports::media::H264ProfileHint) {
        self.inner.set_h264_profile_hint(hint);
    }
    /// 透传协商落地配置。
    fn negotiated_config(&self) -> Option<nndesk_application::ports::media::EncoderConfig> {
        self.inner.negotiated_config()
    }
    /// 透传关键帧请求。
    fn request_keyframe(&mut self) {
        self.inner.request_keyframe();
    }
    /// 输出真实 OpenH264 码流以通过宿主启动验证门。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<nndesk_application::ports::media::EncodedPacketMeta, AppError> {
        self.inner.encode(frame, out)
    }
}

/// 合成 HEVC 硬件编码器夹具，供无头端验证并发开启硬编与 `HEVC` UpdateProfile 交叠。
#[cfg(any(windows, target_os = "macos"))]
struct HeadlessFakeHwHevcEncoder;

#[cfg(any(windows, target_os = "macos"))]
impl nndesk_application::ports::media::VideoEncoder for HeadlessFakeHwHevcEncoder {
    /// 返回 HEVC 标准标识。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::Hevc
    }
    /// 声明为硬件编码器。
    fn is_hardware(&self) -> bool {
        true
    }
    /// 忽略测试重配参数。
    fn reconfigure(
        &mut self,
        _cfg: &nndesk_application::ports::media::EncoderConfig,
    ) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略关键帧标记请求。
    fn request_keyframe(&mut self) {}
    /// 产出包含 VPS/SPS/PPS/IDR 的最小 Annex-B HEVC 帧。
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<nndesk_application::ports::media::EncodedPacketMeta, AppError> {
        out.extend_from_slice(&[
            0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0, 0, 0, 1,
            0x26, 0x01, 0xA0,
        ]);
        Ok(nndesk_application::ports::media::EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 20,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 验证无头端 `SetHardwareCodec(true)` 与并发 `UpdateProfile(HEVC)` 交叠时，
/// 阻塞重建期间安装的新候选会在放行后按最新权威偏好重算为 `HEVC` 而非残留旧 `H.264` 钳制（R3-01）。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_host_hardware_codec_overlap_with_update_profile_recomputes_hevc() {
    let _lock = HOST_HW_REJECT_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    let recorded = Arc::new(std::sync::Mutex::new(Vec::<(
        VideoCodecKind,
        EncoderBackendChoice,
    )>::new()));
    let block_next_hw = Arc::new(AtomicBool::new(false));
    let entered_hw = Arc::new(tokio::sync::Notify::new());
    let release_hw = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let recorded_ctor = Arc::clone(&recorded);
    let block_hw_ctor = Arc::clone(&block_next_hw);
    let entered_hw_ctor = Arc::clone(&entered_hw);
    let release_hw_ctor = Arc::clone(&release_hw);

    let encoder_override: EncoderSelectionOverride = Arc::new(move |candidate| {
        recorded_ctor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((candidate.codec, candidate.backend));
        if candidate.backend == EncoderBackendChoice::Hardware
            && block_hw_ctor.swap(false, Ordering::SeqCst)
        {
            entered_hw_ctor.notify_one();
            let (lock, cvar) = &*release_hw_ctor;
            let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let res = cvar.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
            assert!(
                !res.unwrap_or_else(|p| p.into_inner()).1.timed_out(),
                "等待测试放行无头硬件重建屏障超时"
            );
        }
        match (candidate.codec, candidate.backend) {
            (VideoCodecKind::Hevc, EncoderBackendChoice::Hardware) => Ok((
                nndesk_media::CodecBackendKind::MfGenericHardware,
                Box::new(HeadlessFakeHwHevcEncoder),
            )),
            (_, EncoderBackendChoice::Hardware) => {
                let (_, inner) = EncoderFactory::create_software_h264(candidate.config.clone())?;
                Ok((
                    nndesk_media::CodecBackendKind::MfGenericHardware,
                    Box::new(HeadlessFakeHwH264Encoder { inner }),
                ))
            }
            (_, EncoderBackendChoice::OpenH264Software) => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let dir = TempDir::new().expect("temp");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let seq = Arc::new(AtomicU32::new(0));
    let seq_cap = Arc::clone(&seq);
    let capturer_factory: CapturerFactoryFn = Arc::new(move |_, _| {
        Ok(Box::new(SyntheticCapturer {
            seq: Arc::clone(&seq_cap),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(DummyInjector)));

    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(vec![DisplayInfo {
        id: 0,
        name: "Host-0".to_owned(),
        model_name: None,
        width: 320,
        height: 240,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    cfg.prefer_hardware_encoder = true;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);
    cfg.encoder_override = Some(encoder_override);

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    let h264_hevc_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    // `HeadlessHostRuntime::start` 已同步完成初始隔离探测；显式覆写能力集消除宿主机无 HEVC 硬编时的测试依赖。
    host.orchestrator()
        .update_host_capabilities(h264_hevc_caps.clone());
    assert!(
        host.orchestrator()
            .host_capabilities()
            .supported_codecs
            .contains(&VideoCodecKind::Hevc),
        "覆写后无头宿主能力集必须声明支持 HEVC"
    );
    let mut initial_profile = StreamProfile::balanced();
    initial_profile.preferred_codec = VideoCodecKind::H264;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: initial_profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: h264_hevc_caps,
                client_name: "issue55-host-overlap-viewer".to_owned(),
                client_os: nndesk_domain::DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(8)),
        )
        .await
        .expect("connect");

    let sid = wait_for_active_session_id(&host, Duration::from_secs(5)).await;
    let transport = viewer_orch.active_transport().expect("transport");
    transport
        .send_control(&ControlMessage::SetHardwareCodec { enabled: false })
        .await
        .expect("switch to software");
    let (ok_init_off, _) = wait_for_hw_codec_ack(transport.as_ref()).await;
    assert!(ok_init_off);
    assert_eq!(
        host.orchestrator().session_prefers_hardware_codec(sid),
        Some(false)
    );

    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    block_next_hw.store(true, Ordering::SeqCst);
    transport
        .send_control(&ControlMessage::SetHardwareCodec { enabled: true })
        .await
        .expect("send blocked SetHardwareCodec(true)");
    tokio::time::timeout(Duration::from_secs(5), entered_hw.notified())
        .await
        .expect("等待无头端 SetHardwareCodec(true) 进入工厂阻塞点超时");
    assert_eq!(
        host.orchestrator().session_prefers_hardware_codec(sid),
        Some(false)
    );

    let mut hevc_profile = StreamProfile::balanced();
    hevc_profile.preferred_codec = VideoCodecKind::Hevc;
    hevc_profile.chroma = nndesk_domain::ChromaSubsampling::Yuv420;
    hevc_profile.color_depth = nndesk_domain::ColorDepth::Bit8;
    hevc_profile.max_bitrate_kbps = 7000;
    transport
        .send_control(&ControlMessage::UpdateProfile(hevc_profile))
        .await
        .expect("send HEVC UpdateProfile during blocked enable");

    let install_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let installed = host
            .orchestrator()
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.current_profile.preferred_codec == VideoCodecKind::Hevc);
        if installed {
            break;
        }
        assert!(
            Instant::now() < install_deadline,
            "等待无头端交叠 HEVC UpdateProfile 安装候选超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release_hw.1.notify_all();
    let (ok_on, _) = wait_for_hw_codec_ack(transport.as_ref()).await;
    assert!(ok_on);

    let done_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ok = host
            .orchestrator()
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| {
                r.last_committed_profile.preferred_codec == VideoCodecKind::Hevc
                    && r.negotiated.selected_codec == VideoCodecKind::Hevc
            });
        if ok {
            break;
        }
        assert!(
            Instant::now() < done_deadline,
            "无头端交叠开启硬编后最终协商与提交配置必须重算为 HEVC"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&(VideoCodecKind::Hevc, EncoderBackendChoice::Hardware)),
        "无头端交叠开启硬编后必须实际以 HEVC Hardware 候选重建运行器"
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", sd).await;
    let _ = host.shutdown(sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
}

/// 回归测试（Issue #63）：无头宿主在软编回退中完成重测并更新 `host_capabilities` 后，
/// 必须向已连接的活跃桌面视频会话重新通告携带最新动态视频能力位的 `PeerCapabilitiesExt`，
/// 同时保持 `hw_encode` 如实反映当前运行中的编码器状态（仍为 `false`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_reprobe_readvertises_updated_video_capabilities_to_connected_session() {
    use nndesk_media::{
        CodecBackendKind, CodecDescriptor, CodecProbeReport, PreprobedFormatSupport,
        build_capabilities_from_descriptors,
    };
    use nndesk_protocol::{HostVideoCapabilities, PeerCapabilitiesExtInfo};

    let _lock = HOST_HW_REJECT_LOCK.lock().await;
    let _guard = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);

    let temp = TempDir::new().expect("tempdir");
    let seq = Arc::new(AtomicU32::new(1));
    let capturer_factory: CapturerFactoryFn = Arc::new(move |_, _| {
        Ok(Box::new(SyntheticCapturer {
            seq: Arc::clone(&seq),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(DummyInjector)));

    let layout = DataDirLayout::from_root(temp.path()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(vec![DisplayInfo {
        id: 0,
        name: "Host-0".to_owned(),
        model_name: None,
        width: 320,
        height: 240,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }]);
    cfg.prefer_hardware_encoder = true;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);
    cfg.encoder_override = None;

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start host");
    let sw_report = software_only_codec_probe_report();
    apply_hardware_codec_reprobe_report_for_platform(
        &host,
        &sw_report,
        platform_supports_hardware_codecs(),
    );

    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address().expect("host addr");
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let viewer_orch = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    let req = ViewerConnectRequest {
        target: host_addr,
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.into_bytes(),
        capabilities: CodecCapabilities::default(),
        client_name: "viewer-reprobe".to_owned(),
        client_os: nndesk_domain::DeviceOs::Windows,
    };
    let snap = viewer_orch
        .connect(req, ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("viewer connect");
    let transport = viewer_orch.active_transport().expect("transport");

    // 确认初始收到的 PeerCapabilitiesExt 明确通告仅支持 H.264（含哨兵位）。
    let initial_ext = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match transport.recv_control().await.expect("recv control") {
                Some(msg @ ControlMessage::PeerCapabilitiesExt { .. }) => {
                    break PeerCapabilitiesExtInfo::from_message(&msg).expect("ext info");
                }
                Some(_) => continue,
                None => panic!("control stream closed before initial PeerCapabilitiesExt"),
            }
        }
    })
    .await
    .expect("wait initial PeerCapabilitiesExt");
    assert_eq!(
        initial_ext.host_video_capabilities(),
        Some(HostVideoCapabilities {
            supports_hevc: false,
            supports_yuv444: false,
            supports_hdr10: false,
        })
    );
    assert!(!initial_ext.hw_encode);

    // 构造支持 HEVC + 4:4:4 + HDR10 的硬件重测报告并发布。
    let encoders = vec![
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::NvencNative,
            friendly_name: "Test NVENC HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::NvencNative.priority_score(),
        },
    ];
    let decoders = vec![CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::D3d11vaNative,
        friendly_name: "Test D3D11VA HEVC".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::D3d11vaNative.priority_score(),
    }];
    let mut caps = build_capabilities_from_descriptors(&encoders, &decoders);
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    let upgraded_report = CodecProbeReport {
        encoders,
        decoders,
        capabilities: caps,
        preprobed_format_support: Some(PreprobedFormatSupport {
            host_hdr10: true,
            host_yuv444: true,
            ..PreprobedFormatSupport::default()
        }),
    };
    apply_hardware_codec_reprobe_report_for_platform(&host, &upgraded_report, true);

    let updated_ext = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match transport.recv_control().await.expect("recv control") {
                Some(msg @ ControlMessage::PeerCapabilitiesExt { .. }) => {
                    let info = PeerCapabilitiesExtInfo::from_message(&msg).expect("ext info");
                    if info
                        .host_video_capabilities()
                        .is_some_and(|v| v.supports_hevc)
                    {
                        break info;
                    }
                }
                Some(_) => continue,
                None => panic!("control stream closed before re-advertised PeerCapabilitiesExt"),
            }
        }
    })
    .await
    .expect("wait re-advertised PeerCapabilitiesExt");
    assert_eq!(
        updated_ext.host_video_capabilities(),
        Some(HostVideoCapabilities {
            supports_hevc: true,
            supports_yuv444: true,
            supports_hdr10: true,
        })
    );
    assert!(
        !updated_ext.hw_encode,
        "当前运行器仍处于软编回退时 hw_encode 必须维持 false"
    );

    viewer_orch
        .update_remote_capabilities_ext(snap.generation, updated_ext)
        .expect("update remote ext");
    assert_eq!(
        viewer_orch.snapshot().remote_video_capabilities,
        Some(HostVideoCapabilities {
            supports_hevc: true,
            supports_yuv444: true,
            supports_hdr10: true,
        })
    );

    // 显式模拟不支持硬件的软件平台（如 Linux 仅软编）：即便报告含预探测高级格式缓存，
    // 对外广播与会话能力也必须收敛为纯 H.264。
    apply_hardware_codec_reprobe_report_for_platform(&host, &upgraded_report, false);
    let sw_ext = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match transport.recv_control().await.expect("recv control") {
                Some(msg @ ControlMessage::PeerCapabilitiesExt { .. }) => {
                    let info = PeerCapabilitiesExtInfo::from_message(&msg).expect("ext info");
                    if info
                        .host_video_capabilities()
                        .is_some_and(|v| !v.supports_hevc)
                    {
                        break info;
                    }
                }
                Some(_) => continue,
                None => panic!("control stream closed before software-only PeerCapabilitiesExt"),
            }
        }
    })
    .await
    .expect("wait software-only PeerCapabilitiesExt");
    assert_eq!(
        sw_ext.host_video_capabilities(),
        Some(HostVideoCapabilities {
            supports_hevc: false,
            supports_yuv444: false,
            supports_hdr10: false,
        })
    );
    viewer_orch
        .update_remote_capabilities_ext(snap.generation, sw_ext)
        .expect("update remote software-only ext");
    assert_eq!(
        viewer_orch.snapshot().remote_video_capabilities,
        Some(HostVideoCapabilities {
            supports_hevc: false,
            supports_yuv444: false,
            supports_hdr10: false,
        })
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", sd).await;
    let _ = host.shutdown(sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
}
