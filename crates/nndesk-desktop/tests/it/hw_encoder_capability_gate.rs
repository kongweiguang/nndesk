//! Issue #55 被控端硬件编码能力门控回归测试：
//! 覆盖纯函数裁决全矩阵、无硬编/仅硬解初始会话无虚假降级提示、真实硬编失败保留降级文案、
//! `SetHardwareCodec(true)` 诚实拒绝且不改会话状态，以及重测恢复后新会话重新获得硬编偏好。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService,
    HostSessionConfig, HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline,
    SystemControlKind, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
#[cfg(any(windows, target_os = "macos"))]
use nndesk_desktop::host_service::deps_with_effective_hardware_encoder;
use nndesk_desktop::{
    host_service::{
        HostRuntimeDeps, HostRuntimeService, resolve_effective_hardware_encoder_preference,
    },
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, now_unix_us},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, SessionPhase, StreamProfile,
    VideoCodecKind,
};
use nndesk_infrastructure::create_host_power_control;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::{CodecBackendKind, set_hardware_codec_probe_unavailable};
use nndesk_media::{
    EncoderBackendChoice, EncoderFactory, EncoderSelectionOverride, HardwareCodecFaultRecord,
    HardwareCodecGuardState, clear_hardware_codec_probe_unavailable,
    current_gpu_driver_fingerprint, hardware_codec_block_reason, platform_supports_hardware_codecs,
    set_guard_state_snapshot, set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_user_enabled,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;

const TEST_WIDTH: u32 = 640;
const TEST_HEIGHT: u32 = 360;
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

static HW_GATE_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 确保每个修改全局硬件护盾状态的用例在返回或 panic 时完整复位，避免跨用例污染。
struct GuardResetOnDrop;

impl Drop for GuardResetOnDrop {
    /// 复位驱动熔断、CLI/用户开关与底层护盾快照为默认无硬编态。
    fn drop(&mut self) {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    }
}

/// 空副作用输入注入器，避免测试期间向宿主机注入真实键鼠事件。
struct NoopInjector;

impl InputInjector for NoopInjector {
    /// 忽略可靠键鼠事件，避免测试污染宿主机真实输入。
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略绝对鼠标移动事件，避免测试移动真实光标。
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略相对鼠标位移事件，保持测试完全无桌面副作用。
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略修饰键兜底释放请求，测试不触碰系统键盘状态。
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 确定性双屏合成采集器，供桌面回环会话验证主屏与从属副屏编码输出。
struct DualSyntheticCapturer {
    display_id: u16,
    seq: u32,
}

impl ScreenCapturer for DualSyntheticCapturer {
    /// 返回固定的双屏测试拓扑，确保主屏与副屏订阅使用相同分辨率边界。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(test_displays())
    }
    /// 切换当前合成帧携带的显示器 ID，隔离主屏与副屏画面色彩。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }
    /// 生成确定性变化 BGRA 合成帧，避免测试依赖真实物理显示器或静止画面。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let v = ((self.seq * 17) & 0x7F) as u8;
        let tint = if self.display_id == 0 { 40u8 } else { 180u8 };
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = tint.wrapping_add(v);
            px[1] = 110;
            px[2] = 160;
            px[3] = 255;
        }
        self.seq = self.seq.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 构造确定性双屏拓扑，保证主屏与副屏订阅用例共用一致分辨率。
fn test_displays() -> Vec<DisplayInfo> {
    vec![
        DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        DisplayInfo {
            id: 1,
            name: "Secondary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: TEST_WIDTH as i32,
            y: 0,
            is_primary: false,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ]
}

/// 构造包含 H.264 能力的默认编解码能力集，覆盖常规 Linux/无硬编桌面协商路径。
fn h264_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 封装真实回环桌面测试夹具，统一完成启动、回执等待与优雅释放。
struct LoopbackHarness {
    _temp: TempDir,
    host_ep: Arc<IrohTransportEndpoint>,
    viewer_ep: Arc<IrohTransportEndpoint>,
    host_orch: Arc<HostSessionOrchestrator>,
    host_svc: Arc<HostRuntimeService>,
    #[cfg(any(windows, target_os = "macos"))]
    host_addr: nndesk_transport::PeerAddress,
    #[cfg(any(windows, target_os = "macos"))]
    host_caps: CodecCapabilities,
    #[cfg(any(windows, target_os = "macos"))]
    pin: String,
    viewer: Arc<LiveViewerSession>,
    bridge: Arc<DesktopSessionBridge>,
    torndown: bool,
}

impl LoopbackHarness {
    /// 启动保持原始 `prefer_hardware_encoder: true` 的回环桌面宿主与主控端，
    /// 验证准入发生在会话启动边界而非在构造期写死 `false`。
    async fn start(
        encoder_override: Option<EncoderSelectionOverride>,
        host_caps: CodecCapabilities,
    ) -> Self {
        let temp = TempDir::new().expect("temp");
        let host_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("host ep"),
        );
        let viewer_ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("viewer ep"),
        );
        let host_addr = host_ep.local_peer_address().expect("host addr");
        let displays = test_displays();
        let descriptors = displays
            .iter()
            .map(|d| DisplayDescriptor {
                id: d.id,
                name: d.name.clone(),
                model_name: d.model_name.clone(),
                width: d.width,
                height: d.height,
                refresh_hz: d.refresh_hz,
                x: d.x,
                y: d.y,
                is_primary: d.is_primary,
                is_virtual: d.is_virtual,
                scale_percent: d.scale_percent,
                dpi_scale_percent: d.dpi_scale_percent,
            })
            .collect();
        let host_cfg = HostSessionConfig {
            host_name: "issue55-host".to_owned(),
            host_os: current_device_os(),
            capabilities: host_caps.clone(),
            displays: descriptors,
            default_profile: StreamProfile::balanced(),
        };
        let host_orch = Arc::new(
            HostSessionOrchestrator::new(
                AccessPolicy::default(),
                host_cfg,
                Arc::new(DefaultHostAuthVerifier),
                None,
            )
            .expect("orch"),
        );
        let pin_str = host_orch
            .rotate_temporary_pin([4, 5, 6, 7, 8, 9, 1, 2], Utc::now(), 600, false)
            .expect("pin")
            .code()
            .to_owned();
        let dl = temp.path().join("dl");
        let dl_r = dl.clone();
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: create_host_power_control(),
            audio_endpoint: None,
            terminal_port: None,
            sleep_inhibitor: None,
            displays,
            download_dir: dl,
            download_dir_resolver: Arc::new(move || dl_r.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(any(windows, target_os = "macos")),
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|id, _| {
                Ok(Box::new(DualSyntheticCapturer {
                    display_id: id,
                    seq: 0,
                }))
            }),
            injector_builder: Arc::new(|_| Ok(Box::new(NoopInjector))),
            on_sessions_changed: None,
            encoder_override,
        };
        let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

        let (viewer, bridge) = Self::connect_viewer(
            temp.path(),
            Arc::clone(&viewer_ep),
            host_addr.clone(),
            &pin_str,
            host_caps.clone(),
        )
        .await;
        Self {
            _temp: temp,
            host_ep,
            viewer_ep,
            host_orch,
            host_svc,
            #[cfg(any(windows, target_os = "macos"))]
            host_addr,
            #[cfg(any(windows, target_os = "macos"))]
            host_caps,
            #[cfg(any(windows, target_os = "macos"))]
            pin: pin_str,
            viewer,
            bridge,
            torndown: false,
        }
    }

    /// 在指定 `HostRuntimeService` 上建立新主控端会话，供同宿主重测恢复场景复用同一宿主实例。
    async fn connect_viewer(
        diag_dir: &std::path::Path,
        viewer_ep: Arc<IrohTransportEndpoint>,
        host_addr: nndesk_transport::PeerAddress,
        pin: &str,
        host_caps: CodecCapabilities,
    ) -> (Arc<LiveViewerSession>, Arc<DesktopSessionBridge>) {
        let mut profile = StreamProfile::balanced();
        profile.preferred_codec = VideoCodecKind::H264;
        profile.chroma = ChromaSubsampling::Yuv420;
        profile.color_depth = ColorDepth::Bit8;
        // 当能力集显式声明 HEVC 时保持硬解偏好开启，防止 `connect_and_start` 把对端能力裁剪为仅 H.264。
        let prefer_hardware_decoder = host_caps.supported_codecs.contains(&VideoCodecKind::Hevc);
        let viewer = LiveViewerSession::create(ViewerSessionInit {
            device_name: "issue55-host".to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: viewer_ep as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.as_bytes().to_vec(),
                capabilities: host_caps,
                client_name: "issue55-viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: diag_dir.to_path_buf(),
            prefer_hardware_decoder,
            enable_audio_playback: false,
        })
        .expect("viewer");
        viewer
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
            .await
            .expect("connect");
        let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
        (viewer, bridge)
    }

    /// 在超时窗口内轮询等待指定动作的 `SystemControlAck` 回执。
    async fn wait_for_ack(&self, kind: SystemControlKind) -> SystemControlAck {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ack) = self
                .bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|ack| ack.action == kind)
            {
                return ack;
            }
            assert!(Instant::now() < deadline, "等待 {kind:?} 回执超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 在超时窗口内等待主控端真正解码出一帧，确认软编链路健康运行。
    async fn wait_for_primary_frame(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.viewer.take_latest_decoded_frame_for_render().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("主屏首帧解码超时");
    }

    /// 在超时窗口内轮询等待遥测回报预期的 `host_hw_encode` 状态，避免固定 sleep 竞态。
    async fn wait_for_host_hw_encode(&self, expected: bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let actual = self.viewer.snapshot().telemetry.host_hw_encode;
            if actual == Some(expected) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("等待遥测 host_hw_encode={expected} 超时，最后观测={actual:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 优雅停止会话与双端传输端点，防止后台媒体线程泄漏。
    async fn teardown(mut self) {
        self.torndown = true;
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = self.viewer.disconnect_and_stop("done", sd).await;
        let _ = self.host_svc.shutdown(sd).await;
        let _ = self.viewer_ep.shutdown(sd.as_instant()).await;
        let _ = self.host_ep.shutdown(sd.as_instant()).await;
    }
}

impl Drop for LoopbackHarness {
    /// 断言中途 panic 跳过显式 `teardown` 时兜底停止会话与宿主服务，防止采集线程拖住 Tokio 运行时退出。
    fn drop(&mut self) {
        if self.torndown {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            let sd = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            tokio::task::block_in_place(|| {
                handle.block_on(async {
                    let _ = self.viewer.disconnect_and_stop("panic_cleanup", sd).await;
                    let _ = self.host_svc.shutdown(sd).await;
                    let _ = self.viewer_ep.shutdown(sd.as_instant()).await;
                    let _ = self.host_ep.shutdown(sd.as_instant()).await;
                });
            });
        }
    }
}

/// 穷举 `resolve_effective_hardware_encoder_preference` 的平台、护盾快照、策略与 override 组合矩阵，
/// 确保无硬编/仅硬解/策略禁用绝不误放行，而 `has_encoder_override` 仍受 `policy_allowed` 严格约束。
#[test]
fn effective_hardware_encoder_preference_matrix() {
    let fault = HardwareCodecGuardState::TrippedByDriverFault(HardwareCodecFaultRecord {
        exit_code: Some(0xC000_0094u32 as i32),
        exit_code_hex: Some("0xC0000094".to_owned()),
        stage: "probe".to_owned(),
        reason: "fault".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 1,
    });
    let unavailable = HardwareCodecGuardState::ProbeUnavailable {
        stage: "spawn".to_owned(),
        reason: "timeout".to_owned(),
    };
    let active_enc_only = HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: false,
    };
    let active_both = HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    };
    let active_dec_only = HardwareCodecGuardState::Active {
        hw_encoder: false,
        hw_decoder: true,
    };

    // Linux（platform_supported = false）即使偏好开且策略允许也必须返回 false。
    assert!(!resolve_effective_hardware_encoder_preference(
        true,
        true,
        false,
        &active_both,
        false
    ));
    // 无硬编或仅硬解快照必须返回 false，避免虚假降级。
    for state in [
        &HardwareCodecGuardState::SoftwareOnlyNoHardware,
        &HardwareCodecGuardState::PlatformUnsupported,
        &active_dec_only,
        &fault,
        &unavailable,
    ] {
        assert!(
            !resolve_effective_hardware_encoder_preference(true, true, true, state, false),
            "无硬编状态 {state:?} 下不得启用硬件编码器"
        );
    }
    // 平台支持且探测确认具备硬件编码器时放行（无论是否具备硬解）。
    assert!(resolve_effective_hardware_encoder_preference(
        true,
        true,
        true,
        &active_enc_only,
        false
    ));
    assert!(resolve_effective_hardware_encoder_preference(
        true,
        true,
        true,
        &active_both,
        false
    ));
    // 策略拒绝（用户关闭/CLI/ENV/驱动熔断）时即便带 encoder_override 也必须返回 false。
    for has_override in [false, true] {
        assert!(!resolve_effective_hardware_encoder_preference(
            true,
            false,
            true,
            &active_both,
            has_override
        ));
        assert!(!resolve_effective_hardware_encoder_preference(
            false,
            true,
            true,
            &active_both,
            has_override
        ));
    }
    // 策略允许且偏好开启时，跨平台 override 允许进入合成候选链（用于真实降级与回滚测试）。
    for platform_supported in [false, true] {
        assert!(resolve_effective_hardware_encoder_preference(
            true,
            true,
            platform_supported,
            &HardwareCodecGuardState::SoftwareOnlyNoHardware,
            true
        ));
    }
}

/// 验证无硬编（`SoftwareOnlyNoHardware`）与仅硬解（`Active { hw_encoder: false, hw_decoder: true }`）下，
/// 初始 H.264 会话不产生虚假 `"硬件编码暂不可用"` 调整原因，副屏订阅正常工作，
/// 且远端 `SetHardwareCodec(true)` 被诚实拒绝且不破坏现有流。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hw_encoder_session_has_no_false_fallback_and_rejects_enable_request() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;

    for state in [
        HardwareCodecGuardState::SoftwareOnlyNoHardware,
        HardwareCodecGuardState::Active {
            hw_encoder: false,
            hw_decoder: true,
        },
    ] {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(state.clone());

        if platform_supports_hardware_codecs() {
            assert_eq!(
                hardware_codec_block_reason(),
                None,
                "支持平台且无策略拦截时必须进入能力准入分支"
            );
        } else {
            assert_eq!(
                hardware_codec_block_reason().as_deref(),
                Some(EXPECTED_PLATFORM_UNSUPPORTED_REASON),
                "不支持平台（Linux）必须命中 PlatformUnsupported 原因"
            );
        }

        let h = LoopbackHarness::start(None, h264_caps()).await;
        h.wait_for_primary_frame().await;
        h.wait_for_host_hw_encode(false).await;

        let snap = h.viewer.snapshot();
        assert_eq!(snap.phase, SessionPhase::Streaming);
        let neg = snap.negotiated.expect("initial negotiation");
        assert_eq!(neg.selected_codec, VideoCodecKind::H264);
        assert!(
            neg.adjustment_reasons.is_empty(),
            "状态 {state:?} 下常规 H.264 不得产生虚假调整原因：{:?}",
            neg.adjustment_reasons
        );
        assert_eq!(snap.telemetry.host_hw_encode, Some(false));

        // 副屏订阅在无硬编模式下同样应与主屏一致正常出帧且无虚假降级原因。
        h.viewer
            .subscribe_detached_display(1)
            .await
            .expect("subscribe secondary");
        let sec_deadline = Instant::now() + Duration::from_secs(4);
        let mut got_secondary = false;
        while Instant::now() < sec_deadline && !got_secondary {
            got_secondary = h.viewer.take_latest_decoded_frame_for_display(1).is_some();
            if !got_secondary {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        assert!(got_secondary, "状态 {state:?} 下副屏必须持续软编出帧");

        // 先将应用层权威会话偏好设为 false，确保能真实捕获 `SetHardwareCodec(true)` 被拒前是否误改权威状态（B1）。
        let host_record_before = h
            .host_orch
            .active_sessions()
            .into_iter()
            .next()
            .expect("active host session");
        let sid = host_record_before.session_id;
        h.host_orch
            .set_session_hardware_codec(sid, false)
            .expect("set session hw pref false");
        let before_pref = h.host_orch.session_prefers_hardware_codec(sid);
        let before_fallback = h.host_orch.session_effective_fallback(sid);
        let before_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session before reject")
            .negotiated;
        assert_eq!(before_pref, Some(false));

        // 开启硬件编码必须被诚实拒绝，并返回准确中文提示且绝不篡改应用层或流状态。
        h.bridge
            .set_hardware_codec(true)
            .expect("send SetHardwareCodec(true)");
        let ack = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
        assert!(!ack.accepted);
        assert_eq!(
            ack.detail.as_deref(),
            Some(expected_hw_reject_reason()),
            "状态 {state:?} 下拒绝原因必须准确"
        );
        assert_eq!(
            h.host_orch.session_prefers_hardware_codec(sid),
            before_pref,
            "拒绝 SetHardwareCodec(true) 后不得篡改权威 prefer_hardware_codec"
        );
        assert_eq!(
            h.host_orch.session_effective_fallback(sid),
            before_fallback,
            "拒绝 SetHardwareCodec(true) 后不得清空权威 effective_fallback"
        );
        let after_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session after reject")
            .negotiated;
        assert_eq!(
            after_neg, before_neg,
            "拒绝 SetHardwareCodec(true) 后不得重算或修改权威 negotiated"
        );
        let after_snap = h.viewer.snapshot();
        assert_eq!(after_snap.phase, SessionPhase::Streaming);
        assert_eq!(after_snap.telemetry.host_hw_encode, Some(false));

        h.teardown().await;
    }
}

/// 保证带 `encoder_override` 的真实硬编构造失败仍正常走软编回退并保留 `"硬件编码暂不可用"` 降级文案，
/// 同时不会误入真实 VRAM 零拷贝路径。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_hardware_encoder_failure_keeps_fallback_reason() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);

    let hw_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hw_attempts_ctor = Arc::clone(&hw_attempts);
    let encoder_override: EncoderSelectionOverride =
        Arc::new(move |candidate| match candidate.backend {
            EncoderBackendChoice::Hardware => {
                hw_attempts_ctor.fetch_add(1, Ordering::SeqCst);
                Err(AppError::Media("simulated hw init failure".to_owned()))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let neg = h.viewer.snapshot().negotiated.expect("negotiated");
        if neg
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("硬件编码暂不可用"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "真实硬编失败必须保留降级提示，实际={:?}",
            neg.adjustment_reasons
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        hw_attempts.load(Ordering::SeqCst) > 0,
        "带 encoder_override 的硬编候选应被尝试而非被无硬编门控短路"
    );
    h.teardown().await;
}

/// 包装 OpenH264 软件编码器并上报 `is_hardware() == true`，
/// 使重测恢复回环测试能产出真实可解码 H.264 帧，同时完全不依赖物理 GPU 或 ScreenCaptureKit。
#[cfg(any(windows, target_os = "macos"))]
struct FakeHardwareFlagEncoder {
    inner: Box<dyn nndesk_application::ports::media::VideoEncoder>,
}

#[cfg(any(windows, target_os = "macos"))]
impl nndesk_application::ports::media::VideoEncoder for FakeHardwareFlagEncoder {
    /// 返回被包装编码器的标准类型（H.264）。
    fn kind(&self) -> VideoCodecKind {
        self.inner.kind()
    }
    /// 模拟 GPU 硬件编码路径以验证宿主遥测与候选门控流转。
    fn is_hardware(&self) -> bool {
        true
    }
    /// 透传热重配到内部编码器，维持合法码率与分辨率输出。
    fn reconfigure(
        &mut self,
        cfg: &nndesk_application::ports::media::EncoderConfig,
    ) -> Result<(), AppError> {
        self.inner.reconfigure(cfg)
    }
    /// 透传 H.264 档次提示，避免偏离正常编码器行为。
    fn set_h264_profile_hint(&mut self, hint: nndesk_application::ports::media::H264ProfileHint) {
        self.inner.set_h264_profile_hint(hint);
    }
    /// 透传协商落地配置，保持与 `select_encoder` 一致。
    fn negotiated_config(&self) -> Option<nndesk_application::ports::media::EncoderConfig> {
        self.inner.negotiated_config()
    }
    /// 透传强制 IDR 请求，确保重连与热切后立即出关键帧。
    fn request_keyframe(&mut self) {
        self.inner.request_keyframe();
    }
    /// 使用 OpenH264 产出真实可解码码流，避免测试伪造无法通过解码门控的字节。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<nndesk_application::ports::media::EncodedPacketMeta, AppError> {
        self.inner.encode(frame, out)
    }
}

/// 验证同一 `HostRuntimeService` 上启动期受限软启动不会锁死原始请求偏好或 VRAM 零拷贝：
/// 解除门控切到 `Active { hw_encoder: true, .. }` 后，同编码 `UpdateProfile` 会驱动主屏重建恢复硬编，
/// 显式 `SetHardwareCodec(true/false)` 均返回真实 `accepted == true`，且用户主动关闭后同编码 `UpdateProfile` 仍保持软编。
///
/// 说明：因 `encoder_override` 为跨平台降级测试刻意绕过 `SoftwareOnlyNoHardware` 快照，
/// 回环段采用 `set_hardware_codec_probe_unavailable` 构造零真实 GPU 依赖的确定性软启动；
/// 无 override 时 `SoftwareOnlyNoHardware -> Active` 的纯派生与 VRAM 保留语义由同用例末尾的纯函数断言覆盖。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reprobe_recovery_restores_hardware_encoder_preference() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;

    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    set_hardware_codec_probe_unavailable("probe".to_owned(), "pending".to_owned());

    let recorded = Arc::new(std::sync::Mutex::new(Vec::<EncoderBackendChoice>::new()));
    let recorded_ctor = Arc::clone(&recorded);
    let encoder_override: EncoderSelectionOverride = Arc::new(move |candidate| {
        recorded_ctor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.backend);
        match candidate.backend {
            EncoderBackendChoice::Hardware => {
                let (_, inner) = EncoderFactory::create_software_h264(candidate.config.clone())?;
                Ok((
                    CodecBackendKind::MfGenericHardware,
                    Box::new(FakeHardwareFlagEncoder { inner }),
                ))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let mut h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(false).await;
    let sid_a = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("session A")
        .session_id;
    let neg_a = h.viewer.snapshot().negotiated.expect("negotiated A");
    assert!(
        neg_a.adjustment_reasons.is_empty(),
        "门控软启动不得产生虚假降级原因：{:?}",
        neg_a.adjustment_reasons
    );
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(true),
        "因启动时门控受限而软启动，不得抹除会话原始硬编请求偏好"
    );
    assert_eq!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|b| **b == EncoderBackendChoice::Hardware)
            .count(),
        0,
        "启动期门控受限时不得尝试 Hardware 候选"
    );

    // 不销毁同一 HostRuntimeService，模拟重测恢复为具备硬件编码器。
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    // 发送保持 H.264 4:2:0 8-bit 的同编码 UpdateProfile，验证主屏主动识别 `hw_recovery_needed` 并重建恢复硬编。
    let mut recover_profile = StreamProfile::balanced();
    recover_profile.preferred_codec = VideoCodecKind::H264;
    recover_profile.chroma = ChromaSubsampling::Yuv420;
    recover_profile.color_depth = ColorDepth::Bit8;
    recover_profile.max_bitrate_kbps = 7000;
    h.bridge
        .update_profile(recover_profile)
        .expect("send same-codec UpdateProfile after reprobe");

    let recover_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let hw_count = recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|b| **b == EncoderBackendChoice::Hardware)
            .count();
        if hw_count > 0 {
            break;
        }
        assert!(
            Instant::now() < recover_deadline,
            "重测恢复后同编码 UpdateProfile 必须驱动主屏重建并尝试 Hardware 候选"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.wait_for_host_hw_encode(true).await;

    // 显式开启硬编应返回真实 accepted == true 且会话偏好为 Some(true)。
    h.bridge
        .set_hardware_codec(true)
        .expect("enable hw on active session A");
    let ack_a = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_a.accepted, "重测恢复后 SetHardwareCodec(true) 必须成功");
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(true)
    );

    // 用户主动关闭硬编后，即使护盾快照仍为 Active，也必须尊重用户关闭意图保持软编。
    h.bridge
        .set_hardware_codec(false)
        .expect("user disables hw codec");
    let ack_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_off.accepted, "SetHardwareCodec(false) 必须成功");
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(false)
    );
    h.wait_for_host_hw_encode(false).await;

    let hw_count_after_off = recorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|b| **b == EncoderBackendChoice::Hardware)
        .count();
    let mut stay_soft_profile = StreamProfile::balanced();
    stay_soft_profile.preferred_codec = VideoCodecKind::H264;
    stay_soft_profile.chroma = ChromaSubsampling::Yuv420;
    stay_soft_profile.color_depth = ColorDepth::Bit8;
    stay_soft_profile.max_bitrate_kbps = 4500;
    h.bridge
        .update_profile(stay_soft_profile)
        .expect("update profile after user disabled hw");

    let commit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let committed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid_a)
            .is_some_and(|r| r.last_committed_profile.max_bitrate_kbps == 4500);
        if committed {
            break;
        }
        assert!(
            Instant::now() < commit_deadline,
            "等待用户关闭硬编后的 UpdateProfile 提交超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|b| **b == EncoderBackendChoice::Hardware)
            .count(),
        hw_count_after_off,
        "用户主动关闭硬编后，同编码 UpdateProfile 不得再次触发 Hardware 重建"
    );
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_a),
        Some(false)
    );
    assert_eq!(h.viewer.snapshot().telemetry.host_hw_encode, Some(false));

    // 断开会话 A 并在同一 HostRuntimeService 上重连会话 B，确认未被会话 A 首次软启动锁死。
    let hw_count_before_b = recorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|b| **b == EncoderBackendChoice::Hardware)
        .count();
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = h.viewer.disconnect_and_stop("switch-to-b", sd).await;
    let (viewer_b, bridge_b) = LoopbackHarness::connect_viewer(
        h._temp.path(),
        Arc::clone(&h.viewer_ep),
        h.host_addr.clone(),
        &h.pin,
        h.host_caps.clone(),
    )
    .await;
    h.viewer = viewer_b;
    h.bridge = bridge_b;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(true).await;
    let sid_b = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("session B")
        .session_id;
    assert!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|b| **b == EncoderBackendChoice::Hardware)
            .count()
            > hw_count_before_b,
        "重测恢复后同宿主新会话 B 必须重新进入 Hardware 候选"
    );
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid_b),
        Some(true)
    );

    // 纯派生验证：无 `encoder_override` 时，`SoftwareOnlyNoHardware -> Active` 恢复应保留原始 `prefer_vram_zero_copy`。
    let raw_deps = HostRuntimeDeps {
        endpoint: Arc::clone(&h.host_ep),
        orchestrator: Arc::clone(&h.host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: create_host_power_control(),
        audio_endpoint: None,
        terminal_port: None,
        sleep_inhibitor: None,
        displays: test_displays(),
        download_dir: h._temp.path().join("dl2"),
        download_dir_resolver: {
            let p = h._temp.path().join("dl2");
            Arc::new(move || p.clone())
        },
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: true,
        prefer_vram_zero_copy: true,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|id, _| {
            Ok(Box::new(DualSyntheticCapturer {
                display_id: id,
                seq: 0,
            }))
        }),
        injector_builder: Arc::new(|_| Ok(Box::new(NoopInjector))),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let restored_eff = deps_with_effective_hardware_encoder(
        &raw_deps,
        resolve_effective_hardware_encoder_preference(
            raw_deps.prefer_hardware_encoder,
            nndesk_media::is_hardware_codec_allowed(),
            nndesk_media::platform_supports_hardware_codecs(),
            &nndesk_media::current_guard_state_snapshot(),
            false,
        ),
    );
    assert!(restored_eff.prefer_hardware_encoder);
    assert!(restored_eff.prefer_vram_zero_copy);

    h.teardown().await;
}

/// 验证桌面端 `SetHardwareCodec` 在持有非空 `effective_fallback` 时遭遇重建失败会完整回滚：
/// 开启与关闭两条路径在失败时均返回 `accepted == false`、旧运行器持续出帧，
/// 且权威 `prefer_hardware_codec`、`effective_fallback` 与 `negotiated` 三者零变化；
/// 同时验证成功切换偏好时按代次提交亦不会清空既有 `effective_fallback`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_codec_toggle_failure_preserves_orchestrator_state() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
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
            return Err(AppError::Media("injected rebuild failure".to_owned()));
        }
        match candidate.backend {
            EncoderBackendChoice::Hardware => {
                Err(AppError::Media("simulated hw init failure".to_owned()))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    let sid = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("active host session")
        .session_id;
    let session_gen = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session record")
        .session_generation;

    // 确保初始会话已持有非空 `effective_fallback`（在不支持硬编平台上补充确定性约束避免空洞断言）。
    if !matches!(
        h.host_orch.session_effective_fallback(sid),
        Some(Some(ref c)) if !c.reasons.is_empty()
    ) {
        let mut neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session for fallback")
            .negotiated;
        neg.adjustment_reasons
            .push("硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned());
        h.host_orch
            .commit_effective_stream(sid, session_gen, neg)
            .expect("commit deterministic non-empty fallback");
    }

    let before_pref = h.host_orch.session_prefers_hardware_codec(sid);
    let before_fallback = h.host_orch.session_effective_fallback(sid);
    let before_neg = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session before fail-off")
        .negotiated;
    assert!(
        matches!(before_fallback, Some(Some(ref c)) if !c.reasons.is_empty()),
        "回滚测试必须基于非空 effective_fallback"
    );

    // 1. `SetHardwareCodec(false)` 重建失败：不得提前修改权威偏好或清空 effective_fallback。
    fail_all.store(true, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(false)
        .expect("send failing SetHardwareCodec(false)");
    let ack_off_fail = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(!ack_off_fail.accepted);
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), before_pref);
    assert_eq!(h.host_orch.session_effective_fallback(sid), before_fallback);
    let after_off_fail_neg = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session after fail-off")
        .negotiated;
    assert_eq!(after_off_fail_neg, before_neg);
    h.wait_for_primary_frame().await;

    // 2. 支持平台上继续验证 `SetHardwareCodec(false)` 成功保留 `effective_fallback`，
    // 以及随后的 `SetHardwareCodec(true)` 重建失败同样零污染三项权威字段。
    if platform_supports_hardware_codecs() {
        fail_all.store(false, Ordering::SeqCst);
        h.bridge
            .set_hardware_codec(false)
            .expect("send succeeding SetHardwareCodec(false)");
        let ack_off_ok = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
        assert!(ack_off_ok.accepted);
        assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));
        assert_eq!(
            h.host_orch.session_effective_fallback(sid),
            before_fallback,
            "按代次提交偏好不得清空既有 effective_fallback"
        );

        let before_on_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session before fail-on")
            .negotiated;
        fail_all.store(true, Ordering::SeqCst);
        h.bridge
            .set_hardware_codec(true)
            .expect("send failing SetHardwareCodec(true)");
        let ack_on_fail = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
        assert!(!ack_on_fail.accepted);
        assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));
        assert_eq!(h.host_orch.session_effective_fallback(sid), before_fallback);
        let after_on_fail_neg = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .expect("session after fail-on")
            .negotiated;
        assert_eq!(after_on_fail_neg, before_on_neg);
        h.wait_for_primary_frame().await;
    }

    h.teardown().await;
}

/// 验证显式开启硬编时若启动边界最终准入翻转为拒绝，必须回收候选运行器、拒绝 ACK 并保持原软编状态。
///
/// 确定性触发方式：在硬编候选构造回调内关闭用户硬编开关，使外层首次能力检查通过后，
/// 底层启动边界最终采样到 `effective_hw_allowed == false`，覆盖真实竞态窗口而不依赖 sleep。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_hw_enable_rejects_final_admission_flip_without_pref_pollution() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    let flip_user_disabled = Arc::new(AtomicBool::new(false));
    let flip_ctor = Arc::clone(&flip_user_disabled);
    let encoder_override: EncoderSelectionOverride =
        Arc::new(move |candidate| match candidate.backend {
            EncoderBackendChoice::Hardware => {
                if flip_ctor.swap(false, Ordering::SeqCst) {
                    set_hardware_codec_user_enabled(false);
                }
                let (_, inner) = EncoderFactory::create_software_h264(candidate.config.clone())?;
                Ok((
                    CodecBackendKind::MfGenericHardware,
                    Box::new(FakeHardwareFlagEncoder { inner }),
                ))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(true).await;
    let sid = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("active host session")
        .session_id;

    // 先切到软编并固定旧运行态，确保拒绝路径必须保持该权威偏好与协商结果不变。
    h.bridge
        .set_hardware_codec(false)
        .expect("switch to software before final admission flip");
    let ack_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_off.accepted, "切换到软编应成功");
    h.wait_for_host_hw_encode(false).await;
    let before_pref = h.host_orch.session_prefers_hardware_codec(sid);
    let before_fallback = h.host_orch.session_effective_fallback(sid);
    let before_neg = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == sid)
        .expect("session before final admission flip")
        .negotiated;
    assert_eq!(before_pref, Some(false));

    flip_user_disabled.store(true, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(true)
        .expect("send SetHardwareCodec(true) with final admission flip");
    let ack_on = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(
        !ack_on.accepted,
        "最终硬编准入被拒时绝不能向主控端发送成功 ACK：{ack_on:?}"
    );
    let detail = ack_on.detail.expect("拒绝 ACK 必须携带明确原因");
    assert!(
        detail.contains("关闭硬件编解码加速"),
        "拒绝原因应说明最终准入被拒，实际：{detail}"
    );
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid),
        before_pref,
        "最终准入被拒不得污染权威 prefer_hardware_codec"
    );
    assert_eq!(
        h.host_orch.session_effective_fallback(sid),
        before_fallback,
        "最终准入被拒不得清空或改写既有 effective_fallback"
    );
    let after_neg = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == sid)
        .expect("session after final admission flip")
        .negotiated;
    assert_eq!(
        after_neg, before_neg,
        "最终准入被拒不得提交候选运行器的协商结果"
    );
    assert_eq!(h.viewer.snapshot().telemetry.host_hw_encode, Some(false));
    h.wait_for_primary_frame().await;

    h.teardown().await;
}

/// 验证真实硬编准入通过但编码器构造失败时，显式开启硬编仍保留既有软编回退与降级诊断语义。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_hw_enable_with_admitted_ctor_failure_keeps_software_fallback() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    let hw_attempted = Arc::new(AtomicBool::new(false));
    let hw_attempted_ctor = Arc::clone(&hw_attempted);
    let encoder_override: EncoderSelectionOverride =
        Arc::new(move |candidate| match candidate.backend {
            EncoderBackendChoice::Hardware => {
                hw_attempted_ctor.store(true, Ordering::SeqCst);
                Err(AppError::Media(
                    "simulated admitted hw ctor failure".to_string(),
                ))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(false).await;
    let sid = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("active host session")
        .session_id;

    h.bridge
        .set_hardware_codec(false)
        .expect("switch to software before admitted failure check");
    let ack_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_off.accepted);
    h.wait_for_host_hw_encode(false).await;
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));

    hw_attempted.store(false, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(true)
        .expect("send SetHardwareCodec(true) with admitted ctor failure");
    let ack_on = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(
        ack_on.accepted,
        "硬件已真实准入时构造失败应保留软编回退并接受偏好，不得误报准入被拒：{ack_on:?}"
    );
    assert!(
        hw_attempted.load(Ordering::SeqCst),
        "显式开启硬编必须真实尝试 Hardware 候选"
    );
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(true));
    h.wait_for_host_hw_encode(false).await;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let neg = h.viewer.snapshot().negotiated.expect("negotiated");
        if neg
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("硬件编码暂不可用"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "真实准入后硬编构造失败必须保留降级诊断，实际={:?}",
            neg.adjustment_reasons
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    h.teardown().await;
}

/// 合成 HEVC 硬件编码器夹具：产出包含 VPS/SPS/PPS/IDR 的最小 Annex-B 帧以通过宿主启动验证门，
/// 用于并发交叠测试验证 `HEVC` 协商与重建，完全不依赖物理 GPU。
#[cfg(any(windows, target_os = "macos"))]
struct FakeHardwareHevcEncoder;

#[cfg(any(windows, target_os = "macos"))]
impl nndesk_application::ports::media::VideoEncoder for FakeHardwareHevcEncoder {
    /// 返回 HEVC 编码标准标识。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::Hevc
    }
    /// 声明为硬件编码路径以覆盖 `HEVC` 硬编准入与状态提交。
    fn is_hardware(&self) -> bool {
        true
    }
    /// 忽略测试重配参数并保持成功，验证控制面与协商结果。
    fn reconfigure(
        &mut self,
        _cfg: &nndesk_application::ports::media::EncoderConfig,
    ) -> Result<(), AppError> {
        Ok(())
    }
    /// 忽略 IDR 标记请求，测试夹具每帧固定输出关键帧。
    fn request_keyframe(&mut self) {}
    /// 产出带完整 VPS/SPS/PPS/IDR 的最小 HEVC 随机访问单元，满足宿主运行器校验门禁。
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

/// 构造同时支持 H.264 与 HEVC 的能力集，用于验证并发硬软编切换与 `UpdateProfile` 交叠不丢失目标编码。
#[cfg(any(windows, target_os = "macos"))]
fn h264_hevc_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 验证当运行器启动边界真实采用的 `effective_hw_allowed == false` 且会话已存在非空自动恢复文案
/// （`"视频编码已自动恢复，当前使用 H.264。"`）时，护盾恢复为 `Active` 后的同编码 `UpdateProfile`
/// 仍能结构化触发主屏 `Hardware` 重建，不受 `effective_fallback.reasons` 文案干扰（R3-02）。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_recovery_reason_does_not_block_hw_reprobe_recovery() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;

    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    set_hardware_codec_probe_unavailable("probe".to_owned(), "pending".to_owned());

    let recorded = Arc::new(std::sync::Mutex::new(Vec::<EncoderBackendChoice>::new()));
    let recorded_ctor = Arc::clone(&recorded);
    let encoder_override: EncoderSelectionOverride = Arc::new(move |candidate| {
        recorded_ctor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.backend);
        match candidate.backend {
            EncoderBackendChoice::Hardware => {
                let (_, inner) = EncoderFactory::create_software_h264(candidate.config.clone())?;
                Ok((
                    CodecBackendKind::MfGenericHardware,
                    Box::new(FakeHardwareFlagEncoder { inner }),
                ))
            }
            EncoderBackendChoice::OpenH264Software => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let h = LoopbackHarness::start(Some(encoder_override), h264_caps()).await;
    h.wait_for_primary_frame().await;
    h.wait_for_host_hw_encode(false).await;
    let rec = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("active session");
    let sid = rec.session_id;
    let session_gen = rec.session_generation;

    // 显式写入自动恢复提示原因（非空 reasons），模拟运行期自动恢复到 H.264 软编后的状态。
    let mut recovery_neg = rec.negotiated;
    recovery_neg
        .adjustment_reasons
        .push("视频编码已自动恢复，当前使用 H.264。".to_owned());
    h.host_orch
        .commit_effective_stream(sid, session_gen, recovery_neg)
        .expect("commit auto recovery reason");
    assert!(matches!(
        h.host_orch.session_effective_fallback(sid),
        Some(Some(ref c)) if c.reasons.iter().any(|r| r == "视频编码已自动恢复，当前使用 H.264。")
    ));

    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: true,
        hw_decoder: true,
    });

    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    profile.chroma = ChromaSubsampling::Yuv420;
    profile.color_depth = ColorDepth::Bit8;
    profile.max_bitrate_kbps = 6500;
    h.bridge
        .update_profile(profile)
        .expect("send same-codec bitrate UpdateProfile");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&EncoderBackendChoice::Hardware)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "带自动恢复文案的软启动运行器在护盾恢复后必须仍可触发 Hardware 重建"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.wait_for_host_hw_encode(true).await;

    h.teardown().await;
}

/// 验证桌面端 `SetHardwareCodec` 与并发 `UpdateProfile` 交叠时（开启与关闭双方向），
/// 阻塞在重建工厂期间安装的新候选不会在放行后残留旧偏好钳制（R3-01），零真实 GPU 与固定 sleep 依赖。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_codec_toggle_overlap_with_update_profile_recomputes_negotiation() {
    let _lock = HW_GATE_TEST_LOCK.lock().await;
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
    let block_next_sw = Arc::new(AtomicBool::new(false));
    let entered_sw = Arc::new(tokio::sync::Notify::new());
    let release_sw = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let recorded_ctor = Arc::clone(&recorded);
    let block_hw_ctor = Arc::clone(&block_next_hw);
    let entered_hw_ctor = Arc::clone(&entered_hw);
    let release_hw_ctor = Arc::clone(&release_hw);
    let block_sw_ctor = Arc::clone(&block_next_sw);
    let entered_sw_ctor = Arc::clone(&entered_sw);
    let release_sw_ctor = Arc::clone(&release_sw);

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
                "等待测试放行硬件重建屏障超时"
            );
        }
        if candidate.backend == EncoderBackendChoice::OpenH264Software
            && block_sw_ctor.swap(false, Ordering::SeqCst)
        {
            entered_sw_ctor.notify_one();
            let (lock, cvar) = &*release_sw_ctor;
            let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            let res = cvar.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
            assert!(
                !res.unwrap_or_else(|p| p.into_inner()).1.timed_out(),
                "等待测试放行软件重建屏障超时"
            );
        }
        match (candidate.codec, candidate.backend) {
            (VideoCodecKind::Hevc, EncoderBackendChoice::Hardware) => Ok((
                CodecBackendKind::MfGenericHardware,
                Box::new(FakeHardwareHevcEncoder),
            )),
            (_, EncoderBackendChoice::Hardware) => {
                let (_, inner) = EncoderFactory::create_software_h264(candidate.config.clone())?;
                Ok((
                    CodecBackendKind::MfGenericHardware,
                    Box::new(FakeHardwareFlagEncoder { inner }),
                ))
            }
            (_, EncoderBackendChoice::OpenH264Software) => {
                EncoderFactory::create_software_h264(candidate.config.clone())
            }
        }
    });

    let h = LoopbackHarness::start(Some(encoder_override), h264_hevc_caps()).await;
    h.wait_for_primary_frame().await;
    let sid = h
        .host_orch
        .active_sessions()
        .into_iter()
        .next()
        .expect("active session")
        .session_id;

    // 1. 开启方向：先切到软编，再阻塞 `SetHardwareCodec(true)` 重建，期间发送 `HEVC` UpdateProfile。
    h.bridge
        .set_hardware_codec(false)
        .expect("switch to software before overlap open");
    let ack_init_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_init_off.accepted);
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));

    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    block_next_hw.store(true, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(true)
        .expect("send blocked SetHardwareCodec(true)");
    tokio::time::timeout(Duration::from_secs(5), entered_hw.notified())
        .await
        .expect("等待 SetHardwareCodec(true) 进入工厂阻塞点超时");
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid),
        Some(false),
        "阻塞期间应用层权威偏好仍必须保持 false"
    );

    let mut hevc_profile = StreamProfile::balanced();
    hevc_profile.preferred_codec = VideoCodecKind::Hevc;
    hevc_profile.chroma = ChromaSubsampling::Yuv420;
    hevc_profile.color_depth = ColorDepth::Bit8;
    hevc_profile.max_bitrate_kbps = 7000;
    h.bridge
        .update_profile(hevc_profile)
        .expect("send HEVC UpdateProfile during blocked enable");

    let install_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let installed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.current_profile.preferred_codec == VideoCodecKind::Hevc);
        if installed {
            break;
        }
        assert!(
            Instant::now() < install_deadline,
            "等待交叠 HEVC UpdateProfile 安装候选超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release_hw.1.notify_all();
    let ack_on = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_on.accepted, "SetHardwareCodec(true) 必须成功");

    let open_done_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ok = h
            .host_orch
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
            Instant::now() < open_done_deadline,
            "交叠开启硬编后最终协商与提交配置必须重算为 HEVC；当前={:?}，recorded={:?}，pref={:?}，fb={:?}",
            h.host_orch
                .active_sessions()
                .into_iter()
                .find(|r| r.session_id == sid)
                .map(|r| (
                    r.current_profile.preferred_codec,
                    r.last_committed_profile.preferred_codec,
                    r.negotiated.selected_codec,
                )),
            recorded.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            h.host_orch.session_prefers_hardware_codec(sid),
            h.host_orch.session_effective_fallback(sid),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&(VideoCodecKind::Hevc, EncoderBackendChoice::Hardware)),
        "交叠开启硬编后必须实际以 HEVC Hardware 候选重建运行器"
    );

    // 2. 关闭方向：从 HEVC + 硬编开启出发，阻塞 `SetHardwareCodec(false)` 重建，期间再发 HEVC UpdateProfile。
    *release_sw.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    block_next_sw.store(true, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(false)
        .expect("send blocked SetHardwareCodec(false)");
    tokio::time::timeout(Duration::from_secs(5), entered_sw.notified())
        .await
        .expect("等待 SetHardwareCodec(false) 进入工厂阻塞点超时");
    assert_eq!(
        h.host_orch.session_prefers_hardware_codec(sid),
        Some(true),
        "关闭重建阻塞期间应用层权威偏好仍必须保持 true"
    );

    let mut hevc_profile_2 = StreamProfile::balanced();
    hevc_profile_2.preferred_codec = VideoCodecKind::Hevc;
    hevc_profile_2.chroma = ChromaSubsampling::Yuv420;
    hevc_profile_2.color_depth = ColorDepth::Bit8;
    hevc_profile_2.max_bitrate_kbps = 7500;
    h.bridge
        .update_profile(hevc_profile_2)
        .expect("send HEVC UpdateProfile during blocked disable");

    let install_deadline_2 = Instant::now() + Duration::from_secs(5);
    loop {
        let installed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.current_profile.max_bitrate_kbps == 7500);
        if installed {
            break;
        }
        assert!(
            Instant::now() < install_deadline_2,
            "等待交叠关闭方向 HEVC UpdateProfile 安装候选超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    *release_sw.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release_sw.1.notify_all();
    let ack_off = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_off.accepted, "SetHardwareCodec(false) 必须成功");

    let close_done_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let committed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.last_committed_profile.max_bitrate_kbps == 7500);
        if committed {
            break;
        }
        assert!(
            Instant::now() < close_done_deadline,
            "等待交叠关闭方向 UpdateProfile 提交超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let final_rec = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("final session record");
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));
    assert_eq!(final_rec.negotiated.selected_codec, VideoCodecKind::H264);
    assert_eq!(final_rec.negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(final_rec.negotiated.color_depth, ColorDepth::Bit8);
    h.wait_for_host_hw_encode(false).await;

    // 3. 同格式开启交叠：当前已是 HEVC Profile + H.264 软编（`effective_fallback.codec == H264`），
    // 阻塞 `SetHardwareCodec(true)` 期间并发发送仅改码率的 HEVC UpdateProfile（`format_changed == false`），
    // 验证重算会同步 `last_committed_effective_fallback` 而不会被切换前的旧 H.264 约束钳回（R4-01）。
    assert!(
        matches!(
            h.host_orch.session_effective_fallback(sid),
            Some(Some(ref c)) if c.codec == VideoCodecKind::H264
        ),
        "第三轮前置条件必须持有旧 H.264 effective_fallback"
    );
    let hevc_hw_before_round3 = recorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|entry| **entry == (VideoCodecKind::Hevc, EncoderBackendChoice::Hardware))
        .count();
    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    block_next_hw.store(true, Ordering::SeqCst);
    h.bridge
        .set_hardware_codec(true)
        .expect("send blocked round-3 SetHardwareCodec(true)");
    tokio::time::timeout(Duration::from_secs(5), entered_hw.notified())
        .await
        .expect("等待第三轮 SetHardwareCodec(true) 进入工厂阻塞点超时");
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(false));

    let mut hevc_profile_3 = StreamProfile::balanced();
    hevc_profile_3.preferred_codec = VideoCodecKind::Hevc;
    hevc_profile_3.chroma = ChromaSubsampling::Yuv420;
    hevc_profile_3.color_depth = ColorDepth::Bit8;
    hevc_profile_3.max_bitrate_kbps = 8000;
    h.bridge
        .update_profile(hevc_profile_3)
        .expect("send same-format HEVC UpdateProfile during blocked round-3 enable");

    let install_deadline_3 = Instant::now() + Duration::from_secs(5);
    loop {
        let installed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.current_profile.max_bitrate_kbps == 8000);
        if installed {
            break;
        }
        assert!(
            Instant::now() < install_deadline_3,
            "等待第三轮同格式 HEVC UpdateProfile 安装候选超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    *release_hw.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release_hw.1.notify_all();
    let ack_on_3 = h.wait_for_ack(SystemControlKind::HardwareCodec).await;
    assert!(ack_on_3.accepted, "第三轮 SetHardwareCodec(true) 必须成功");

    let round3_done_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let committed = h
            .host_orch
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == sid)
            .is_some_and(|r| r.last_committed_profile.max_bitrate_kbps == 8000);
        if committed {
            break;
        }
        assert!(
            Instant::now() < round3_done_deadline,
            "等待第三轮同格式 HEVC UpdateProfile 提交超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let round3_rec = h
        .host_orch
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("round-3 session record");
    assert_eq!(h.host_orch.session_prefers_hardware_codec(sid), Some(true));
    assert_eq!(
        round3_rec.negotiated.selected_codec,
        VideoCodecKind::Hevc,
        "同格式交叠重算不得被旧 H.264 effective_fallback 钳回"
    );
    assert!(
        recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|entry| **entry == (VideoCodecKind::Hevc, EncoderBackendChoice::Hardware))
            .count()
            > hevc_hw_before_round3,
        "第三轮同格式交叠开启硬编后必须实际以 (Hevc, Hardware) 重建"
    );

    h.teardown().await;
}

/// 回归测试（Issue #63）：桌面内嵌宿主在会话运行期间更新 `host_capabilities` 并重新通告后，
/// 主控端快照的 `remote_video_capabilities` 必须从 H.264-only 实时更新为 HEVC+4:4:4+HDR10。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_host_readvertises_updated_video_capabilities_to_viewer_snapshot() {
    use nndesk_protocol::HostVideoCapabilities;

    let _lock = HW_GATE_TEST_LOCK.lock().await;
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);

    let h = LoopbackHarness::start(None, h264_caps()).await;
    let init_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if h.viewer.snapshot().remote_video_capabilities
            == Some(HostVideoCapabilities {
                supports_hevc: false,
                supports_yuv444: false,
                supports_hdr10: false,
            })
        {
            break;
        }
        assert!(
            Instant::now() < init_deadline,
            "等待桌面主控端收到初始 H.264-only remote_video_capabilities 超时，当前={:?}",
            h.viewer.snapshot().remote_video_capabilities
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let upgraded_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        supports_hdr10: true,
        ..h264_caps()
    };
    h.host_orch.update_host_capabilities(upgraded_caps);
    h.host_svc
        .broadcast_peer_capabilities_ext(Some(&tokio::runtime::Handle::current()));

    let update_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if h.viewer.snapshot().remote_video_capabilities
            == Some(HostVideoCapabilities {
                supports_hevc: true,
                supports_yuv444: true,
                supports_hdr10: true,
            })
        {
            break;
        }
        assert!(
            Instant::now() < update_deadline,
            "等待桌面主控端收到重通告后的 HEVC+444+HDR10 remote_video_capabilities 超时，当前={:?}",
            h.viewer.snapshot().remote_video_capabilities
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    h.teardown().await;
}

/// 回归测试（B4）：验证桌面内嵌宿主的单会话能力发布任务在热重建更新 A（HEVC 开启、
/// `hw_encode=true`/`DXGI`）阻塞在途、重叠能力降级（仅 H.264、`hw_encode=false`/`GDI`）抵达时
/// 严格串行发送且最终线上能力永远收敛为最新降级态；
/// 并验证 `force_publish` 在状态未变时仍会发送、失败时恢复 `force_publish = true` 且保留旧已发布状态。
#[tokio::test]
async fn desktop_video_capabilities_publisher_prevents_stale_hevc_overwrite() {
    use std::sync::{Mutex, atomic::AtomicUsize};

    use nndesk_desktop::host_pumps::{
        PublishedPeerCapabilitiesState, run_video_capabilities_publisher,
    };
    use nndesk_protocol::{HostVideoCapabilities, encode_host_video_capability_bits};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let hevc_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        supports_hdr10: true,
        ..h264_caps()
    };
    let h264_only = h264_caps();

    let live = Arc::new(Mutex::new((h264_only.clone(), false, "DXGI")));
    let published = Arc::new(Mutex::new(Some(PublishedPeerCapabilitiesState {
        video_caps_bits: encode_host_video_capability_bits(&h264_only),
        hw_encode: false,
        capture_backend: "DXGI",
    })));
    let notify = Arc::new(Notify::new());
    let force_publish = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(Mutex::new(
        Vec::<(HostVideoCapabilities, bool, String)>::new(),
    ));
    let a_started = Arc::new(Notify::new());
    let release_a = Arc::new(Notify::new());
    let sends = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicBool::new(false));

    let live_r = Arc::clone(&live);
    let in_flight_s = Arc::clone(&in_flight);
    let max_in_flight_s = Arc::clone(&max_in_flight);
    let delivered_s = Arc::clone(&delivered);
    let a_started_s = Arc::clone(&a_started);
    let release_a_s = Arc::clone(&release_a);
    let sends_s = Arc::clone(&sends);
    let fail_next_s = Arc::clone(&fail_next);

    let task = tokio::spawn(run_video_capabilities_publisher(
        Arc::clone(&notify),
        Arc::clone(&force_publish),
        Arc::clone(&published),
        cancel.clone(),
        move || live_r.lock().expect("live").clone(),
        move |caps, hw_encode, capture_backend| {
            let in_flight = Arc::clone(&in_flight_s);
            let max_in_flight = Arc::clone(&max_in_flight_s);
            let delivered = Arc::clone(&delivered_s);
            let a_started = Arc::clone(&a_started_s);
            let release_a = Arc::clone(&release_a_s);
            let sends = Arc::clone(&sends_s);
            let fail_next = Arc::clone(&fail_next_s);
            async move {
                let n = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(n, Ordering::SeqCst);
                if sends.fetch_add(1, Ordering::SeqCst) == 0 {
                    a_started.notify_one();
                    release_a.notified().await;
                }
                let ok = !fail_next.swap(false, Ordering::SeqCst);
                if ok {
                    let msg = nndesk_desktop::host_net_diag::build_host_peer_capabilities_ext(
                        hw_encode,
                        capture_backend,
                        &caps,
                    );
                    let info = nndesk_protocol::PeerCapabilitiesExtInfo::from_message(&msg)
                        .expect("ext info");
                    delivered.lock().expect("delivered").push((
                        info.host_video_capabilities().expect("video caps"),
                        info.hw_encode,
                        info.capture_backend,
                    ));
                }
                in_flight.fetch_sub(1, Ordering::SeqCst);
                ok
            }
        },
    ));

    *live.lock().expect("live") = (hevc_caps, true, "DXGI");
    force_publish.store(true, Ordering::Release);
    notify.notify_one();
    tokio::time::timeout(Duration::from_secs(2), a_started.notified())
        .await
        .expect("A started");

    *live.lock().expect("live") = (h264_only.clone(), false, "GDI");
    notify.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(in_flight.load(Ordering::SeqCst), 1);

    release_a.notify_one();
    let deadline = Instant::now() + Duration::from_secs(2);
    while delivered.lock().expect("delivered").len() < 2 {
        assert!(Instant::now() < deadline, "wait for B delivered");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(
        delivered.lock().expect("delivered").last().cloned(),
        Some((
            HostVideoCapabilities {
                supports_hevc: false,
                supports_yuv444: false,
                supports_hdr10: false,
            },
            false,
            "GDI".to_owned(),
        ))
    );
    let expected_h264 = PublishedPeerCapabilitiesState {
        video_caps_bits: encode_host_video_capability_bits(&h264_only),
        hw_encode: false,
        capture_backend: "GDI",
    };
    assert_eq!(*published.lock().expect("published"), Some(expected_h264));

    // 状态未变时 force_publish=true 仍须触发发送；发送失败时必须恢复 force_publish=true。
    fail_next.store(true, Ordering::SeqCst);
    force_publish.store(true, Ordering::Release);
    notify.notify_one();
    let fail_deadline = Instant::now() + Duration::from_secs(2);
    while sends.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < fail_deadline, "wait for forced fail");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(force_publish.load(Ordering::Acquire));
    assert_eq!(*published.lock().expect("published"), Some(expected_h264));

    notify.notify_one();
    let retry_deadline = Instant::now() + Duration::from_secs(2);
    while delivered.lock().expect("delivered").len() < 3 {
        assert!(Instant::now() < retry_deadline, "wait for forced retry");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!force_publish.load(Ordering::Acquire));
    assert_eq!(
        delivered.lock().expect("delivered").last().cloned(),
        Some((
            HostVideoCapabilities {
                supports_hevc: false,
                supports_yuv444: false,
                supports_hdr10: false,
            },
            false,
            "GDI".to_owned(),
        ))
    );

    // 普通通知在状态未变且 force_publish=false 时不重复发送。
    let before_noop = sends.load(Ordering::SeqCst);
    notify.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(sends.load(Ordering::SeqCst), before_noop);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("task exited")
        .expect("join ok");
}
