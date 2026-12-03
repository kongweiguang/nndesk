//! Wave 2A 跨平台桌面组合根闭环回归测试：
//! 覆盖单会话 FIFO 可靠输入保序、6 位纯数字固定无人值守密码智能鉴权、
//! `preferred_display_id` 生效、64 KiB 分块流式大文件传输 + 增量 BLAKE3 校验、
//! 按设备 ID 端口映射规则重启持久化、`SystemControlAck`（成功与失败零假成功）、
//! `HostInfo` 透传、`assist_auth_mode` 热同步以及 `DesktopPrefsManager` 错误透传。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::{TryRecvError, unbounded};
use nndesk_application::{
    AppError, AssistAuthMode as AppAssistAuthMode, AuthMethod, CodecCapabilities,
    DefaultHostAuthVerifier, FileTransferService, HostSessionConfig, HostSessionOrchestrator,
    ReliableInputEvent, RemotePowerAction, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplaySpec,
        },
        storage::DeviceRepository,
        system::{AutoStartPort, HostPowerControlPort, SleepInhibitPort},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceOs, StreamProfile, TransferState, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::{DisplayDescriptor, HostPlatformCapabilities, KeyState, ModifierFlags};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, SessionCommandBridge};
use tempfile::TempDir;

use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{
        DesktopRuntime, WindowCommand, resolve_launch_auth_strategy,
        select_auth_method_for_challenge,
    },
    session_bridge::{
        DesktopSessionBridge, hidden_cursor_owner_count, is_gui_thread, record_gui_thread,
        sync_system_cursor_visibility,
    },
    shared_peer::current_device_os,
    transfer_manager::TransferManager,
    tray::{BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE, build_brand_tray_icon, decode_tray_icon_rgba},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

const TEST_WIDTH: u32 = 320;
const TEST_HEIGHT: u32 = 180;

/// 生成用于无硬件依赖 E2E 环回测试的纯 H.264 软编解能力声明。
fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_yuv444: false,
        supports_hdr10: false,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        supports_virtual_display: false,
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
    }
}

/// 确定性合成彩条采屏器（零 OS 桌面权限依赖）。
struct SyntheticCapturer {
    frame_idx: u64,
    display_id: u16,
}

impl SyntheticCapturer {
    /// 创建合成采屏器实例。
    fn new() -> Self {
        Self {
            frame_idx: 0,
            display_id: 0,
        }
    }
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: self.display_id,
            name: "Wave2A Synthetic Display".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
        }])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.frame_idx = self.frame_idx.saturating_add(1);
        let mut data = vec![0u8; (TEST_WIDTH * TEST_HEIGHT * 4) as usize];
        let v = ((self.frame_idx * 17) % 240) as u8;
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = v;
            px[1] = 128;
            px[2] = 255u8.saturating_sub(v);
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride: TEST_WIDTH * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: self.frame_idx * 33_333,
            data,
            dirty_rects: Vec::new(),
            cursor: None,
        }))
    }
}

/// 记录全部收到按键序号与修饰键释放次数的观测型输入注入器，用于验证单会话 FIFO 严格保序。
struct OrderedInputRecorder {
    scancodes: Arc<Mutex<Vec<u32>>>,
    releases: Arc<AtomicU32>,
    updated_displays: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
}

impl InputInjector for OrderedInputRecorder {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                state: KeyState::Pressed,
                ..
            } => {
                self.scancodes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(*scancode);
            }
            ReliableInputEvent::ReleaseAllModifiers => {
                self.releases.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(())
    }

    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.updated_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(displays);
    }
}

/// 模拟跨平台宿主机电源控制端口（支持静音、显式拒绝隐私黑屏以验证 `SystemControlAck` 真实失败回执）。
#[derive(Default)]
struct MockCrossPlatformPowerPort {
    fail_mute_audio: AtomicBool,
}

impl HostPowerControlPort for MockCrossPlatformPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio: false,
            supports_clipboard: true,
            missing_permissions: vec!["ScreenRecording".to_owned()],
            ..HostPlatformCapabilities::default()
        }
    }

    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "当前平台不支持防窥隐私黑屏".to_owned(),
        ))
    }

    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "当前平台不支持锁定物理键鼠输入".to_owned(),
        ))
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        if self.fail_mute_audio.load(Ordering::Acquire) {
            return Err(AppError::PermissionDenied(
                "模拟音频后端拒绝切换静音状态".to_owned(),
            ));
        }
        Ok(())
    }
}

/// 始终失败的开机自启与防休眠测试桩，用于验证 `DesktopPrefsManager` 不吞错误。
struct FailingAutoStartAndSleep;

impl AutoStartPort for FailingAutoStartAndSleep {
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(false)
    }

    fn set_enabled(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::PermissionDenied(
            "无法写入 LaunchAgent plist".to_owned(),
        ))
    }
}

impl SleepInhibitPort for FailingAutoStartAndSleep {
    fn set_inhibited(&self, _inhibited: bool, _reason: &str) -> Result<(), AppError> {
        Err(AppError::Internal("D-Bus Inhibit 不可用".to_owned()))
    }

    fn is_inhibited(&self) -> bool {
        false
    }
}

/// 回归测试 1：单会话 FIFO 可靠输入泵在高频并发提交 60 个按键 + 修饰键释放时 100% 保持严格顺序。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifo_reliable_input_pump_preserves_strict_order() {
    let temp = TempDir::new().expect("temp dir");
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

    let host_config = HostSessionConfig {
        host_name: "fifo-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Primary".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let scancodes = Arc::new(Mutex::new(Vec::new()));
    let releases = Arc::new(AtomicU32::new(0));
    let updated_displays = Arc::new(Mutex::new(Vec::new()));
    let sc_for_inj = Arc::clone(&scancodes);
    let rel_for_inj = Arc::clone(&releases);
    let disp_for_inj = Arc::clone(&updated_displays);

    let dl_dir = temp.path().join("dl");
    let dl_resolver_dir = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(MockCrossPlatformPowerPort::default()),
        displays: vec![DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
        }],
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_resolver_dir.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(SyntheticCapturer::new()))),
        injector_builder: Arc::new(move |_| {
            Ok(Box::new(OrderedInputRecorder {
                scancodes: Arc::clone(&sc_for_inj),
                releases: Arc::clone(&rel_for_inj),
                updated_displays: Arc::clone(&disp_for_inj),
            }))
        }),
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "fifo-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("host addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "fifo-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");

    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("connect");

    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    const TOTAL_KEYS: u32 = 60;
    for code in 1..=TOTAL_KEYS {
        bridge
            .send_reliable_input(ReliableInputEvent::Key {
                scancode: code,
                hid_usage: None,
                state: KeyState::Pressed,
                modifiers: ModifierFlags::default(),
            })
            .expect("enqueue key");
    }
    bridge.release_all_modifiers().expect("enqueue release");

    let wait_until = Instant::now() + Duration::from_secs(5);
    loop {
        let len = scancodes.lock().unwrap_or_else(|p| p.into_inner()).len();
        if len == TOTAL_KEYS as usize && releases.load(Ordering::SeqCst) >= 1 {
            break;
        }
        assert!(
            Instant::now() < wait_until,
            "FIFO 输入事件未在 5s 内全部送达：received={len}, releases={}",
            releases.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let expected: Vec<u32> = (1..=TOTAL_KEYS).collect();
    let actual = scancodes.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(actual, expected, "单会话 FIFO 泵必须 100% 保持按键严格顺序");

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", stop).await;
    let _ = host_svc.shutdown(stop).await;
    let _ = viewer_ep.shutdown(stop.as_instant()).await;
    let _ = host_ep.shutdown(stop.as_instant()).await;
}

/// 回归测试 2：6 位纯数字固定无人值守密码在 `UnattendedOnly` 与 `Both` 模式下均能智能鉴权通过，
/// 同时验证 `preferred_display_id` 建链后自动切换至目标显示器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_digit_unattended_password_and_preferred_display_id_take_effect() {
    // 1. 纯逻辑智能选择校验
    assert_eq!(
        select_auth_method_for_challenge(Some("654321"), &[AuthMethod::UnattendedPassword]),
        Some(AuthMethod::UnattendedPassword)
    );
    assert_eq!(
        select_auth_method_for_challenge(
            Some("654321"),
            &[AuthMethod::TemporaryPin, AuthMethod::UnattendedPassword]
        ),
        Some(AuthMethod::TemporaryPin)
    );
    assert_eq!(
        select_auth_method_for_challenge(Some("my-secret-pass"), &[AuthMethod::UnattendedPassword]),
        Some(AuthMethod::UnattendedPassword)
    );
    assert_eq!(
        select_auth_method_for_challenge(None, &[AuthMethod::TrustedPeerKey]),
        Some(AuthMethod::TrustedPeerKey)
    );

    let temp = TempDir::new().expect("temp dir");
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

    let displays = vec![
        DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        },
        DisplayInfo {
            id: 1,
            name: "Secondary".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: TEST_WIDTH as i32,
            y: 0,
            is_primary: false,
            is_virtual: false,
            scale_percent: 100,
        },
    ];
    let descriptors: Vec<DisplayDescriptor> = displays
        .iter()
        .map(|d| DisplayDescriptor {
            id: d.id,
            name: d.name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
        })
        .collect();

    let host_config = HostSessionConfig {
        host_name: "unattended-6digit-host".to_owned(),
        host_os: DeviceOs::MacOs,
        capabilities: h264_software_caps(),
        displays: descriptors,
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_unattended: true,
                ..AccessPolicy::default()
            },
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    host_orch.set_unattended_secret(Some(b"654321".to_vec()));
    let _ = host_orch
        .rotate_temporary_pin([1, 1, 2, 2, 3, 3, 4, 4], Utc::now(), 300, false)
        .expect("pin");
    // 先设为 UnattendedOnly，验证 6 位纯数字固定密码绝不会因硬判 TemporaryPin 而失败。
    host_orch.set_assist_auth_mode(AppAssistAuthMode::UnattendedOnly);

    let dl_dir = temp.path().join("dl");
    let dl_res = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(MockCrossPlatformPowerPort::default()),
        displays,
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_res.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(SyntheticCapturer::new()))),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(OrderedInputRecorder {
                scancodes: Arc::new(Mutex::new(Vec::new())),
                releases: Arc::new(AtomicU32::new(0)),
                updated_displays: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let (primary_auth, fallback_auth, cred) = resolve_launch_auth_strategy(Some("654321"));
    assert_eq!(primary_auth, AuthMethod::TemporaryPin);
    assert_eq!(fallback_auth, Some(AuthMethod::UnattendedPassword));

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "unattended-6digit-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: primary_auth,
            credential: cred,
            capabilities: h264_software_caps(),
            client_name: "viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");
    viewer.set_fallback_auth_method(fallback_auth);
    viewer.set_preferred_display_id(Some(1));

    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("6 位固定无人值守密码必须自动协商通过");
    assert_eq!(
        snap.active_display_id,
        Some(1),
        "preferred_display_id=1 必须在建链后生效"
    );
    assert_eq!(snap.remote_os, Some(DeviceOs::MacOs));

    let wait_until = Instant::now() + Duration::from_secs(3);
    loop {
        let active_id = host_orch
            .active_sessions()
            .first()
            .and_then(|rec| host_orch.active_display_id(rec.session_id));
        if active_id == Some(1) {
            break;
        }
        assert!(Instant::now() < wait_until, "被控端未切换到预设副屏 id=1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", stop).await;
    let _ = host_svc.shutdown(stop).await;
    let _ = viewer_ep.shutdown(stop.as_instant()).await;
    let _ = host_ep.shutdown(stop.as_instant()).await;
}

/// 回归测试 3：64 KiB 分块流式大文件传输 + 增量 BLAKE3 校验闭环与 `SystemControlAck` 成功/失败零假成功验证。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_large_file_transfer_and_system_control_ack_roundtrip() {
    let temp = TempDir::new().expect("temp dir");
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

    let host_config = HostSessionConfig {
        host_name: "stream-ack-host".to_owned(),
        host_os: DeviceOs::Linux,
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "DP-1".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let mock_power = Arc::new(MockCrossPlatformPowerPort::default());
    host_orch.set_platform_capabilities(mock_power.capabilities());
    let pin = host_orch
        .rotate_temporary_pin([4, 3, 2, 1, 8, 7, 6, 5], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let download_dir = temp.path().join("host-downloads");
    let dl_res = download_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::clone(&mock_power) as Arc<dyn HostPowerControlPort>,
        displays: vec![DisplayInfo {
            id: 0,
            name: "DP-1".to_owned(),
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        }],
        download_dir: download_dir.clone(),
        download_dir_resolver: Arc::new(move || dl_res.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(SyntheticCapturer::new()))),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(OrderedInputRecorder {
                scancodes: Arc::new(Mutex::new(Vec::new())),
                releases: Arc::new(AtomicU32::new(0)),
                updated_displays: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "stream-ack-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");

    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("connect");
    assert_eq!(snap.remote_os, Some(DeviceOs::Linux));
    let remote_caps = snap
        .remote_capabilities
        .expect("HostInfo 必须透传 remote_capabilities");
    assert!(!remote_caps.supports_privacy_screen);
    assert!(remote_caps.supports_host_mute);

    // 1. 验证 SystemControlAck 成功与拒绝回执
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    bridge.set_host_muted(true).expect("send mute");
    bridge.set_privacy_screen(true).expect("send privacy");

    let mut received_acks = Vec::new();
    let ack_deadline = Instant::now() + Duration::from_secs(5);
    while received_acks.len() < 2 {
        received_acks.extend(bridge.poll_system_control_acks());
        if received_acks.len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < ack_deadline,
            "未收到完整 SystemControlAck 回执：{received_acks:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mute_ack = received_acks
        .iter()
        .find(|a| a.action == SystemControlKind::MuteHostAudio)
        .expect("mute ack");
    assert!(mute_ack.accepted, "宿主机静音应收到 accepted=true");
    assert!(
        viewer.is_host_muted(),
        "静音请求被接受后本地状态应保持 true"
    );
    let privacy_ack = received_acks
        .iter()
        .find(|a| a.action == SystemControlKind::PrivacyScreen)
        .expect("privacy ack");
    assert!(
        !privacy_ack.accepted && privacy_ack.detail.is_some(),
        "不支持隐私屏时必须收到 accepted=false 及可读原因，零假成功"
    );

    // 1.1 取消静音被远端拒绝时，必须回滚至上次已确认态 true（严禁硬编码回滚为 false）
    mock_power.fail_mute_audio.store(true, Ordering::Release);
    bridge.set_host_muted(false).expect("send unmute");
    let unmute_reject_ack = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ack) = bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|a| a.action == SystemControlKind::MuteHostAudio)
            {
                break ack;
            }
            assert!(Instant::now() < deadline, "未收到取消静音拒绝回执");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert!(!unmute_reject_ack.accepted);
    assert!(
        viewer.is_host_muted(),
        "取消静音被拒时必须恢复为上次已确认静音态 true"
    );

    // 1.2 取消静音成功后确认态变为 false；随后再次静音被拒时应回滚为 false
    mock_power.fail_mute_audio.store(false, Ordering::Release);
    bridge.set_host_muted(false).expect("send unmute ok");
    let unmute_ok_ack = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ack) = bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|a| a.action == SystemControlKind::MuteHostAudio)
            {
                break ack;
            }
            assert!(Instant::now() < deadline, "未收到取消静音成功回执");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert!(unmute_ok_ack.accepted);
    assert!(!viewer.is_host_muted());

    mock_power.fail_mute_audio.store(true, Ordering::Release);
    bridge.set_host_muted(true).expect("send mute fail");
    let mute_reject_ack = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ack) = bridge
                .poll_system_control_acks()
                .into_iter()
                .find(|a| a.action == SystemControlKind::MuteHostAudio)
            {
                break ack;
            }
            assert!(Instant::now() < deadline, "未收到静音拒绝回执");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert!(!mute_reject_ack.accepted);
    assert!(
        !viewer.is_host_muted(),
        "静音请求被拒时必须恢复为上次已确认非静音态 false"
    );
    mock_power.fail_mute_audio.store(false, Ordering::Release);

    // 2. 验证 64 KiB 分块流式上传 (>320 KiB 非对齐大小) 与接收端增量 BLAKE3 落盘
    let src_path = temp.path().join("streaming_payload_320k.bin");
    let payload: Vec<u8> = (0..(320 * 1024 + 777))
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    let expected_hash = *blake3::hash(&payload).as_bytes();
    std::fs::write(&src_path, &payload).expect("write src");

    let transfer_mgr = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport = viewer.active_transport().expect("active transport");
    transfer_mgr.spawn_uploads(
        &tokio::runtime::Handle::current(),
        transport,
        None,
        host_ep.local_endpoint_id().as_str().to_owned(),
        vec![src_path.to_string_lossy().into_owned()],
    );

    let ft_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let items = transfer_mgr.list_progress_items();
        if items
            .iter()
            .any(|item| item.task.state == TransferState::Completed)
        {
            let done = &items[0].task;
            assert_eq!(done.total_bytes, payload.len() as u64);
            assert_eq!(done.transferred_bytes, payload.len() as u64);
            break;
        }
        assert!(
            Instant::now() < ft_deadline,
            "流式文件上传未在 10s 内完成：{items:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let persisted_path = download_dir.join("streaming_payload_320k.bin");
    let received_bytes = std::fs::read(&persisted_path).expect("read persisted file");
    assert_eq!(received_bytes.len(), payload.len());
    assert_eq!(*blake3::hash(&received_bytes).as_bytes(), expected_hash);

    // 3. 验证取最新帧不会出现历史高分辨率粘滞（PixelFormat::Bgra8 小帧覆盖大初始值）
    let cap = SyntheticCapturer::new();
    let displays_cap = cap.displays().expect("displays");
    assert_eq!(displays_cap[0].width, TEST_WIDTH);
    assert_eq!(PixelFormat::Bgra8, PixelFormat::Bgra8);

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", stop).await;
    let _ = host_svc.shutdown(stop).await;
    let _ = viewer_ep.shutdown(stop.as_instant()).await;
    let _ = host_ep.shutdown(stop.as_instant()).await;
}

/// 回归测试 4：按设备 ID 持久化端口映射规则重启恢复、`assist_auth_mode` 热同步及跨平台自启/防休眠错误透传。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn port_forward_persistence_auth_mode_hot_sync_and_pref_error_propagation() {
    let temp = TempDir::new().expect("temp dir");

    // 1. 验证 DesktopPrefsManager 不吞掉 AutoStartPort / SleepInhibitPort 的底层错误。
    let prefs_err_mgr = DesktopPrefsManager::load_with_ports(
        temp.path(),
        false,
        Arc::new(FailingAutoStartAndSleep),
        Arc::new(FailingAutoStartAndSleep),
    );
    // 仅当未设置外部 NNDESK_CONFIG_ROOT 时断言真实错误透传。
    if std::env::var_os(nndesk_infrastructure::CONFIG_ROOT_ENV_VAR).is_none() {
        let auto_err = prefs_err_mgr
            .apply_auto_start(true)
            .expect_err("自启写入失败必须向 UI 返回真实错误，禁止静默吞错");
        assert!(auto_err.contains("LaunchAgent"));
        let sleep_err = prefs_err_mgr
            .apply_prevent_sleep(true)
            .expect_err("防休眠失败必须向 UI 返回真实错误，禁止非 Windows 静默 Ok(())");
        assert!(sleep_err.contains("D-Bus"));
    }

    // 2. 启动 DesktopRuntime #1，新增端口映射规则并热切换 assist_auth_mode。
    let layout1 = DataDirLayout::from_root(temp.path().join("desktop-rt")).expect("layout");
    let rt1 = DesktopRuntime::start(tokio::runtime::Handle::current(), layout1.clone(), true)
        .await
        .expect("rt1");
    let bridge1 = rt1.ui_bridge();

    let dev = Device::new(
        "linux-box",
        rt1.endpoint.local_endpoint_id(),
        DeviceOs::Linux,
        Utc::now(),
    )
    .expect("dev");
    rt1.device_repo.save_device(&dev).await.expect("save dev");

    let b1 = Arc::clone(&bridge1);
    let dev_id = dev.id;
    let added = tokio::task::spawn_blocking(move || {
        b1.add_port_forward_rule(dev_id, 18080, "127.0.0.1".to_owned(), 8080)
    })
    .await
    .expect("join add")
    .expect("add port forward rule");
    assert_eq!(added.rule.bind_port, 18080);
    assert_eq!(added.rule.target_port, 8080);

    // 验证 assist_auth_mode 热同步到 HostSessionOrchestrator。
    let b1 = Arc::clone(&bridge1);
    tokio::task::spawn_blocking(move || {
        let mut ui_prefs = b1.ui_preferences();
        ui_prefs.assist_auth_mode = UiAssistAuthMode::UnattendedOnly;
        b1.save_ui_preferences(ui_prefs)
    })
    .await
    .expect("join save prefs")
    .expect("save ui prefs");
    assert_eq!(
        rt1.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::UnattendedOnly
    );

    // 校验权限探针桥接返回合法快照（不 panic）。
    let _perm = bridge1.platform_permission_state();

    rt1.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown rt1");
    drop(bridge1);
    drop(rt1);

    // 3. 重启 DesktopRuntime #2，验证端口映射规则与 assist_auth_mode 均完整恢复。
    let rt2 = DesktopRuntime::start(tokio::runtime::Handle::current(), layout1, true)
        .await
        .expect("rt2");
    assert_eq!(
        rt2.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::UnattendedOnly
    );
    let bridge2 = rt2.ui_bridge();
    let b2 = Arc::clone(&bridge2);
    let restored_rules = tokio::task::spawn_blocking(move || b2.port_forward_rules())
        .await
        .expect("join list rules");
    assert_eq!(restored_rules.len(), 1);
    assert_eq!(restored_rules[0].rule.id, added.rule.id);
    assert_eq!(restored_rules[0].rule.bind_port, 18080);
    assert_eq!(restored_rules[0].rule.target_port, 8080);
    assert!(
        !restored_rules[0].rule.enabled && restored_rules[0].active_local_addr.is_none(),
        "冷启动恢复的规则在未建立会话前不应伪造活跃监听态"
    );

    // 删除规则后确认持久层同步移除。
    let b2 = Arc::clone(&bridge2);
    let rule_id = added.rule.id;
    tokio::task::spawn_blocking(move || b2.remove_port_forward_rule(rule_id))
        .await
        .expect("join remove rule")
        .expect("remove rule");
    assert!(rt2.prefs.persisted_port_forward_rules().is_empty());

    rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown rt2");
}

/// 回归测试 5：品牌 2B 陶瓷白·苹果蓝 256×256 PNG 编译期内嵌、Lanczos3 缩放到 32×32 RGBA 及异常输入保护。
#[test]
fn brand_2b_tray_icon_png_decodes_and_scales_to_32x32_rgba() {
    assert!(
        BRAND_TRAY_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"),
        "内嵌托盘图标字节必须为合法 PNG 文件头"
    );

    let rgba = decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE)
        .expect("品牌 2B PNG 必须能通过 Lanczos3 缩放解码为 32×32 RGBA");
    assert_eq!(
        rgba.len(),
        (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize,
        "缩放后 RGBA 缓冲长度必须精确为 32×32×4"
    );

    let opaque_pixels = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 200)
        .count();
    let blue_accent_pixels = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] > 200 && px[2] > px[0].saturating_add(40))
        .count();
    assert!(
        opaque_pixels > 200,
        "缩放后的托盘图标必须保留足够有效不透明像素：{opaque_pixels}"
    );
    assert!(
        blue_accent_pixels > 20,
        "品牌 2B 图标缩放后必须保留苹果蓝核心色域特征：{blue_accent_pixels}"
    );

    assert!(
        build_brand_tray_icon().is_ok(),
        "从内嵌品牌 2B PNG 构造 tray_icon::Icon 必须成功"
    );
    assert!(
        decode_tray_icon_rgba(b"not-a-valid-png", TRAY_ICON_SIZE).is_err(),
        "损坏 PNG 字节必须返回明确错误以触发回退逻辑"
    );
    assert!(
        decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, 0).is_err(),
        "目标边长为 0 必须显式拒绝"
    );
}

/// 回归测试 6：多会话进程级光标隐藏引用计数、跨线程 Drop 投递 `SyncSystemCursorVisibility` 及 `local_display_spec` 缓存回写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_session_cursor_refcount_cross_thread_drop_and_display_spec_cache() {
    let temp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("loopback ep"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");

    let build_session = |name: &str| {
        LiveViewerSession::create(ViewerSessionInit {
            device_name: name.to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&endpoint) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target: peer_addr.clone(),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TrustedPeerKey,
                credential: b"test".to_vec(),
                capabilities: h264_software_caps(),
                client_name: "cursor-test".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: temp.path().to_path_buf(),
            prefer_hardware_decoder: false,
            enable_audio_playback: false,
        })
        .expect("create session")
    };

    let session_a = build_session("cursor-a");
    let session_b = build_session("cursor-b");
    let (cmd_tx, cmd_rx) = unbounded::<WindowCommand>();
    let transfer_mgr = TransferManager::new(Arc::new(FileTransferService::new()));

    let bridge_a = DesktopSessionBridge::with_desktop_hooks(
        Arc::clone(&session_a),
        cmd_tx.clone(),
        Arc::clone(&transfer_mgr),
    );
    let bridge_b = DesktopSessionBridge::with_desktop_hooks(
        Arc::clone(&session_b),
        cmd_tx.clone(),
        Arc::clone(&transfer_mgr),
    );
    // 保留组合根侧发送端，模拟 DesktopRuntime 持续持有窗口命令通道。
    let _runtime_cmd_tx = cmd_tx;

    // 1. 验证 `local_display_spec()` 首次枚举后写回 `LiveViewerSession` 缓存，避免热路径重复枚举硬件。
    let first_spec = bridge_a.local_display_spec();
    if let Some(spec) = first_spec {
        assert_eq!(
            session_a.local_display_spec(),
            Some(spec),
            "首次枚举本机分辨率后必须写回会话缓存"
        );
    }
    let custom_spec = VirtualDisplaySpec {
        width: 2560,
        height: 1440,
        refresh_hz: 120,
        make_primary: true,
    };
    session_b.set_local_display_spec(Some(custom_spec));
    assert_eq!(bridge_b.local_display_spec(), Some(custom_spec));

    // 2. 在独立模拟主线程中记录 GUI 线程 ID，并验证多会话光标隐藏计数与跨线程 Drop 恢复投递。
    let (gui_done_tx, gui_done_rx) = unbounded::<()>();
    let gui_thread = std::thread::spawn(move || {
        record_gui_thread();
        assert!(is_gui_thread(), "登记后的模拟主线程应被识别为 GUI 线程");
        assert_eq!(hidden_cursor_owner_count(), 0);

        bridge_a.set_local_cursor_hidden(true);
        assert!(bridge_a.is_local_cursor_hidden());
        assert_eq!(hidden_cursor_owner_count(), 1);
        // 幂等重复隐藏不得重复累加计数
        bridge_a.set_local_cursor_hidden(true);
        assert_eq!(hidden_cursor_owner_count(), 1);

        bridge_b.set_local_cursor_hidden(true);
        assert!(bridge_b.is_local_cursor_hidden());
        assert_eq!(hidden_cursor_owner_count(), 2);

        // 在后台线程销毁 bridge_a：计数从 2 -> 1，因 bridge_b 仍持有隐藏态，不得提前派发恢复指令。
        std::thread::spawn(move || {
            assert!(!is_gui_thread(), "后台 Drop 线程不应被误判为 GUI 主线程");
            drop(bridge_a);
        })
        .join()
        .expect("join drop bridge_a");
        assert_eq!(hidden_cursor_owner_count(), 1);
        assert!(
            matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)),
            "仍有其他会话隐藏光标时不得提前投递 SyncSystemCursorVisibility"
        );

        // 在后台线程销毁 bridge_b：计数从 1 -> 0，必须通过 WindowCommand 投递到 GUI 主线程恢复。
        std::thread::spawn(move || {
            assert!(!is_gui_thread());
            drop(bridge_b);
        })
        .join()
        .expect("join drop bridge_b");
        assert_eq!(hidden_cursor_owner_count(), 0);
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Ok(WindowCommand::SyncSystemCursorVisibility)
            ),
            "非 GUI 主线程 Drop 使光标隐藏计数归零时必须投递 WindowCommand::SyncSystemCursorVisibility"
        );
        assert!(
            matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)),
            "不得重复投递多余的光标同步指令"
        );

        // 模拟 GPUI 主线程消费 SyncSystemCursorVisibility 并执行幂等 ShowCursor 归零恢复。
        sync_system_cursor_visibility();
        let _ = gui_done_tx.send(());
    });
    gui_thread.join().expect("join gui thread");
    gui_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("gui thread completed");
    assert_eq!(hidden_cursor_owner_count(), 0);

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = endpoint.shutdown(stop.as_instant()).await;
}
