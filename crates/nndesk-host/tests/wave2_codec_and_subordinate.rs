//! Wave 2 `nndesk-host` 软编偏好钳制（`SetHardwareCodec(false)` + `UpdateProfile`）与单连接从属副屏同步回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{DataDirLayout, MemoryMasterKeyProvider};
use nndesk_protocol::{CodecCapabilities, FrameFlags, ReliableInputEvent};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Result<Self, Box<dyn Error>> {
        let p = std::env::temp_dir().join(format!("nndesk-host-wave2-{}", Uuid::new_v4()));
        fs::create_dir_all(&p)?;
        Ok(Self(p))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DualSyntheticCapturer {
    display_id: u16,
    seq: Arc<AtomicU32>,
}

impl ScreenCapturer for DualSyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(two_displays())
    }
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let w = 320u32;
        let h = 240u32;
        let stride = w * 4;
        let idx = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut data = vec![0u8; (stride * h) as usize];
        let base = if self.display_id == 0 { 50u8 } else { 200u8 };
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = base.wrapping_add((idx & 0x3F) as u8);
            px[1] = 90;
            px[2] = 140;
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: w,
            height: h,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

struct DummyInjector;

impl InputInjector for DummyInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

fn two_displays() -> Vec<DisplayInfo> {
    vec![
        DisplayInfo {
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
        },
        DisplayInfo {
            id: 1,
            name: "Host-1".to_owned(),
            model_name: None,
            width: 320,
            height: 240,
            refresh_hz: 60,
            x: 320,
            y: 0,
            is_primary: false,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_host_software_codec_clamps_profile_and_syncs_subordinate_stream() -> TestResult {
    let dir = TempDirGuard::new()?;
    let layout = DataDirLayout::from_root(&dir.0)?;
    let seq = Arc::new(AtomicU32::new(0));
    let seq_cap = Arc::clone(&seq);

    let capturer_factory: CapturerFactoryFn = Arc::new(move |display_id, _| {
        Ok(Box::new(DualSyntheticCapturer {
            display_id,
            seq: Arc::clone(&seq_cap),
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(|_| Ok(Box::new(DummyInjector)));

    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.displays_override = Some(two_displays());
    cfg.prefer_hardware_encoder = false;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.capturer_factory = Some(capturer_factory);
    cfg.injector_factory = Some(injector_factory);

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    // 模拟宿主静态支持 Hevc + Yuv444 + Bit10，验证软编模式下不会被 UpdateProfile 击穿
    host.orchestrator()
        .update_host_capabilities(CodecCapabilities {
            supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
            supports_yuv444: true,
            supports_hdr10: true,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            prefers_constrained_baseline: true,
            ..CodecCapabilities::default()
        });
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )?;
    let rich_viewer_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        supports_hdr10: true,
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
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: rich_viewer_caps,
                client_name: "wave2-viewer".to_owned(),
                client_os: nndesk_domain::DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(8)),
        )
        .await?;

    let transport = viewer_orch.active_transport().expect("transport");
    transport
        .send_control(&ControlMessage::SetHardwareCodec { enabled: false })
        .await?;
    transport
        .send_control(&ControlMessage::SubscribeDisplay {
            display_id: 1,
            profile: StreamProfile::balanced(),
        })
        .await?;

    let mut extreme = StreamProfile::office_true_color();
    extreme.preferred_codec = VideoCodecKind::Hevc;
    extreme.chroma = ChromaSubsampling::Yuv444;
    extreme.color_depth = ColorDepth::Bit10;
    extreme.target_fps = 45;
    transport
        .send_control(&ControlMessage::UpdateProfile(extreme))
        .await?;

    let mut saw_hw_ack = false;
    let mut clamped_neg = None;
    let ctrl_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ctrl_deadline && (!saw_hw_ack || clamped_neg.is_none()) {
        if let Ok(Ok(Some(msg))) =
            tokio::time::timeout(Duration::from_millis(200), transport.recv_control()).await
        {
            match msg {
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::HardwareCodec,
                    accepted: true,
                    ..
                } => saw_hw_ack = true,
                ControlMessage::NegotiateStream(neg) if neg.target_fps == 45 => {
                    clamped_neg = Some(neg);
                }
                _ => {}
            }
        }
    }
    assert!(saw_hw_ack);
    let neg = clamped_neg.expect("clamped NegotiateStream for 45fps");
    assert_eq!(neg.selected_codec, VideoCodecKind::H264);
    assert_eq!(neg.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(neg.color_depth, ColorDepth::Bit8);
    assert!(!neg.adjustment_reasons.is_empty());

    // 验证主屏 0 与从属副屏 1 在软编重协商后均持续输出含 IDR 的有效视频包
    let mut saw_disp0 = false;
    let mut saw_disp1 = false;
    let mut saw_idr = false;
    let video_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < video_deadline && (!saw_disp0 || !saw_disp1) {
        if let Ok(Ok(Some(frame))) =
            tokio::time::timeout(Duration::from_millis(200), transport.recv_video_frame()).await
        {
            saw_disp0 |= frame.header.display_id == 0;
            saw_disp1 |= frame.header.display_id == 1;
            saw_idr |= (frame.header.flags & FrameFlags::KEY_FRAME) != 0;
        }
    }
    assert!(saw_disp0 && saw_disp1 && saw_idr);

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
    host.shutdown(sd).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_host_resolves_default_device_name_to_real_hostname() -> TestResult {
    use nndesk_host::shared_peer::{detect_os_hostname, resolve_effective_device_name};

    assert_eq!(
        resolve_effective_device_name("机房刀片服务器"),
        "机房刀片服务器"
    );
    let expected = resolve_effective_device_name("NNDesk-Host");
    if let Some(os_host) = detect_os_hostname() {
        assert_eq!(expected, os_host);
    }

    let dir = TempDirGuard::new()?;
    let layout = DataDirLayout::from_root(&dir.0)?;
    let seq = Arc::new(AtomicU32::new(0));
    let mut cfg = HeadlessHostConfig::production(layout, true);
    cfg.master_key_provider = Some(Arc::new(MemoryMasterKeyProvider::new()));
    cfg.prefer_hardware_encoder = false;
    cfg.prefer_vram_zero_copy = false;
    cfg.enable_audio_capture = false;
    cfg.displays_override = Some(two_displays());
    cfg.capturer_factory = Some(Arc::new(move |display_id, _| {
        Ok(Box::new(DualSyntheticCapturer {
            display_id,
            seq: Arc::clone(&seq),
        }))
    }));
    cfg.injector_factory = Some(Arc::new(|_| Ok(Box::new(DummyInjector))));

    let handle = tokio::runtime::Handle::current();
    let host = HeadlessHostRuntime::start(&handle, cfg).await?;
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(6));
    let transport: Arc<dyn nndesk_application::ports::transport::PeerTransport> = Arc::from(
        viewer_ep
            .connect(host_addr.clone(), sd.as_instant())
            .await?,
    );
    let req = ViewerConnectRequest {
        target: host_addr,
        device_id: None,
        access_mode: AccessMode::ViewOnly,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.into_bytes(),
        capabilities: CodecCapabilities::default(),
        client_name: "wave3-viewer".to_owned(),
        client_os: nndesk_domain::DeviceOs::Windows,
    };
    nndesk_application::viewer::handshake::execute_viewer_auth(&transport, &req, sd).await?;
    transport
        .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
        .await?;

    let mut observed_host_name = None;
    while Instant::now() < sd.as_instant() {
        match transport.recv_control().await? {
            Some(ControlMessage::HostInfo { host_name, .. }) => {
                observed_host_name = Some(host_name);
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert_eq!(
        observed_host_name.as_deref(),
        Some(expected.as_str()),
        "无头被控端默认 NNDesk-Host 应在 HostInfo 中回传真实计算机名"
    );

    let close_sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = transport.close("done", close_sd.as_instant()).await;
    let _ = viewer_ep.shutdown(close_sd.as_instant()).await;
    host.shutdown(close_sd).await?;
    Ok(())
}
