//! Wave 2 桌面端软编模式 `UpdateProfile` 钳制与单连接拆出副屏参数同步子集。
//!
//! @author kongweiguang

use super::*;
use nndesk_application::{
    AuthMethod, DisplayDescriptor, ReliableInputEvent, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    shared_peer::now_unix_us,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::CodecCapabilities;

pub(super) struct DummyInjector;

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

pub(super) struct DualDisplaySyntheticCapturer {
    pub(super) display_id: u16,
    pub(super) seq: u32,
}

impl ScreenCapturer for DualDisplaySyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(dual_displays())
    }
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let v = ((self.seq * 11) & 0x7F) as u8;
        let tint = if self.display_id == 0 { 30u8 } else { 170u8 };
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = tint.wrapping_add(v);
            px[1] = 100;
            px[2] = 150;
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

pub(super) fn dual_displays() -> Vec<DisplayInfo> {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn software_codec_preference_clamps_update_profile_and_syncs_subordinate_displays() {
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

    // 声明宿主静态具备 Hevc + H264 + Yuv444 + Bit10 能力，但会话切换至软编模式（prefer_hardware_codec = false）
    let rich_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        supports_hdr10: true,
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    };
    let host_cfg = HostSessionConfig {
        host_name: "sw-clamp-host".to_owned(),
        host_os: current_device_os(),
        capabilities: rich_caps.clone(),
        displays: vec![
            DisplayDescriptor {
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
            DisplayDescriptor {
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
        ],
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
    let pin = host_orch
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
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
        displays: dual_displays(),
        download_dir: dl,
        download_dir_resolver: Arc::new(move || dl_r.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|id, _| {
            Ok(Box::new(DualDisplaySyntheticCapturer {
                display_id: id,
                seq: 0,
            }))
        }),
        injector_builder: Arc::new(|_| Ok(Box::new(DummyInjector))),
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let mut init_profile = StreamProfile::balanced();
    init_profile.preferred_codec = VideoCodecKind::H264;
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "sw-clamp-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: init_profile,
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.into_bytes(),
            capabilities: rich_caps,
            client_name: "viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: true,
        enable_audio_playback: false,
    })
    .expect("viewer");
    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect");

    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    bridge
        .set_hardware_codec(false)
        .expect("disable hardware codec");
    viewer
        .subscribe_detached_display(1)
        .await
        .expect("subscribe display 1");

    // 在软编激活态下请求 Hevc + Yuv444 + Bit10 + 48fps：必须严格钳制回 H264 + Yuv420 + Bit8 + 48fps！
    let mut want_hw = StreamProfile::office_true_color();
    want_hw.preferred_codec = VideoCodecKind::Hevc;
    want_hw.chroma = ChromaSubsampling::Yuv444;
    want_hw.color_depth = ColorDepth::Bit10;
    want_hw.target_fps = 48;
    bridge.update_profile(want_hw).expect("update profile");

    let wait_clamp = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(neg) = viewer.snapshot().negotiated
            && neg.target_fps == 48
        {
            assert_eq!(neg.selected_codec, VideoCodecKind::H264);
            assert_eq!(neg.chroma, ChromaSubsampling::Yuv420);
            assert_eq!(neg.color_depth, ColorDepth::Bit8);
            assert!(
                !neg.adjustment_reasons.is_empty(),
                "软编钳制必须附带中文调整说明"
            );
            break;
        }
        assert!(
            Instant::now() < wait_clamp,
            "等待软编钳制 NegotiateStream 超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 验证主屏 0 与独立拆出副屏 1 在 UpdateProfile 同步后均持续解码出帧！
    let _ = viewer.take_latest_decoded_frame_for_render();
    let _ = viewer.take_latest_decoded_frame_for_display(1);
    let mut got_primary = false;
    let mut got_secondary = false;
    let frame_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < frame_deadline && (!got_primary || !got_secondary) {
        got_primary |= viewer.take_latest_decoded_frame_for_render().is_some();
        got_secondary |= viewer.take_latest_decoded_frame_for_display(1).is_some();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(got_primary && got_secondary, "主屏与副屏均必须持续出帧");

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", sd).await;
    let _ = host_svc.shutdown(sd).await;
    let _ = viewer_ep.shutdown(sd.as_instant()).await;
    let _ = host_ep.shutdown(sd.as_instant()).await;
}
