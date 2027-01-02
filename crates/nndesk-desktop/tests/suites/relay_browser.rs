//! 需要显式启动的浏览器回环验收。只把确定性的测试图经真实编码器、传输层和指定中继送给一个只读浏览器。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_desktop::acceptance_capturer::AcceptanceDesktopCapturer;
use nndesk_domain::{EndpointIdentity, TrustRecord};
use nndesk_media::{HardwareCodecGuardState, set_guard_state_snapshot};
use tokio::sync::Notify;

#[cfg(target_os = "macos")]
#[path = "relay_lab_vt.rs"]
mod lab_vt;

#[path = "quality/mod.rs"]
mod quality;

/// 生成静态细字测试区。每一位只占两个像素，重编码时可比较相同像素位置的可辨性。
fn text_panel(rows: usize) -> Vec<Vec<u8>> {
    const GLYPHS: [[u8; 7]; 10] = [
        [14, 17, 19, 21, 25, 17, 14],
        [4, 12, 4, 4, 4, 4, 14],
        [14, 17, 1, 2, 4, 8, 31],
        [30, 1, 1, 14, 1, 1, 30],
        [2, 6, 10, 18, 31, 2, 2],
        [31, 16, 16, 30, 1, 1, 30],
        [14, 16, 16, 30, 17, 17, 14],
        [31, 1, 2, 4, 8, 8, 8],
        [14, 17, 17, 14, 17, 17, 14],
        [14, 17, 17, 15, 1, 1, 14],
    ];
    let mut lines = vec![vec![0u8; 960 * 4]; rows * 22];
    for (y, line) in lines.iter_mut().enumerate() {
        for (x, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let column = x / 16;
            let row = y / 22;
            let glyph = (row * 13 + column * 7 + row * column / 19) % 10;
            let lit =
                x % 16 < 10 && y % 22 < 14 && GLYPHS[glyph][y % 22 / 2] & (16 >> (x % 16 / 2)) != 0;
            let level = if lit { 221 } else { 31 };
            pixel.copy_from_slice(&[level, level, level, 255]);
        }
    }
    lines
}

/// 仅包装已有的合成帧源，不访问真实屏幕。先运动、再静置三秒，最后恢复相同的运动。
struct RelayChart {
    inner: AcceptanceDesktopCapturer,
    panel: Vec<Vec<u8>>,
    scroll: bool,
    started: Instant,
    quality: Option<Arc<quality::Scene>>,
}

impl ScreenCapturer for RelayChart {
    /// 始终只公开测试显示器。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        let mut displays = self.inner.displays()?;
        displays[0].is_virtual = true;
        Ok(displays)
    }

    /// 禁止通过切屏请求选择其他设备。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        if display_id != 0 {
            return Err(AppError::Media("仅有测试显示器".to_owned()));
        }
        self.inner.select_display(0)
    }

    /// 按底层测试时钟生成画面，并保持文字区域逐帧不变。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let CaptureOutcome::Frame(mut frame) = self.inner.capture_next(timeout_ms)? else {
            return Ok(CaptureOutcome::Unchanged);
        };
        if let Some(scene) = &self.quality {
            return Ok(scene.paint(frame));
        }
        if (10..13).contains(&self.started.elapsed().as_secs()) {
            return Ok(CaptureOutcome::Unchanged);
        }
        // 右侧用于逐像素比较，左侧可选按固定速度滚动，避免测试码率只覆盖静止画面。
        let offset = self.started.elapsed().as_millis() as usize * 480 / 1000;
        for (index, line) in self.panel.iter().enumerate() {
            let start = (index + 128) * frame.stride as usize + 1280 * 4;
            frame.data[start..start + line.len()].copy_from_slice(line);
            if self.scroll {
                let start = (index + 128) * frame.stride as usize + 64 * 4;
                let source = &self.panel[(index + offset) % self.panel.len()];
                frame.data[start..start + source.len()].copy_from_slice(source);
            }
        }
        Ok(CaptureOutcome::Frame(frame))
    }
}

/// 外部测试中继要求 HTTPS，本机回环可使用仅监听 IPv4 回环地址的临时 HTTP 网关。
fn lab_relay_config(relay: &str) -> Option<EndpointConfig> {
    let mut config = if relay.starts_with("https://") {
        reqwest::Url::parse(relay).ok()?;
        EndpointConfig::default()
    } else {
        let port = relay.strip_prefix("http://127.0.0.1:")?;
        port.parse::<std::num::NonZeroU16>().ok()?;
        let mut local = EndpointConfig::loopback();
        // 只拨给定的回环中继，不为测试进程打开 LAN 直连监听。
        local.oob_timing.exercise_loopback_relay = true;
        local
    };
    config.accept_standalone_app = false;
    Some(
        config
            .with_relay_policy(RelayPolicy::Custom(vec![relay.to_owned()]))
            .with_force_relay(true)
            .with_domestic_stun_probe(false)
            .with_mdns(false)
            .with_online_timeout(Duration::from_secs(15))
            .with_strict_online_check(true),
    )
}

/// 本机 HTTP 例外不能接受公网地址、额外路径、用户信息或无效端口。
#[test]
fn lab_relay_plain_http_is_loopback_only() {
    assert!(lab_relay_config("https://relay.example").is_some());
    let local = lab_relay_config("http://127.0.0.1:22116").unwrap();
    assert!(
        local.force_relay && local.bind_loopback_only && local.oob_timing.exercise_loopback_relay
    );
    for url in [
        "http://relay.example:22116",
        "http://127.0.0.1:0",
        "http://127.0.0.1:70000",
        "http://127.0.0.1:1234/relay",
        "http://127.0.0.1:1234@other.example",
    ] {
        assert!(lab_relay_config(url).is_none());
    }
}

/// 人工与自动验收都按协商出的候选逐次检查，不能让未使用的 H.264 预检否决 HEVC。
/// 恢复或切换时仍需拒绝软件候选，以及虽请求硬件、实际却未获硬件的实例。
fn chart_encoder_factory(zero: bool) -> nndesk_media::EncoderSelectionOverride {
    assert!(!zero || cfg!(target_os = "macos"));
    Arc::new(move |candidate| {
        if candidate.backend != nndesk_media::EncoderBackendChoice::Hardware {
            return Err(AppError::Media("合成测试拒绝启用软件编码器".to_owned()));
        }
        #[cfg(target_os = "macos")]
        if zero {
            return lab_vt::create(candidate);
        }
        let selected = nndesk_media::EncoderFactory::create_hardware_with_profile_hint(
            candidate.codec,
            candidate.config.clone(),
            candidate.profile_hint,
        )?;
        if !selected.0.is_hardware() || !selected.1.is_hardware() {
            return Err(AppError::Media(
                "未确认实际使用硬件编码，终止验收".to_owned(),
            ));
        }
        eprintln!("LAB_ENCODER {:?} hardware=true", selected.1.kind());
        Ok(selected)
    })
}

/// 硬编不可用时，候选选择器仍可尝试 OpenH264。两条验收入口都必须在构造前拒绝它。
#[test]
fn chart_rejects_software_fallback() {
    use nndesk_application::ports::media::{EncoderConfig, H264ProfileHint};
    use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
    use nndesk_media::{EncoderBackendChoice, EncoderCandidate};

    let software = EncoderCandidate {
        codec: VideoCodecKind::H264,
        config: EncoderConfig {
            width: 2560,
            height: 1440,
            target_fps: 30,
            bitrate_kbps: 1800,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            intra_refresh: true,
        },
        backend: EncoderBackendChoice::OpenH264Software,
        profile_hint: H264ProfileHint::High,
    };
    let factory = chart_encoder_factory(false);
    assert!(matches!(factory(&software), Err(AppError::Media(_))));
    #[cfg(target_os = "macos")]
    assert!(matches!(
        chart_encoder_factory(true)(&software),
        Err(AppError::Media(_))
    ));
}

/// 在指定隔离中继上启动短时只读端点，只有预先指定的浏览器公钥可连接。断开或到期即退出。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "需指定隔离中继和测试浏览器公钥，且须人工启动网页连接"]
async fn view_only_relay_chart() {
    exercise_chart(None).await;
}

/// 使用实际编解码、传输和控制端画面做联合验收。须由本地编排器显式启动，不让 CI 依赖显卡或浏览器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "需本机隔离中继及硬件编解码，Web 路径还需要 Chromium"]
async fn local_quality() {
    exercise_chart(Some(quality::Trial::from_env())).await;
}

/// 保留原有人工只读验收入口，联合测试仅替换合成内容和控制端，不改变应用默认设置。
async fn exercise_chart(trial: Option<quality::Trial>) {
    let relay = std::env::var("NNDESK_LAB_RELAY").expect("缺少测试中继");
    let config = lab_relay_config(&relay).expect("需 HTTPS 中继或本机临时网关");
    let config = if let Some(test) = &trial {
        assert!(
            relay.starts_with("http://127.0.0.1:"),
            "联合验收仅使用本机网关"
        );
        test.configure(config)
    } else {
        config
    };
    let receiver = if trial.as_ref().is_some_and(|test| test.native) {
        Some(Arc::new(
            IrohTransportEndpoint::bind(config.clone()).await.unwrap(),
        ))
    } else {
        None
    };
    let viewer = match &receiver {
        Some(peer) => peer.local_endpoint_id().to_string(),
        None => std::env::var("NNDESK_LAB_VIEWER").expect("缺少只读浏览器公钥"),
    };
    assert!(viewer.len() == 64 && viewer.bytes().all(|ch| ch.is_ascii_hexdigit()));
    let rows = std::env::var("NNDESK_LAB_ROWS").map_or(22, |s| s.parse::<usize>().expect("行数"));
    assert!(rows <= 48);
    let scroll = std::env::var("NNDESK_LAB_MOTION").as_deref() == Ok("scroll");
    let zero = std::env::var("NNDESK_LAB_ENCODER").as_deref() == Ok("zero");
    let (width, height) = match std::env::var("NNDESK_LAB_SIZE").as_deref() {
        Ok("4k") => (3840, 2160),
        _ => (2560, 1440),
    };
    let cap =
        std::env::var("NNDESK_LAB_CAP").map_or(50_000, |s| s.parse::<u32>().expect("中继上限"));
    tracing_subscriber::fmt()
        .with_env_filter(concat!(
            "warn,nndesk_desktop::host_pumps=debug,nndesk_transport::video_sender=debug,",
            "nndesk_transport::video_delivery_estimator=debug,nndesk_transport::video_queue=debug,",
            "nndesk_transport::video_gop_stream=debug,nndesk_media::codec=info"
        ))
        .with_ansi(false)
        .try_init()
        .expect("隔离测试日志");
    let temp = TempDir::new().unwrap();
    let endpoint = Arc::new(IrohTransportEndpoint::bind(config).await.unwrap());
    let probe = probe_local_codecs();
    assert!(
        probe.has_hardware_encoder(),
        "只允许硬编，避免给测试机增加软编负载"
    );
    set_guard_state_snapshot(HardwareCodecGuardState::Active {
        hw_encoder: probe.has_hardware_encoder(),
        hw_decoder: probe.has_hardware_decoder(),
    });
    let now = Utc::now();
    let policy = AccessPolicy {
        allow_incoming: false,
        allow_unattended: false,
        default_access_mode: AccessMode::ViewOnly,
        trusted_peers: vec![TrustRecord {
            peer_endpoint: EndpointIdentity::parse(viewer).unwrap(),
            display_name: "relay chart".to_owned(),
            granted_mode: AccessMode::ViewOnly,
            trusted_at: now,
            expires_at: Some(now + chrono::Duration::minutes(4)),
            revoked: false,
        }],
        ..Default::default()
    };
    let mut display = AcceptanceDesktopCapturer::display_info(width, height);
    display.is_virtual = true;
    let host_config = HostSessionConfig {
        host_name: "nnDesk Lab".to_owned(),
        host_os: current_device_os(),
        capabilities: probe.host_capabilities(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: display.name.clone(),
            model_name: None,
            width,
            height,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(policy, host_config, Arc::new(DefaultHostAuthVerifier), None)
            .unwrap(),
    );
    let change = Arc::new(Notify::new());
    let notify = Arc::clone(&change);
    let dir = temp.path().to_owned();
    let quality = trial.as_ref().map(|t| Arc::clone(&t.scene));
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&endpoint),
        orchestrator: Arc::clone(&orchestrator),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
            NoopSystemControl,
        ))),
        terminal_port: None,
        audio_endpoint: None,
        sleep_inhibitor: None,
        displays: vec![display],
        download_dir: dir.clone(),
        download_dir_resolver: Arc::new(move || dir.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(false)),
        prefer_hardware_encoder: true,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(move |_, _| {
            Ok(Box::new(RelayChart {
                inner: AcceptanceDesktopCapturer::new(width, height),
                panel: text_panel(rows),
                scroll,
                started: Instant::now(),
                quality: quality.clone(),
            }))
        }),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(RecordingInputInjector {
                state: Arc::default(),
            }))
        }),
        on_sessions_changed: Some(Arc::new(move || notify.notify_one())),
        encoder_override: Some(chart_encoder_factory(zero)),
    };
    let service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
    service.set_custom_relay_cap_bitrate_kbps(cap);
    println!(
        "LAB_READY {} size={width}x{height} rows={rows} cap={cap} zero={zero} scroll={scroll}",
        endpoint.local_endpoint_id()
    );
    let recording = if let Some(peer) = receiver {
        let test = trial.as_ref().unwrap();
        Some(
            test.receive(&endpoint, peer, relay, temp.path(), (width, height))
                .await,
        )
    } else {
        tokio::time::timeout(Duration::from_secs(210), async {
            let mut connected = false;
            loop {
                change.notified().await;
                let count = service.active_session_count().await;
                println!("LAB_SESSIONS {count}");
                if count > 0 {
                    connected = true;
                } else if connected {
                    break;
                }
            }
        })
        .await
        .expect("未在时限内完成一次连接和主动断开");
        None
    };
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    service.shutdown(deadline).await.unwrap();
    endpoint.shutdown(deadline.as_instant()).await.unwrap();
    if let Some(test) = trial {
        test.check(recording);
    }
}
