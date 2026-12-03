//! Wave 1 `nndesk-host` 专项回归测试：
//! 1. Plane 3 `FileBrowser`（`ListRoots`、`ListDir` 排序与盘符上级、`CreateDir` 含路径穿越拦截）；
//! 2. Plane 3 上传尊重 `Offer.remote_path` 目标目录与 `.nndesk.part` 真实断点续传；
//! 3. Plane 3 下载（`DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack` + BLAKE3 核验 + 目录拒绝）；
//! 4. Plane 0 非阻塞控制循环（慢 OS 调用 1200ms 不阻塞 `Ping`/`InputReliable`）、新控制指令闭环与断线按脏标记精准恢复。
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
    AppError, AuthMethod, BulkChannelKind, RemotePowerAction, ShutdownDeadline,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
            VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
        },
        system::{DisplayModeDescriptor, HostPowerControlPort, InstalledAppDescriptor},
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, DeviceOs, PrivacyScreenMode, StreamProfile, TransferId, VideoCodecKind,
};
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    fs_browser::list_directory_blocking,
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
};
use nndesk_infrastructure::{
    DataDirLayout, MemoryClipboardBackend, MemoryMasterKeyProvider, SystemClipboardPort,
};
use nndesk_protocol::{
    BulkFrame, CodecCapabilities, ControlMessage, FileBrowserFrame, FileTransferFrame,
    HostPlatformCapabilities, ReliableInputEvent, RemoteFsEntryKind, SystemControlKind,
    bulk::compute_blake3,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII 隔离临时目录，测试结束自动清理。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    /// 创建带随机后缀的隔离临时目录。
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("nndesk-w1-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    /// 返回临时目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    /// 销毁临时目录，不留测试垃圾文件。
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 合成帧屏幕采集器（零物理显示器依赖）。
struct SyntheticCapturer {
    display_id: u16,
    frame_idx: u64,
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display".to_owned(),
            width: 1920,
            height: 1080,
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
        let data = vec![0x40u8; (stride * height) as usize];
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

/// 记录可靠输入注入次数的零副作用输入注入器，用于验证慢 OS 调用期间输入通道不卡死。
struct CountingInjector {
    reliable_count: Arc<AtomicUsize>,
}

impl InputInjector for CountingInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        self.reliable_count.fetch_add(1, Ordering::SeqCst);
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

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 零副作用虚拟屏桩实现。
struct NoopVirtualDisplay;

impl VirtualDisplayPort for NoopVirtualDisplay {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            token: "noop-vdd".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟慢速阻塞 OS 调用的观测型 `HostPowerControlPort`：
/// `execute_power_action` 故意阻塞 1200ms，用于证明 Plane 0 异步派发绝不冻结 `Ping` / `InputReliable`，
/// 并精确记录所有调用以便断言断线按脏标记恢复。
struct SlowMockPowerControl {
    power_delay: Duration,
    fail_mutations: bool,
    events: Mutex<Vec<String>>,
    privacy_off_called: AtomicBool,
    audio_restore_called: AtomicBool,
    input_unlock_called: AtomicBool,
    display_restore_called: AtomicBool,
    display_restore_count: AtomicUsize,
}

impl SlowMockPowerControl {
    /// 创建带指定阻塞延迟的观测型电源/系统控制替身。
    fn new(power_delay: Duration) -> Self {
        Self {
            power_delay,
            fail_mutations: false,
            events: Mutex::new(Vec::new()),
            privacy_off_called: AtomicBool::new(false),
            audio_restore_called: AtomicBool::new(false),
            input_unlock_called: AtomicBool::new(false),
            display_restore_called: AtomicBool::new(false),
            display_restore_count: AtomicUsize::new(0),
        }
    }

    /// 创建令全部状态变更型 OS 控制调用返回错误的替身，用于验证失败调用绝不提前置脏标记。
    fn failing() -> Self {
        Self {
            fail_mutations: true,
            ..Self::new(Duration::ZERO)
        }
    }

    /// 记录一次系统控制调用轨迹。
    fn log(&self, entry: impl Into<String>) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(entry.into());
        }
    }

    /// 返回迄今全部调用轨迹快照。
    fn snapshot(&self) -> Vec<String> {
        self.events.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl HostPowerControlPort for SlowMockPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_privacy_screen: true,
            supports_lock_input: true,
            supports_host_mute: true,
            supports_virtual_display: true,
            supports_ctrl_alt_del: true,
            supports_system_audio: false,
            supports_clipboard: true,
            supports_mic_passthrough: false,
            supports_display_mode_switch: true,
            supports_display_scale_switch: true,
            supports_quick_launch: true,
            missing_permissions: Vec::new(),
        }
    }

    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        std::thread::sleep(self.power_delay);
        self.log(format!("power:{action:?}"));
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        if self.fail_mutations && enabled {
            return Err(AppError::Internal("模拟隐私屏开启失败".to_owned()));
        }
        self.log(format!("privacy_screen:{enabled}"));
        if !enabled {
            self.privacy_off_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        if self.fail_mutations && mode != PrivacyScreenMode::Off {
            return Err(AppError::Internal("模拟防窥模式开启失败".to_owned()));
        }
        self.log(format!("privacy_mode:{mode:?}"));
        if mode == PrivacyScreenMode::Off {
            self.privacy_off_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        if self.fail_mutations && locked {
            return Err(AppError::Internal("模拟键鼠锁定失败".to_owned()));
        }
        self.log(format!("input_locked:{locked}"));
        if !locked {
            self.input_unlock_called.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        if self.fail_mutations {
            return Err(AppError::Internal("模拟宿主静音失败".to_owned()));
        }
        self.log(format!("audio_muted:{muted}"));
        Ok(())
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.log("restore_host_audio_state");
        self.audio_restore_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(vec![
            DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
        ])
    }

    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        if self.fail_mutations {
            return Err(AppError::Internal("模拟分辨率切换失败".to_owned()));
        }
        self.log(format!(
            "set_display_mode:{display_id}:{width}x{height}@{refresh_hz}"
        ));
        Ok(())
    }

    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        if self.fail_mutations {
            return Err(AppError::Internal("模拟 DPI 缩放切换失败".to_owned()));
        }
        self.log(format!("set_display_scale:{display_id}:{scale_percent}"));
        Ok(())
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        self.log("restore_display_settings");
        self.display_restore_called.store(true, Ordering::SeqCst);
        self.display_restore_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(vec![InstalledAppDescriptor {
            name: "Notepad".to_owned(),
            executable_path: "C:\\Windows\\notepad.exe".to_owned(),
            icon_key: None,
        }])
    }

    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        self.log(format!(
            "launch:{name}:{executable_path}:{}",
            args.join(",")
        ));
        Ok(())
    }
}

/// 启动隔离测试无头被控端并建立环回 `FullControl` 主控端连接。
async fn start_host_and_connect_viewer(
    layout: DataDirLayout,
    power_control: Arc<dyn HostPowerControlPort>,
    reliable_input_count: Arc<AtomicUsize>,
    allow_file_transfer: bool,
) -> Result<
    (
        Arc<HeadlessHostRuntime>,
        Arc<IrohTransportEndpoint>,
        Arc<dyn PeerTransport>,
    ),
    Box<dyn Error>,
> {
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x55u8; 32]));
    let capturer_factory: CapturerFactoryFn = Arc::new(|display_id, _pool| {
        Ok(Box::new(SyntheticCapturer {
            display_id,
            frame_idx: 0,
        }))
    });
    let injector_factory: InjectorFactoryFn = Arc::new(move |_displays| {
        Ok(Box::new(CountingInjector {
            reliable_count: Arc::clone(&reliable_input_count),
        }))
    });

    let cfg = HeadlessHostConfig {
        layout,
        loopback_only: true,
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        allow_file_transfer,
        assist_auth_mode: None,
        platform_capabilities_override: None,
        displays_override: Some(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display".to_owned(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
        }]),
        master_key_provider: Some(master_key),
        virtual_display: Some(Arc::new(NoopVirtualDisplay)),
        clipboard: Some(Arc::new(SystemClipboardPort::with_backend(Arc::new(
            MemoryClipboardBackend::new(),
        )))),
        system_control: None,
        power_control_override: Some(power_control),
        capturer_factory: Some(capturer_factory),
        injector_factory: Some(injector_factory),
    };

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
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
                client_name: "Wave1-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;
    Ok((host, viewer_ep, transport))
}

/// 在有界超时内等待满足条件的控制消息。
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

/// 验证 `FileBrowser`（`ListRoots`、`ListDir` 排序与盘符根 `parent == ""`、`CreateDir` 含路径穿越拦截）、
/// 显式 `Offer.remote_path` 上传（含 `.nndesk.part` 续传）与 `DownloadRequest` 流式下载全闭环。
#[tokio::test]
async fn file_browser_explicit_upload_resume_and_download_e2e() -> TestResult {
    let tmp = TempDirGuard::new("files")?;
    let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(workspace.join("zeta_dir"))?;
    fs::create_dir_all(workspace.join("alpha_dir"))?;
    fs::write(workspace.join("b_file.txt"), b"hello-b")?;
    fs::write(workspace.join("a_file.txt"), b"hello-a-1234")?;

    let power = Arc::new(SlowMockPowerControl::new(Duration::from_millis(10)));
    let input_counter = Arc::new(AtomicUsize::new(0));
    let (host, viewer_ep, transport) =
        start_host_and_connect_viewer(layout.clone(), power, input_counter, true).await?;

    // 1. FileBrowser: ListRoots、CreateDir（合法与路径穿越拦截）与 ListDir 排序验证。
    let fb_stream = transport
        .open_bulk_stream(BulkChannelKind::FileBrowser)
        .await?;
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListRoots))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
            path,
            parent,
            entries,
            error,
        })) => {
            assert!(path.is_empty());
            assert_eq!(parent, None);
            assert_eq!(error, None);
            assert!(
                entries.iter().any(|e| e.kind == RemoteFsEntryKind::Drive),
                "ListRoots 必须至少返回一个盘符或根目录"
            );
        }
        other => return Err(format!("ListRoots 返回非预期帧：{other:?}").into()),
    }

    // 合法新建子目录
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::CreateDir {
            parent_path: workspace.to_string_lossy().into_owned(),
            name: "mid_created".to_owned(),
        }))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::OpResult { ok, error, .. })) => {
            assert!(ok, "合法目录名创建应成功：{error:?}");
            assert!(workspace.join("mid_created").is_dir());
        }
        other => return Err(format!("CreateDir 合法请求返回非预期帧：{other:?}").into()),
    }

    // 非法穿越目录名必须被拦截
    for bad_name in ["../escape", "sub/dir", "CON", "", ".."] {
        fb_stream
            .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::CreateDir {
                parent_path: workspace.to_string_lossy().into_owned(),
                name: bad_name.to_owned(),
            }))
            .await?;
        match fb_stream.recv_frame().await? {
            Some(BulkFrame::FileBrowser(FileBrowserFrame::OpResult { ok, error, .. })) => {
                assert!(!ok, "非法目录名 {bad_name:?} 必须被拒绝");
                assert!(error.is_some());
            }
            other => return Err(format!("CreateDir 非法名返回非预期帧：{other:?}").into()),
        }
    }

    // ListDir：验证包含 `..` 的路径穿越请求必须被显式拒绝
    for traversal in [
        "..".to_owned(),
        "../escape".to_owned(),
        format!("{}/../escape", workspace.to_string_lossy()),
    ] {
        fb_stream
            .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListDir {
                path: traversal.clone(),
            }))
            .await?;
        match fb_stream.recv_frame().await? {
            Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
                entries,
                parent,
                error,
                ..
            })) => {
                assert!(
                    entries.is_empty(),
                    "ListDir 含 `..` 路径 {traversal:?} 不得返回目录项"
                );
                assert_eq!(parent, None);
                assert!(
                    error.is_some(),
                    "ListDir 含 `..` 路径 {traversal:?} 必须返回明确错误"
                );
            }
            other => return Err(format!("ListDir 路径穿越返回非预期帧：{other:?}").into()),
        }
    }

    // ListDir：验证目录排在文件前、按名称排序且返回准确 parent
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListDir {
            path: workspace.to_string_lossy().into_owned(),
        }))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
            entries,
            parent,
            error,
            ..
        })) => {
            assert_eq!(error, None);
            assert_eq!(parent, Some(tmp.path().to_string_lossy().into_owned()));
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(
                names,
                vec![
                    "alpha_dir",
                    "mid_created",
                    "zeta_dir",
                    "a_file.txt",
                    "b_file.txt"
                ]
            );
            assert_eq!(entries[3].kind, RemoteFsEntryKind::File);
            assert_eq!(entries[3].size_bytes, 12);
        }
        other => return Err(format!("ListDir 返回非预期帧：{other:?}").into()),
    }
    let _ = fb_stream.close().await;

    // 校验盘符根目录（或 `/`）的 parent 返回 `Some("")` 以便跳回“此电脑”。
    #[cfg(windows)]
    let root_path = "C:\\";
    #[cfg(not(windows))]
    let root_path = "/";
    if let FileBrowserFrame::DirListing { parent, .. } = list_directory_blocking(root_path) {
        assert_eq!(parent, Some(String::new()));
    }

    // 2. 上传到显式 `Offer.remote_path` 目录（绝不可被忽略回落到 downloads/）。
    let explicit_dir = tmp.path().join("explicit-target");
    fs::create_dir_all(&explicit_dir)?;
    let upload_data: Vec<u8> = (0..150_000usize)
        .map(|i| ((i.wrapping_mul(29) ^ 0x5A) & 0xFF) as u8)
        .collect();
    let upload_hash = compute_blake3(&upload_data);
    let upload_id = TransferId::new();

    let up_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    up_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: upload_id,
            file_name: "placed-here.bin".to_owned(),
            remote_path: explicit_dir.to_string_lossy().into_owned(),
            total_bytes: upload_data.len() as u64,
            chunk_size: 65_536,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        up_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: upload_id,
            resume_offset: 0,
        }))
    );
    for (idx, chunk) in upload_data.chunks(65_536).enumerate() {
        up_stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: upload_id,
                offset: (idx * 65_536) as u64,
                data: chunk.to_vec(),
            }))
            .await?;
    }
    up_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: upload_id,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        up_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: upload_id,
            next_offset: upload_data.len() as u64,
        }))
    );
    let _ = up_stream.close().await;

    assert_eq!(fs::read(explicit_dir.join("placed-here.bin"))?, upload_data);
    assert!(
        !layout
            .root()
            .join("downloads")
            .join("placed-here.bin")
            .exists()
    );

    // 3. 验证 `.nndesk.part` 真实断点续传：预写入前 64 KiB，宿主应回发 `resume_offset == 65536` 并校验全文件 BLAKE3。
    let resume_id = TransferId::new();
    let part_file = explicit_dir.join(format!(".{}.nndesk.part", resume_id.0));
    fs::write(&part_file, &upload_data[..65_536])?;

    let resume_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    resume_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: resume_id,
            file_name: "resumed.bin".to_owned(),
            remote_path: explicit_dir.to_string_lossy().into_owned(),
            total_bytes: upload_data.len() as u64,
            chunk_size: 65_536,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        resume_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: resume_id,
            resume_offset: 65_536,
        }))
    );
    let mut offset = 65_536usize;
    while offset < upload_data.len() {
        let end = (offset + 65_536).min(upload_data.len());
        resume_stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: resume_id,
                offset: offset as u64,
                data: upload_data[offset..end].to_vec(),
            }))
            .await?;
        offset = end;
    }
    resume_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: resume_id,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        resume_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: resume_id,
            next_offset: upload_data.len() as u64,
        }))
    );
    let _ = resume_stream.close().await;
    assert_eq!(fs::read(explicit_dir.join("resumed.bin"))?, upload_data);
    assert!(!part_file.exists());

    // 4. 下载（DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack + BLAKE3 核验）。
    let source_path = workspace.join("download-source.bin");
    let source_bytes: Vec<u8> = (0..200_000usize)
        .map(|i| ((i.wrapping_mul(73) + 17) & 0xFF) as u8)
        .collect();
    fs::write(&source_path, &source_bytes)?;
    let expected_dl_hash = compute_blake3(&source_bytes);
    let dl_id = TransferId::new();

    let dl_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    dl_stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: dl_id,
                remote_path: source_path.to_string_lossy().into_owned(),
                resume_offset: 0,
            },
        ))
        .await?;

    match dl_stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            total_bytes,
            chunk_size,
            blake3_hash,
            ..
        })) => {
            assert_eq!(transfer_id, dl_id);
            assert_eq!(file_name, "download-source.bin");
            assert_eq!(total_bytes, source_bytes.len() as u64);
            assert_eq!(chunk_size, 65_536);
            assert_eq!(blake3_hash, expected_dl_hash);
        }
        other => return Err(format!("DownloadRequest 未收到预期 Offer：{other:?}").into()),
    }

    dl_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: dl_id,
            resume_offset: 0,
        }))
        .await?;

    let mut downloaded = Vec::with_capacity(source_bytes.len());
    loop {
        match dl_stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) => {
                assert_eq!(transfer_id, dl_id);
                assert_eq!(offset, downloaded.len() as u64);
                downloaded.extend_from_slice(&data);
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) => {
                assert_eq!(transfer_id, dl_id);
                assert_eq!(blake3_hash, expected_dl_hash);
                break;
            }
            other => return Err(format!("下载流收到非预期帧：{other:?}").into()),
        }
    }
    assert_eq!(downloaded, source_bytes);
    assert_eq!(compute_blake3(&downloaded), expected_dl_hash);

    dl_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: dl_id,
            next_offset: downloaded.len() as u64,
        }))
        .await?;
    let _ = dl_stream.close().await;

    // 下载目录路径必须被拒绝
    let bad_dl_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    bad_dl_stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: TransferId::new(),
                remote_path: workspace.to_string_lossy().into_owned(),
                resume_offset: 0,
            },
        ))
        .await?;
    assert!(matches!(
        bad_dl_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    let _ = bad_dl_stream.close().await;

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

/// 验证 Plane 0 非阻塞控制循环（1200ms 慢电源 OS 调用绝不阻塞 `Ping`/`InputReliable`）、
/// 分辨率/缩放/应用/防窥/音频策略控制闭环及断线按脏标记精准恢复。
#[tokio::test]
async fn non_blocking_control_loop_and_selective_disconnect_cleanup() -> TestResult {
    let tmp = TempDirGuard::new("ctrl")?;
    let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
    let power = Arc::new(SlowMockPowerControl::new(Duration::from_millis(1_200)));
    let input_counter = Arc::new(AtomicUsize::new(0));

    let (host, viewer_ep, transport) = start_host_and_connect_viewer(
        layout,
        Arc::clone(&power) as Arc<dyn HostPowerControlPort>,
        Arc::clone(&input_counter),
        true,
    )
    .await?;

    // 1. 先发送阻塞 1200ms 的 PowerAction，再立刻发 Ping + InputReliable：
    //    Pong 必须在远小于 1200ms（< 400ms）内返回，且可靠输入立即可达！
    let started = Instant::now();
    transport
        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen))
        .await?;
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::ReleaseAllModifiers,
        ))
        .await?;
    transport
        .send_control(&ControlMessage::Ping {
            seq: 77,
            client_ts_us: 123_456,
        })
        .await?;

    let pong_seq = wait_for_control(&transport, Duration::from_millis(500), |msg| match msg {
        ControlMessage::Pong { seq, .. } if seq == 77 => Some(seq),
        _ => None,
    })
    .await?;
    let pong_elapsed = started.elapsed();
    assert_eq!(pong_seq, 77);
    assert!(
        pong_elapsed < Duration::from_millis(500),
        "慢 OS 调用不得阻塞 Plane 0 Ping/Pong，实际耗时 {pong_elapsed:?}"
    );
    assert!(
        input_counter.load(Ordering::SeqCst) >= 1,
        "慢 OS 调用期间 InputReliable 必须实时注入"
    );

    // 稍后应收到异步完成后的 PowerAction SystemControlAck
    let power_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PowerAction(RemotePowerAction::LockScreen),
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(power_ack);

    // 2. 验证 ListDisplayModes / SetDisplayMode / SetDisplayScale / ListInstalledApps / LaunchRemoteApp / SetPrivacyMode。
    transport
        .send_control(&ControlMessage::ListDisplayModes { display_id: 0 })
        .await?;
    let modes = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::DisplayModesList {
            display_id: 0,
            modes,
        } => Some(modes),
        _ => None,
    })
    .await?;
    assert_eq!(modes.len(), 2);

    transport
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        })
        .await?;
    let mut got_mode_topo = false;
    let mut got_mode_ack = false;
    let mode_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < mode_deadline && (!got_mode_topo || !got_mode_ack) {
        let remain = mode_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list)
                    if list.iter().any(|d| d.width == 2560 && d.height == 1440) =>
                {
                    got_mode_topo = true;
                }
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::DisplayMode,
                    accepted: true,
                    ..
                } => got_mode_ack = true,
                _ => {}
            }
        }
    }
    assert!(got_mode_topo && got_mode_ack);

    transport
        .send_control(&ControlMessage::SetDisplayScale {
            display_id: 0,
            scale_percent: 150,
        })
        .await?;
    let scale_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayScale,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(scale_ack);

    transport
        .send_control(&ControlMessage::ListInstalledApps)
        .await?;
    let apps = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::InstalledAppsList { apps } => Some(apps),
        _ => None,
    })
    .await?;
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "Notepad");

    transport
        .send_control(&ControlMessage::LaunchRemoteApp {
            name: "Notepad".to_owned(),
            executable_path: "C:\\Windows\\notepad.exe".to_owned(),
            args: vec!["readme.txt".to_owned()],
        })
        .await?;
    let launch_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::LaunchApp,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(launch_ack);

    // 3. 开启防窥黑幕、关闭断线恢复宿主音频并静音宿主（不触碰键鼠锁定），验证断线按脏标记精准恢复。
    transport
        .send_control(&ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::BlackoutCurtain,
        })
        .await?;
    let priv_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PrivacyScreen,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(priv_ack);

    transport
        .send_control(&ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect: false,
        })
        .await?;
    transport
        .send_control(&ControlMessage::MuteHostAudio { muted: true })
        .await?;
    let mute_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::MuteHostAudio,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(mute_ack);

    // 断开会话
    transport
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < cleanup_deadline
        && (!power.privacy_off_called.load(Ordering::SeqCst)
            || !power.display_restore_called.load(Ordering::SeqCst))
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        power.privacy_off_called.load(Ordering::SeqCst),
        "触碰过防窥模式，断线必须调用 set_privacy_mode(Off)"
    );
    assert!(
        power.display_restore_called.load(Ordering::SeqCst),
        "修改过分辨率/缩放，断线必须调用 restore_display_settings()"
    );
    assert!(
        !power.audio_restore_called.load(Ordering::SeqCst),
        "restore_on_disconnect=false 时断线严禁恢复宿主音频：{:?}",
        power.snapshot()
    );
    assert!(
        !power.input_unlock_called.load(Ordering::SeqCst),
        "未触碰键鼠锁定时断线不应多余调用 set_input_locked(false)：{:?}",
        power.snapshot()
    );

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

/// 验证 `list_directory_blocking` 拒绝任何包含 `Component::ParentDir`（`..`）的路径，与桌面端行为严格对齐。
#[test]
fn list_dir_rejects_parent_dir_traversal() {
    for bad_path in ["..", "../secret", "C:\\Windows\\..\\System32", "foo/bar/.."] {
        match list_directory_blocking(bad_path) {
            FileBrowserFrame::DirListing {
                entries,
                parent,
                error,
                ..
            } => {
                assert!(entries.is_empty(), "{bad_path:?} 不得列出目录项");
                assert_eq!(parent, None);
                assert!(
                    error.as_deref().is_some_and(|msg| msg.contains("..")),
                    "{bad_path:?} 应返回包含 `..` 提示的错误，实际：{error:?}"
                );
            }
            other => panic!("预期返回 DirListing 错误帧，实际：{other:?}"),
        }
    }
}

/// 验证 `RestoreDisplays` 会同时还原物理分辨率/DPI 缩放并清除脏标记（断线不重复恢复），
/// 以及失败的 OS 控制调用绝不会提前污染脏标记从而误触发断线恢复。
#[tokio::test]
async fn restore_displays_restores_physical_settings_and_failed_ops_skip_dirty_flags() -> TestResult
{
    // 1. 验证 RestoreDisplays：修改分辨率后显式发送 RestoreDisplays，
    //    应立即调用 restore_display_settings()、广播 DisplayTopology、回发成功 Ack，并清零脏标记。
    let tmp_restore = TempDirGuard::new("restore-disp")?;
    let layout_restore = DataDirLayout::from_root(tmp_restore.path().join("host-data"))?;
    let power_ok = Arc::new(SlowMockPowerControl::new(Duration::ZERO));
    let (host_ok, viewer_ep_ok, transport_ok) = start_host_and_connect_viewer(
        layout_restore,
        Arc::clone(&power_ok) as Arc<dyn HostPowerControlPort>,
        Arc::new(AtomicUsize::new(0)),
        true,
    )
    .await?;

    transport_ok
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        })
        .await?;
    let mode_ack = wait_for_control(&transport_ok, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayMode,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(mode_ack);

    transport_ok
        .send_control(&ControlMessage::RestoreDisplays)
        .await?;
    let mut got_restore_topo = false;
    let mut got_restore_ack = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (!got_restore_topo || !got_restore_ack) {
        let remain = deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport_ok.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list)
                    if list.iter().any(|d| d.width == 1920 && d.height == 1080) =>
                {
                    got_restore_topo = true;
                }
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::RestoreDisplays,
                    accepted: true,
                    ..
                } => got_restore_ack = true,
                _ => {}
            }
        }
    }
    assert!(got_restore_topo && got_restore_ack);
    assert_eq!(
        power_ok.display_restore_count.load(Ordering::SeqCst),
        1,
        "RestoreDisplays 必须立即调用一次 restore_display_settings()"
    );

    transport_ok
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let _ = transport_ok
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep_ok
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host_ok
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    assert_eq!(
        power_ok.display_restore_count.load(Ordering::SeqCst),
        1,
        "RestoreDisplays 清除 display_mode_modified 后，断线不应重复调用 restore_display_settings()"
    );

    // 2. 验证所有失败的 OS 控制调用均不置位脏标记，断线时零误恢复。
    let tmp_fail = TempDirGuard::new("fail-dirty")?;
    let layout_fail = DataDirLayout::from_root(tmp_fail.path().join("host-data"))?;
    let power_fail = Arc::new(SlowMockPowerControl::failing());
    let (host_fail, viewer_ep_fail, transport_fail) = start_host_and_connect_viewer(
        layout_fail,
        Arc::clone(&power_fail) as Arc<dyn HostPowerControlPort>,
        Arc::new(AtomicUsize::new(0)),
        true,
    )
    .await?;

    let failing_cmds = [
        (
            ControlMessage::LockRemoteInput { locked: true },
            SystemControlKind::LockRemoteInput,
        ),
        (
            ControlMessage::SetPrivacyMode {
                mode: PrivacyScreenMode::BlackoutCurtain,
            },
            SystemControlKind::PrivacyScreen,
        ),
        (
            ControlMessage::PrivacyScreen { enabled: true },
            SystemControlKind::PrivacyScreen,
        ),
        (
            ControlMessage::MuteHostAudio { muted: true },
            SystemControlKind::MuteHostAudio,
        ),
        (
            ControlMessage::SetDisplayMode {
                display_id: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            SystemControlKind::DisplayMode,
        ),
        (
            ControlMessage::SetDisplayScale {
                display_id: 0,
                scale_percent: 150,
            },
            SystemControlKind::DisplayScale,
        ),
    ];

    for (cmd, expected_kind) in failing_cmds {
        transport_fail.send_control(&cmd).await?;
        let accepted = wait_for_control(&transport_fail, Duration::from_secs(2), |msg| match msg {
            ControlMessage::SystemControlAck {
                action, accepted, ..
            } if action == expected_kind => Some(accepted),
            _ => None,
        })
        .await?;
        assert!(!accepted, "{expected_kind:?} 模拟失败应回发 accepted=false");
    }

    transport_fail
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let _ = transport_fail
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep_fail
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host_fail
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;

    assert!(
        !power_fail.input_unlock_called.load(Ordering::SeqCst),
        "LockRemoteInput 失败后断线不应误调用 set_input_locked(false)"
    );
    assert!(
        !power_fail.privacy_off_called.load(Ordering::SeqCst),
        "PrivacyScreen/SetPrivacyMode 失败后断线不应误调用 set_privacy_mode(Off)"
    );
    assert!(
        !power_fail.audio_restore_called.load(Ordering::SeqCst),
        "MuteHostAudio 失败后断线不应误调用 restore_host_audio_state()"
    );
    assert!(
        !power_fail.display_restore_called.load(Ordering::SeqCst),
        "SetDisplayMode/SetDisplayScale 失败后断线不应误调用 restore_display_settings()"
    );
    Ok(())
}
