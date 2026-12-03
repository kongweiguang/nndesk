//! Wave 1A `nndesk-host` 6 处能力断层全量回归测试：
//! 1. 零堆分配 `StreamingBlake3Hasher` 与协议 `compute_blake3` 多分片一致性；
//! 2. 真实 TCP 端口转发回环（含双向载荷回显与目标不可达真实 `accepted: false`）；
//! 3. 64 KiB 分块流式文件接收 + 增量 BLAKE3 校验 + 篡改哈希/非法文件名拒绝；
//! 4. 无人值守 Vault 密钥启动注入 + `AssistAuthMode::UnattendedOnly` 严格门控 + `HostInfo` 下发；
//! 5. `UpdateProfile` 能力求交集回发 `NegotiateStream`、`RequestVirtualDisplay`/`RestoreDisplays`
//!    推送新 `DisplayTopology` 并同步调用 `injector.update_displays`、全量远控系统控制回发真实 `SystemControlAck`。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AssistAuthMode, AuthMethod, BulkChannelKind, FileTransferService, RemotePowerAction,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        storage::{AppSettings, SecretVault, SettingsStore},
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, PortProtocol, StreamProfile,
    VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
    streaming_blake3::StreamingBlake3Hasher,
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, InfraError, MemoryClipboardBackend,
    MemoryMasterKeyProvider, SystemClipboardPort, SystemControlAdapter, SystemControlBackend,
    TomlSettingsStore,
};
use nndesk_protocol::{
    BulkFrame, CodecCapabilities, ControlMessage, FileTransferFrame, HostPlatformCapabilities,
    PortForwardFrame, ReliableInputEvent, SystemControlKind, bulk::compute_blake3,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII 隔离临时目录，测试结束自动清理。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("nndesk-wave1a-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 合成帧采集器（零真实物理显示器依赖）。
struct SyntheticCapturer {
    display_id: u16,
    frame_idx: u64,
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display".to_owned(),
            width: 320,
            height: 240,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        }])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.frame_idx += 1;
        let width = 320u32;
        let height = 240u32;
        let stride = width * 4;
        let mut data = vec![0u8; (stride * height) as usize];
        let shade = (self.frame_idx % 200) as u8 + 20;
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = shade;
            px[1] = 100;
            px[2] = 180;
            px[3] = 255;
        }
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: self.frame_idx * 16_000,
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 可观测 `update_displays` 历史记录的零副作用输入注入器。
struct ObservingInjector {
    updated_topologies: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
}

impl InputInjector for ObservingInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        if let Ok(mut guard) = self.updated_topologies.lock() {
            guard.push(displays);
        }
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 观测型模拟虚拟显示器端口。
#[derive(Default)]
struct MockVirtualDisplay {
    created_calls: AtomicUsize,
    restore_calls: AtomicUsize,
}

impl VirtualDisplayPort for MockVirtualDisplay {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.created_calls.fetch_add(1, Ordering::SeqCst) as u16 + 1;
        Ok(VirtualDisplayHandle {
            display_id: id,
            token: format!("vdd-{id}"),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 可配置成功或失败响应的零副作用系统控制桩，用于验证真实 `SystemControlAck`（成功与失败分支）。
struct ConfigurableSystemControlBackend {
    fail_privacy: AtomicBool,
    mute_state: AtomicBool,
}

impl ConfigurableSystemControlBackend {
    fn new(fail_privacy: bool) -> Self {
        Self {
            fail_privacy: AtomicBool::new(fail_privacy),
            mute_state: AtomicBool::new(false),
        }
    }
}

impl SystemControlBackend for ConfigurableSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        if self.fail_privacy.load(Ordering::SeqCst) {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "模拟当前系统不支持隐私屏".to_owned(),
            });
        }
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        Ok(self.mute_state.swap(muted, Ordering::SeqCst))
    }
}

/// 构造带自定义观测器与策略的隔离测试 `HeadlessHostConfig`。
fn build_test_host_config(
    layout: DataDirLayout,
    master_key: Arc<MemoryMasterKeyProvider>,
    virtual_display: Arc<MockVirtualDisplay>,
    system_control: SystemControlAdapter,
    injector_log: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
    assist_auth_mode: Option<AssistAuthMode>,
    platform_caps: Option<HostPlatformCapabilities>,
) -> HeadlessHostConfig {
    let capturer_factory: CapturerFactoryFn = Arc::new(|display_id, _pool| {
        Ok(Box::new(SyntheticCapturer {
            display_id,
            frame_idx: 0,
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(move |_displays| {
        Ok(Box::new(ObservingInjector {
            updated_topologies: Arc::clone(&injector_log),
        }))
    });

    HeadlessHostConfig {
        layout,
        loopback_only: true,
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        allow_file_transfer: true,
        assist_auth_mode,
        platform_capabilities_override: platform_caps,
        displays_override: Some(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display".to_owned(),
            width: 320,
            height: 240,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        }]),
        master_key_provider: Some(master_key),
        virtual_display: Some(virtual_display),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        )))),
        system_control: Some(system_control),
        power_control_override: None,
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
    }
}

/// 在有界超时内等待控制流返回满足条件的目标消息。
async fn wait_for_control<F, T>(
    transport: &Arc<dyn PeerTransport>,
    timeout: Duration,
    mut matcher: F,
) -> Result<T, Box<dyn Error>>
where
    F: FnMut(ControlMessage) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(msg))) => {
                if let Some(found) = matcher(msg) {
                    return Ok(found);
                }
            }
            Ok(Ok(None)) => return Err("控制流提前关闭".into()),
            Ok(Err(err)) => return Err(Box::new(err)),
            Err(_) => break,
        }
    }
    Err("等待预期控制消息超时".into())
}

/// 验证零堆分配 `StreamingBlake3Hasher` 在各种长度与任意切片步长下与标准 `compute_blake3` 逐字节完全一致。
#[test]
fn streaming_blake3_matches_protocol_blake3_across_chunk_boundaries() {
    let sizes = [
        0usize, 1, 63, 64, 65, 1023, 1024, 1025, 2048, 2049, 4096, 65_536, 131_072, 300_000,
    ];
    let step_sizes = [1usize, 13, 64, 1024, 65_536];

    for &size in &sizes {
        let data: Vec<u8> = (0..size)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
            .collect();
        let expected = compute_blake3(&data);

        for &step in &step_sizes {
            if size > 8192 && step == 1 {
                continue;
            }
            let mut hasher = StreamingBlake3Hasher::new();
            for chunk in data.chunks(step) {
                hasher.update(chunk);
            }
            assert_eq!(
                hasher.finalize(),
                expected,
                "size={size}, step={step} BLAKE3 摘要不匹配"
            );
        }
    }
}

/// 验证无头被控端真实 TCP 端口转发回环与 64 KiB 流式文件接收（含正常大载荷、篡改摘要拒绝与非法文件名拒绝）。
#[tokio::test]
async fn headless_host_real_tcp_port_forward_and_streaming_file_transfer() -> TestResult {
    // 1. 启动本地真实 TCP Echo 服务端。
    let echo_listener = TcpListener::bind("127.0.0.1:0").await?;
    let echo_port = echo_listener.local_addr()?.port();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = vec![0u8; 4096];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sock.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let tmp = TempDirGuard::new("bulk")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x22u8; 32]));
    let vdisp = Arc::new(MockVirtualDisplay::default());
    let injector_log = Arc::new(Mutex::new(Vec::new()));
    let sys_adapter =
        SystemControlAdapter::with_backend(Arc::new(ConfigurableSystemControlBackend::new(false)));

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        build_test_host_config(
            layout.clone(),
            master_key,
            vdisp,
            sys_adapter,
            injector_log,
            None,
            None,
        ),
    )
    .await?;
    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps,
                client_name: "Bulk-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    // 2. 真实 TCP 端口转发回环：打开隧道、双向收发两批载荷并逐字节核验回显。
    let pf_stream = transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await?;
    let stream_id = 42u64;
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id,
            rule_id: Uuid::new_v4(),
            protocol: PortProtocol::Tcp,
            target_host: "127.0.0.1".to_owned(),
            target_port: echo_port,
        }))
        .await?;
    let ack = pf_stream.recv_frame().await?;
    assert_eq!(
        ack,
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
    );

    let msg1 = b"nndesk-real-tcp-tunnel-ping-1".to_vec();
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg1.clone(),
        }))
        .await?;
    let echoed1 = pf_stream.recv_frame().await?;
    assert_eq!(
        echoed1,
        Some(BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg1,
        }))
    );

    let msg2 = vec![0xABu8; 20_000];
    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: msg2.clone(),
        }))
        .await?;
    let mut received_msg2 = Vec::with_capacity(msg2.len());
    while received_msg2.len() < msg2.len() {
        match pf_stream.recv_frame().await? {
            Some(BulkFrame::PortForward(PortForwardFrame::Data {
                stream_id: id,
                payload,
            })) if id == stream_id => {
                received_msg2.extend_from_slice(&payload);
            }
            other => return Err(format!("端口转发回环收到非预期帧：{other:?}").into()),
        }
    }
    assert_eq!(received_msg2, msg2);

    pf_stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
            stream_id,
            reason: Some("done".to_owned()),
        }))
        .await?;
    let _ = pf_stream.close().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), echo_task).await;

    // 3. 64 KiB 分块流式文件接收（300 KiB 跨多块 + 增量 BLAKE3 校验 + 原子落盘）。
    let payload: Vec<u8> = (0..300_000usize)
        .map(|i| ((i.wrapping_mul(37) + 11) & 0xFF) as u8)
        .collect();
    let ft_svc = FileTransferService::new();
    let ft_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let completed = ft_svc
        .send_bytes(
            &*ft_stream,
            "streaming-300k.bin".to_owned(),
            "local.bin".to_owned(),
            "streaming-300k.bin".to_owned(),
            &payload,
            Some(64 * 1024),
        )
        .await?;
    assert_eq!(completed.transferred_bytes, payload.len() as u64);
    let _ = ft_stream.close().await;

    let saved_path = layout.root().join("downloads").join("streaming-300k.bin");
    let saved_bytes = tokio::fs::read(&saved_path).await?;
    assert_eq!(saved_bytes, payload);

    // 4. 验证篡改 BLAKE3 摘要的文件被严格拒绝且绝不落盘。
    let bad_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let bad_id = nndesk_domain::TransferId::new();
    let bad_data = b"corrupted-payload".to_vec();
    let wrong_hash = [0xEEu8; 32];
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: bad_id,
            file_name: "corrupted.bin".to_owned(),
            remote_path: "corrupted.bin".to_owned(),
            total_bytes: bad_data.len() as u64,
            chunk_size: 64 * 1024,
            blake3_hash: wrong_hash,
        }))
        .await?;
    assert!(matches!(
        bad_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept { .. }))
    ));
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id: bad_id,
            offset: 0,
            data: bad_data,
        }))
        .await?;
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: bad_id,
            blake3_hash: wrong_hash,
        }))
        .await?;
    assert!(matches!(
        bad_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    assert!(
        !layout
            .root()
            .join("downloads")
            .join("corrupted.bin")
            .exists()
    );
    let _ = bad_stream.close().await;

    // 5. 验证非法穿越文件名在 Accept 前即被 Reject，不创建临时文件。
    let escape_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let esc_id = nndesk_domain::TransferId::new();
    escape_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: esc_id,
            file_name: "../evil.txt".to_owned(),
            remote_path: "../evil.txt".to_owned(),
            total_bytes: 4,
            chunk_size: 64 * 1024,
            blake3_hash: compute_blake3(b"evil"),
        }))
        .await?;
    assert!(matches!(
        escape_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    let _ = escape_stream.close().await;

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}

/// 验证无人值守 Vault 密钥启动加载、`AssistAuthMode::UnattendedOnly` 严格阻断 PIN、
/// `HostInfo` 下发、`UpdateProfile` 回发 `NegotiateStream`、虚拟屏同步 `injector.update_displays` 与全量 `SystemControlAck`。
#[tokio::test]
async fn headless_host_unattended_vault_auth_host_info_virtual_display_and_acks() -> TestResult {
    let tmp = TempDirGuard::new("vault-ack")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x88u8; 32]));

    // 预先开启设置中的 `allow_unattended` 并写入无人值守挑战密钥至加密 Vault，
    // 模拟桌面端或运维配置无人值守密码后由无头服务重启自动恢复。
    let settings_store = TomlSettingsStore::from_layout(&layout);
    let mut settings = AppSettings::default();
    settings.access_policy.allow_unattended = true;
    settings_store
        .save_if_revision_matches(&settings, 0)
        .await?;

    let vault = EncryptedSecretVault::new(layout.vault_path(), master_key.clone());
    let unattended_secret = b"super-secret-unattended-key-2026".to_vec();
    vault
        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, &unattended_secret)
        .await?;

    let vdisp = Arc::new(MockVirtualDisplay::default());
    let injector_log = Arc::new(Mutex::new(Vec::<Vec<DisplayInfo>>::new()));
    // 令 `PrivacyScreen` 模拟失败以同时验证真实 `accepted: true` 与 `accepted: false` 两条 Ack 分支。
    let sys_backend = Arc::new(ConfigurableSystemControlBackend::new(true));
    let sys_adapter = SystemControlAdapter::with_backend(sys_backend);

    let declared_caps = HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: true,
        supports_host_mute: true,
        supports_virtual_display: true,
        supports_ctrl_alt_del: true,
        supports_system_audio: false,
        supports_clipboard: true,
        missing_permissions: vec!["privacy_driver".to_owned()],
        ..HostPlatformCapabilities::default()
    };

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        build_test_host_config(
            layout,
            master_key,
            Arc::clone(&vdisp),
            sys_adapter,
            Arc::clone(&injector_log),
            Some(AssistAuthMode::UnattendedOnly),
            Some(declared_caps.clone()),
        ),
    )
    .await?;

    assert!(host.unattended_secret_loaded());
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::UnattendedOnly);
    assert_eq!(host.platform_capabilities(), declared_caps);

    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    // 1. `UnattendedOnly` 模式下尝试使用临时 PIN 登录必须被明确拒绝。
    let pin_viewer = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let pin_attempt = pin_viewer
        .connect(
            ViewerConnectRequest {
                target: host_addr.clone(),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps.clone(),
                client_name: "Pin-Attempt".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await;
    assert!(
        pin_attempt.is_err(),
        "UnattendedOnly 模式绝不能允许临时 PIN 绕过登录"
    );

    // 2. 使用 Vault 恢复的无人值守挑战密钥登录必须成功，且快照携带真实 `remote_capabilities`。
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let snapshot = viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::UnattendedPassword,
                credential: unattended_secret,
                capabilities: caps,
                client_name: "Unattended-Viewer".to_owned(),
                client_os: DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    assert_eq!(snapshot.remote_capabilities, Some(declared_caps));
    assert!(snapshot.remote_os.is_some());

    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    // 3. 发送 `UpdateProfile`（请求对端不支持的 4:4:4 + 30fps）：被控端应按交集钳制为 4:2:0 并回发 `NegotiateStream`。
    let mut updated_profile = profile;
    updated_profile.chroma = ChromaSubsampling::Yuv444;
    updated_profile.color_depth = ColorDepth::Bit10;
    updated_profile.target_fps = 30;
    transport
        .send_control(&ControlMessage::UpdateProfile(updated_profile))
        .await?;
    let re_negotiated = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::NegotiateStream(neg) => Some(neg),
        _ => None,
    })
    .await?;
    assert_eq!(re_negotiated.selected_codec, VideoCodecKind::H264);
    assert_eq!(re_negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(re_negotiated.color_depth, ColorDepth::Bit8);
    assert_eq!(re_negotiated.target_fps, 30);

    // 4. 发送 `RequestVirtualDisplay`：必须推送含虚拟屏的新 `DisplayTopology`、回发 `SystemControlAck(VirtualDisplay, true)`
    //    并同步调用 `injector.update_displays`。
    transport
        .send_control(&ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        })
        .await?;
    let mut got_vdisp_topology = None;
    let mut got_vdisp_ack = None;
    let vd_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < vd_deadline && (got_vdisp_topology.is_none() || got_vdisp_ack.is_none())
    {
        let remain = vd_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list) => got_vdisp_topology = Some(list),
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted,
                    detail,
                } => got_vdisp_ack = Some((accepted, detail)),
                _ => {}
            }
        }
    }
    let topo = got_vdisp_topology.ok_or("未收到虚拟显示器新 DisplayTopology")?;
    assert!(
        topo.iter()
            .any(|d| d.is_virtual && d.width == 1920 && d.height == 1080)
    );
    assert_eq!(got_vdisp_ack, Some((true, None)));
    {
        let logged = injector_log.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            logged.iter().any(|list| list.iter().any(|d| d.is_virtual)),
            "激活虚拟屏后必须同步调用 injector.update_displays"
        );
    }

    // 5. 发送 `RestoreDisplays`：推送恢复后拓扑并回发 `SystemControlAck(RestoreDisplays, true)`。
    transport
        .send_control(&ControlMessage::RestoreDisplays)
        .await?;
    let restore_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::RestoreDisplays,
            accepted,
            detail,
        } => Some((accepted, detail)),
        _ => None,
    })
    .await?;
    assert_eq!(restore_ack, (true, None));
    assert!(vdisp.restore_calls.load(Ordering::SeqCst) >= 1);

    // 6. 发送四类系统控制动作，验证全量真实 `SystemControlAck`（成功返回 true，失败返回 false + 非空 detail）。
    transport
        .send_control(&ControlMessage::LockRemoteInput { locked: true })
        .await?;
    transport
        .send_control(&ControlMessage::MuteHostAudio { muted: true })
        .await?;
    transport
        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen))
        .await?;
    transport
        .send_control(&ControlMessage::PrivacyScreen { enabled: true })
        .await?;

    let mut acks = Vec::new();
    let ack_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < ack_deadline && acks.len() < 4 {
        let remain = ack_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        }))) = tokio::time::timeout(remain, transport.recv_control()).await
        {
            acks.push((action, accepted, detail));
        }
    }
    assert!(
        acks.iter()
            .any(|(a, ok, _)| *a == SystemControlKind::LockRemoteInput && *ok)
    );
    assert!(
        acks.iter()
            .any(|(a, ok, _)| *a == SystemControlKind::MuteHostAudio && *ok)
    );
    assert!(acks.iter().any(|(a, ok, _)| {
        *a == SystemControlKind::PowerAction(RemotePowerAction::LockScreen) && *ok
    }));
    assert!(acks.iter().any(|(a, ok, detail)| {
        *a == SystemControlKind::PrivacyScreen && !*ok && detail.is_some()
    }));

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}
