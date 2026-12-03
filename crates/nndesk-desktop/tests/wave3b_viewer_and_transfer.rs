//! Wave-3B 回归测试：覆盖本机双栏文件浏览与目录创建安全校验、`TransferManager` 暂停/恢复/取消/清空状态机、
//! `DesktopUiBridge` 快速启动应用持久化与窗口指令派发，以及 `LiveViewerSession` 协商档位同步/音量/锁屏/退出关窗闭环。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::unbounded;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DisplayModeDescriptor, FileTransferService, InstalledAppDescriptor, StreamNegotiation,
    ViewerConnectRequest,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
        TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceId, DeviceOs, EndpointIdentity,
    QuickLaunchApp, StreamProfile, TransferDirection, TransferState, TransferTask,
    TransferTaskSpec, TransportPathKind, VideoCodecKind,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_protocol::{
    BulkFrame, DatagramPacket, FileBrowserFrame, FileTransferFrame, RemoteFsEntryKind,
    VideoFrameHeader,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SystemControlAck};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

use nndesk_desktop::{
    file_browser_client::{
        create_local_dir, join_remote_path, list_local_dir, list_local_roots, remote_path_basename,
    },
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    transfer_manager::{TransferManager, wait_if_paused},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

/// 校验本机盘符/快捷目录枚举、子目录排序（文件夹优先于文件）以及安全新建目录与非法名拦截。
#[test]
fn local_fs_listing_sorting_and_mkdir_validation() {
    let roots = list_local_roots().expect("list_local_roots should succeed");
    assert!(
        !roots.entries.is_empty(),
        "本机根目录列表应至少包含一个盘符或根目录"
    );

    let tmp = TempDir::new().expect("temp dir");
    let root_str = tmp.path().to_string_lossy().into_owned();

    // 故意乱序创建文件与文件夹，验证目录优先且按字母排序。
    std::fs::write(tmp.path().join("zeta.txt"), b"hello").expect("write zeta");
    std::fs::write(tmp.path().join("alpha.txt"), b"world").expect("write alpha");
    let created_b = create_local_dir(&root_str, "beta_dir").expect("create beta_dir");
    let created_a = create_local_dir(&root_str, "Alpha_Dir").expect("create Alpha_Dir");
    assert!(std::path::Path::new(&created_a).is_dir());
    assert!(std::path::Path::new(&created_b).is_dir());

    let listing = list_local_dir(&root_str).expect("list temp dir");
    assert_eq!(listing.entries.len(), 4);
    assert_eq!(listing.entries[0].kind, RemoteFsEntryKind::Directory);
    assert_eq!(listing.entries[0].name, "Alpha_Dir");
    assert_eq!(listing.entries[1].kind, RemoteFsEntryKind::Directory);
    assert_eq!(listing.entries[1].name, "beta_dir");
    assert_eq!(listing.entries[2].kind, RemoteFsEntryKind::File);
    assert_eq!(listing.entries[2].name, "alpha.txt");
    assert_eq!(listing.entries[3].kind, RemoteFsEntryKind::File);
    assert_eq!(listing.entries[3].name, "zeta.txt");

    // 校验非法路径穿越、路径分隔符与 Windows 保留名均被严格拦截。
    assert!(create_local_dir(&root_str, "..").is_err());
    assert!(create_local_dir(&root_str, "bad/name").is_err());
    assert!(create_local_dir(&root_str, "bad\\name").is_err());
    assert!(create_local_dir(&root_str, "CON").is_err());

    // 校验跨平台远端路径拼接与基名提取。
    assert_eq!(
        join_remote_path(r"C:\Users\Demo", "docs"),
        r"C:\Users\Demo\docs"
    );
    assert_eq!(join_remote_path("/home/demo", "docs"), "/home/demo/docs");
    assert_eq!(
        remote_path_basename(r"D:\Work\report.pdf").as_deref(),
        Some("report.pdf")
    );
    assert_eq!(
        remote_path_basename("/var/log/app.log").as_deref(),
        Some("app.log")
    );
}

/// 校验 `TransferManager` 的单任务与批量暂停、恢复、取消、重试目标查询及清空终态记录闭环。
#[test]
fn transfer_manager_pause_resume_cancel_and_clear_transitions() {
    let service = Arc::new(FileTransferService::new());
    let mgr = TransferManager::new(service);

    let mut t1 = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "a.bin".to_owned(),
            local_path: "/tmp/a.bin".to_owned(),
            remote_path: "/remote/a.bin".to_owned(),
            total_bytes: 1024,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("task 1");
    t1.transition_to(TransferState::InProgress, Utc::now())
        .expect("t1 in progress");
    let id1 = t1.id;
    let ctrl1 = mgr.register_tracked_task(
        t1,
        None,
        "peer-ep-1".to_owned(),
        Some("/remote".to_owned()),
        TransportPathKind::DirectLan,
    );

    let mut t2 = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Download,
            file_name: "b.bin".to_owned(),
            local_path: "/tmp/b.bin".to_owned(),
            remote_path: "/remote/b.bin".to_owned(),
            total_bytes: 2048,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("task 2");
    t2.transition_to(TransferState::InProgress, Utc::now())
        .expect("t2 in progress");
    let id2 = t2.id;
    let ctrl2 = mgr.register_tracked_task(
        t2,
        None,
        "peer-ep-1".to_owned(),
        Some("/tmp".to_owned()),
        TransportPathKind::Relay,
    );

    // 单任务暂停与恢复。
    mgr.pause_transfer(id1).expect("pause t1");
    assert!(ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        mgr.list_progress_items()
            .into_iter()
            .find(|i| i.task.id == id1)
            .expect("t1 present")
            .task
            .state,
        TransferState::Paused
    );

    mgr.resume_transfer(id1).expect("resume t1");
    assert!(!ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        mgr.list_progress_items()
            .into_iter()
            .find(|i| i.task.id == id1)
            .expect("t1 present")
            .task
            .state,
        TransferState::InProgress
    );

    // 批量暂停与批量恢复。
    mgr.pause_all().expect("pause all");
    assert!(ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert!(ctrl2.paused.load(std::sync::atomic::Ordering::Acquire));
    mgr.resume_all().expect("resume all");
    assert!(!ctrl1.paused.load(std::sync::atomic::Ordering::Acquire));
    assert!(!ctrl2.paused.load(std::sync::atomic::Ordering::Acquire));

    // 取消单任务并核验重试元数据。
    mgr.cancel_transfer(id2).expect("cancel t2");
    assert!(ctrl2.cancel_flag.load(std::sync::atomic::Ordering::Acquire));
    let retry = mgr
        .retry_meta(id2)
        .expect("retry meta for cancelled download");
    assert_eq!(retry.direction, TransferDirection::Download);
    assert_eq!(retry.remote_path, "/remote/b.bin");

    // 清理终态仅移除已取消的 t2，保留进行中的 t1。
    mgr.clear_finished().expect("clear finished");
    let remaining = mgr.list_progress_items();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].task.id, id1);

    // 批量取消并再次清空全部终态记录。
    mgr.cancel_all().expect("cancel all");
    mgr.clear_finished().expect("clear all finished");
    assert!(mgr.list_progress_items().is_empty());
}

/// 校验 `DesktopUiBridge` 快速启动应用增删持久化与打开独立文件传输窗口命令派发。
#[test]
fn desktop_ui_bridge_persists_quick_apps_and_opens_file_transfer_window() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let tmp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf()).expect("layout");
    let desktop = rt
        .block_on(DesktopRuntime::start(rt.handle().clone(), layout, true))
        .expect("start desktop runtime");
    let cmd_rx = desktop
        .take_window_command_receiver()
        .expect("window command rx");

    let target_ep = EndpointIdentity::parse("wave3b_quick_app_peer_0123456789abcdef").expect("ep");
    let device = rt
        .block_on(
            desktop
                .directory
                .add_device("办公主力机", target_ep, DeviceOs::Windows),
        )
        .expect("add device");

    let bridge = desktop.ui_bridge();
    let app_id = Uuid::new_v4();
    let quick_app = QuickLaunchApp {
        id: app_id,
        name: "记事本".to_owned(),
        executable_path: r"C:\Windows\System32\notepad.exe".to_owned(),
        args: vec!["notes.txt".to_owned()],
        icon_key: Some("editor".to_owned()),
    };

    let updated = bridge
        .upsert_quick_app(device.id, quick_app.clone())
        .expect("upsert quick app");
    assert_eq!(updated.quick_apps.len(), 1);
    assert_eq!(updated.quick_apps[0].name, "记事本");

    // 重新查询设备列表确认已真正落盘 SQLite。
    let reloaded = bridge
        .devices()
        .into_iter()
        .find(|d| d.id == device.id)
        .expect("device reloaded");
    assert_eq!(reloaded.quick_apps.len(), 1);
    assert_eq!(reloaded.quick_apps[0].id, app_id);

    // 删除快速启动应用并验证持久化同步移除。
    let after_remove = bridge
        .remove_quick_app(device.id, app_id)
        .expect("remove quick app");
    assert!(after_remove.quick_apps.is_empty());

    // 校验打开独立双栏文件传输窗口指令已投递到 GPUI 窗口编排通道。
    bridge
        .open_file_transfer_window(device.id)
        .expect("open file transfer window");
    let cmd = cmd_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive window command");
    assert!(matches!(
        cmd,
        WindowCommand::OpenFileTransferWindow { device_id } if device_id == device.id
    ));

    rt.block_on(
        desktop.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
            Duration::from_secs(4),
        )),
    )
    .expect("shutdown desktop runtime");
}

/// 校验 `LiveViewerSession` 与 `DesktopSessionBridge` 的锁屏开关、音量夹紧、显示模式/应用列表缓存与退出关窗指令。
#[tokio::test]
async fn viewer_session_bridge_wiring_volume_lock_apps_and_close_window() {
    let tmp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback endpoint"),
    );
    let target_ep = EndpointIdentity::parse("wave3b_viewer_peer_0123456789abcdef").expect("ep");
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(target_ep),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: b"123456".to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "wave3b-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let endpoint_port: Arc<dyn TransportEndpoint> = endpoint.clone();
    let ft = Arc::new(FileTransferService::new());
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "测试被控机".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: endpoint_port,
        request: req,
        file_transfer: Arc::clone(&ft),
        clipboard: None,
        diagnostics_dir: tmp.path().to_path_buf(),
        prefer_hardware_decoder: true,
        enable_audio_playback: false,
    })
    .expect("create viewer session");

    let (win_tx, win_rx) = unbounded();
    let mgr = TransferManager::new(ft);
    let bridge = DesktopSessionBridge::with_desktop_hooks(Arc::clone(&session), win_tx, mgr);

    // 1. 音量夹紧与实时读取。
    bridge.set_audio_volume(0.35).expect("set volume");
    assert!((bridge.audio_volume() - 0.35).abs() < 1e-4);
    bridge.set_audio_volume(1.8).expect("clamp high volume");
    assert!((bridge.audio_volume() - 1.0).abs() < 1e-4);

    // 2. 自动锁屏标记原子消费语义（防止原生关闭与菜单退出双路径重复下发）。
    bridge.set_lock_on_disconnect(true);
    assert!(session.lock_on_disconnect());
    assert!(session.take_lock_on_disconnect());
    assert!(!session.lock_on_disconnect());

    // 3. 远端显示器可选模式与已安装应用等待器。
    session.update_display_modes(
        0,
        vec![DisplayModeDescriptor {
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        }],
    );
    let modes = bridge.available_display_modes(0);
    assert_eq!(modes.len(), 1);
    assert_eq!(modes[0].refresh_hz, 144);

    let apps_rx = session.register_installed_apps_waiter();
    session.update_installed_apps(vec![InstalledAppDescriptor {
        name: "VS Code".to_owned(),
        executable_path: r"C:\Program Files\Microsoft VS Code\Code.exe".to_owned(),
        icon_key: None,
    }]);
    let apps = apps_rx.await.expect("installed apps waiter notified");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "VS Code");

    // 4. 协商降级同步回会话配置，避免重启或快照失真。
    session.sync_profile_from_negotiated(&StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 8000,
        display_id: 0,
        audio_enabled: false,
    });

    // 5. 主动断开应向 GPUI 窗口线程派发 `CloseSessionWindow` 避免窗口冻结停留。
    let sid = session.session_id();
    bridge.disconnect("test exit").expect("disconnect");
    let cmd = tokio::task::spawn_blocking(move || win_rx.recv_timeout(Duration::from_secs(3)))
        .await
        .expect("join")
        .expect("receive close window command");
    assert!(matches!(
        cmd,
        WindowCommand::CloseSessionWindow { session_id } if session_id == sid
    ));

    let _ = endpoint
        .shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await;
}

/// 构造用于暂停/恢复/取消竞态回归测试的进行中上传任务。
fn make_in_progress_upload_task() -> TransferTask {
    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "race.bin".to_owned(),
            local_path: "/tmp/race.bin".to_owned(),
            remote_path: "/remote/race.bin".to_owned(),
            total_bytes: 1024 * 1024,
            chunk_size: 64 * 1024,
            expected_blake3: None,
        },
        Utc::now(),
    )
    .expect("create task");
    task.transition_to(TransferState::InProgress, Utc::now())
        .expect("transition to in progress");
    task
}

/// 确定性回归测试：在 `wait_if_paused` 回调 `on_task_update` 窗口内同步触发 `resume` 与 `cancel`，
/// 以及多线程高速 `pause -> resume` / `pause -> cancel` 竞态，验证先 `enable()` 后读状态彻底消除唤醒丢失死锁。
#[tokio::test]
async fn wait_if_paused_eliminates_lost_wakeup_on_resume_and_cancel_races() {
    // 1. 确定性复现原死锁窗口：在 `on_task_update(Paused)` 内部立即清除 paused 并 notify_waiters。
    {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let paused_cb = Arc::clone(&paused);
        let notify_cb = Arc::clone(&notify);
        let mut updates = Vec::new();
        let mut on_update = |t: TransferTask| {
            updates.push(t.state);
            if t.state == TransferState::Paused {
                paused_cb.store(false, Ordering::Release);
                notify_cb.notify_waiters();
            }
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("pause -> resume 窗口竞态绝不能死锁");
        assert_eq!(task.state, TransferState::InProgress);
        assert_eq!(
            updates,
            vec![TransferState::Paused, TransferState::InProgress]
        );
    }

    // 2. 确定性复现 pause -> cancel 窗口竞态：在 `on_task_update(Paused)` 内部立即置位 cancel 并 notify_waiters。
    {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let cancel_cb = Arc::clone(&cancel_flag);
        let paused_cb = Arc::clone(&paused);
        let notify_cb = Arc::clone(&notify);
        let mut on_update = |t: TransferTask| {
            if t.state == TransferState::Paused {
                cancel_cb.store(true, Ordering::Release);
                paused_cb.store(false, Ordering::Release);
                notify_cb.notify_waiters();
            }
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("pause -> cancel 窗口竞态绝不能死锁");
        assert!(cancel_flag.load(Ordering::Acquire));
    }

    // 3. 并发高速 pause -> resume 与 pause -> cancel 压力回归（64 轮）。
    for round in 0..64u32 {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let cancel_waker = Arc::clone(&cancel_flag);
        let paused_waker = Arc::clone(&paused);
        let notify_waker = Arc::clone(&notify);
        let trigger_cancel = round % 2 == 1;

        let waker = tokio::spawn(async move {
            tokio::task::yield_now().await;
            if trigger_cancel {
                cancel_waker.store(true, Ordering::Release);
            }
            paused_waker.store(false, Ordering::Release);
            notify_waker.notify_waiters();
        });

        let mut on_update = |_t: TransferTask| {};
        tokio::time::timeout(
            Duration::from_secs(2),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("并发 pause -> resume/cancel 绝不能发生唤醒丢失死锁");
        waker.await.expect("waker join");
    }
}

/// 模拟单次文件浏览 RPC 批量流，按预设响应脚本回复 `CreateDir` / `ListDir`。
struct MockBrowserStream {
    response: Mutex<Option<FileBrowserFrame>>,
    create_dir_reply: FileBrowserFrame,
    list_dir_reply: FileBrowserFrame,
}

#[async_trait::async_trait]
impl BulkStream for MockBrowserStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let reply = match frame {
            BulkFrame::FileBrowser(FileBrowserFrame::CreateDir { .. }) => {
                self.create_dir_reply.clone()
            }
            BulkFrame::FileBrowser(FileBrowserFrame::ListDir { .. }) => self.list_dir_reply.clone(),
            _ => FileBrowserFrame::OpResult {
                ok: false,
                path: String::new(),
                error: Some("unexpected frame".to_owned()),
            },
        };
        *self.response.lock().unwrap_or_else(|p| p.into_inner()) = Some(reply);
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self
            .response
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .map(BulkFrame::FileBrowser))
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 用于验证递归目录上传建目录失败行为的轻量级模拟 `PeerTransport`。
struct MockUploadDirTransport {
    endpoint_id: EndpointIdentity,
    create_dir_reply: FileBrowserFrame,
    list_dir_reply: FileBrowserFrame,
    file_transfer_opens: AtomicUsize,
}

#[async_trait::async_trait]
impl PeerTransport for MockUploadDirTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint_id.clone()
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            path_kind: TransportPathKind::DirectLan,
            rtt_ms: 1,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
        }
    }

    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        match kind {
            BulkChannelKind::FileBrowser => Ok(Box::new(MockBrowserStream {
                response: Mutex::new(None),
                create_dir_reply: self.create_dir_reply.clone(),
                list_dir_reply: self.list_dir_reply.clone(),
            })),
            BulkChannelKind::FileTransfer => {
                self.file_transfer_opens.fetch_add(1, Ordering::SeqCst);
                Err(AppError::Transport("mock transfer stream stop".to_owned()))
            }
            _ => Err(AppError::Transport("unsupported".to_owned())),
        }
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 回归测试：递归目录上传当远端 `CreateDir` 失败（或同名文件冲突）时，绝不继续上传文件覆盖远端路径，
/// 并向 `TransferManager` 写入明确失败记录；仅当已存在且经 `ListDir` 确认为目录时才继续上传。
#[tokio::test]
async fn recursive_dir_upload_aborts_on_create_dir_failure_and_allows_verified_existing_dir() {
    let tmp = TempDir::new().expect("temp dir");
    let local_folder = tmp.path().join("project_docs");
    std::fs::create_dir_all(&local_folder).expect("mkdir local_folder");
    std::fs::write(local_folder.join("a.txt"), b"alpha").expect("write a.txt");
    std::fs::write(local_folder.join("b.txt"), b"beta").expect("write b.txt");
    let ep = EndpointIdentity::parse("wave4_dir_upload_peer_0123456789abcdef").expect("ep");

    // 场景 1：CreateDir 返回权限拒绝 -> 必须返回 Err、记录 Failed 任务且打开 0 条文件上传流。
    let mgr_denied = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_denied = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some("权限不足：禁止创建目录".to_owned()),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: Some("不存在".to_owned()),
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res = mgr_denied
        .upload_directory_recursive(
            Arc::clone(&transport_denied) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder.clone(),
            "/remote".to_owned(),
        )
        .await;
    assert!(res.is_err(), "CreateDir 权限拒绝时必须向上传播错误");
    assert_eq!(
        transport_denied.file_transfer_opens.load(Ordering::SeqCst),
        0,
        "CreateDir 失败时严禁继续上传文件导致静默覆盖"
    );
    let items = mgr_denied.list_progress_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].task.state, TransferState::Failed);

    // 场景 2：CreateDir 返回已存在但 ListDir 失败（存在同名普通文件）-> 必须拦截，打开 0 条文件上传流。
    let mgr_collision = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_collision = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some("创建文件夹失败：File exists (os error 17)".to_owned()),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: Some("目标并非目录".to_owned()),
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res_collision = mgr_collision
        .upload_directory_recursive(
            Arc::clone(&transport_collision) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder.clone(),
            "/remote".to_owned(),
        )
        .await;
    assert!(res_collision.is_err(), "同名普通文件冲突时必须中止上传");
    assert_eq!(
        transport_collision
            .file_transfer_opens
            .load(Ordering::SeqCst),
        0
    );

    // 场景 3：CreateDir 返回已存在且 ListDir 确认为合法目录 -> 允许继续上传内部 2 个文件。
    let mgr_existing = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_existing = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some(
                "创建文件夹失败：当文件已存在时，无法创建该文件。 (os error 183)".to_owned(),
            ),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: None,
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res_existing = mgr_existing
        .upload_directory_recursive(
            Arc::clone(&transport_existing) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder,
            "/remote".to_owned(),
        )
        .await;
    assert!(res_existing.is_ok(), "远端目录已存在且可读时应继续上传");
    assert_eq!(
        transport_existing
            .file_transfer_opens
            .load(Ordering::SeqCst),
        2,
        "验证已存在目录后应为目录内 2 个文件各自发起上传"
    );
}

/// 模拟在握手阶段直接回发 `FileTransferFrame::Reject` 的 Plane 3 传输流，用于验证预注册任务绝不滞留 `Queued`。
struct MockRejectTransferStream {
    reject_reason: String,
    response: Mutex<Option<BulkFrame>>,
}

#[async_trait::async_trait]
impl BulkStream for MockRejectTransferStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let reply = match frame {
            BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest { transfer_id, .. })
            | BulkFrame::FileTransfer(FileTransferFrame::Offer { transfer_id, .. }) => {
                Some(BulkFrame::FileTransfer(FileTransferFrame::Reject {
                    transfer_id: *transfer_id,
                    reason: self.reject_reason.clone(),
                }))
            }
            _ => None,
        };
        *self.response.lock().unwrap_or_else(|p| p.into_inner()) = reply;
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self
            .response
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take())
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟远端拒绝握手（`Reject`）的轻量级 `PeerTransport`。
struct MockRejectTransferTransport {
    endpoint_id: EndpointIdentity,
    reject_reason: String,
}

#[async_trait::async_trait]
impl PeerTransport for MockRejectTransferTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint_id.clone()
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            path_kind: TransportPathKind::DirectLan,
            rtt_ms: 1,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
        }
    }

    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        match kind {
            BulkChannelKind::FileTransfer => Ok(Box::new(MockRejectTransferStream {
                reject_reason: self.reject_reason.clone(),
                response: Mutex::new(None),
            })),
            BulkChannelKind::FileBrowser => {
                Err(AppError::Transport("not a remote directory".to_owned()))
            }
            _ => Err(AppError::Transport("unsupported".to_owned())),
        }
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 回归测试：握手前远端 `FileTransferFrame::Reject` 必须将预注册 `Queued` 任务明确转入 `Failed` 并写入错误原因，
/// 同时验证 `spawn_uploads_to_dir` 选择文件夹时返回准确入队数且 `has_active_transfers_for_device` 精确判定在途状态。
#[tokio::test]
async fn pre_handshake_reject_transitions_queued_task_to_failed_and_dir_upload_returns_count() {
    let tmp = TempDir::new().expect("temp dir");
    let ep = EndpointIdentity::parse("wave5_reject_peer_0123456789abcdef").expect("ep");
    let dev_id = DeviceId::new();
    let handle = tokio::runtime::Handle::current();

    // 1. 远端下载握手收到 Reject（在 `on_task_update` 触发前返回 Err）：预注册任务必须落入 Failed，绝不卡在 Queued。
    let mgr_dl = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_dl = Arc::new(MockRejectTransferTransport {
        endpoint_id: ep.clone(),
        reject_reason: "远端拒绝读取受保护文件".to_owned(),
    });
    let dl_items = mgr_dl.spawn_downloads_to_dir(
        &handle,
        Arc::clone(&transport_dl) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec!["/protected/secret.dat".to_owned()],
        tmp.path().join("dl_out").to_string_lossy().into_owned(),
    );
    assert_eq!(dl_items.len(), 1);
    assert_eq!(dl_items[0].task.state, TransferState::Queued);
    let dl_id = dl_items[0].task.id;

    let dl_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let task = mgr_dl
            .list_progress_items()
            .into_iter()
            .find(|item| item.task.id == dl_id)
            .expect("download task must remain tracked")
            .task;
        if task.state != TransferState::Queued {
            assert_eq!(
                task.state,
                TransferState::Failed,
                "握手前 Reject 必须使下载任务落入 Failed 而非卡在 Queued"
            );
            assert!(
                task.error_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("远端拒绝读取受保护文件")),
                "失败任务必须携带可读错误原因，实际：{:?}",
                task.error_message
            );
            break;
        }
        assert!(
            Instant::now() < dl_deadline,
            "预注册下载任务在 Reject 后永久滞留 Queued"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        !mgr_dl.has_active_transfers_for_device(dev_id),
        "任务进入 Failed 终态后，设备不应再被判定存在在途传输"
    );

    // 2. 远端上传握手收到 Reject：预注册上传任务必须同样落入 Failed 且携带错误信息。
    let upload_file = tmp.path().join("payload.bin");
    std::fs::write(&upload_file, b"wave5-upload-body").expect("write upload file");
    let mgr_ul = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_ul = Arc::new(MockRejectTransferTransport {
        endpoint_id: ep.clone(),
        reject_reason: "远端磁盘空间不足".to_owned(),
    });
    let ul_items = mgr_ul.spawn_uploads_to_dir(
        &handle,
        Arc::clone(&transport_ul) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec![upload_file.to_string_lossy().into_owned()],
        "/remote/inbox".to_owned(),
    );
    assert_eq!(ul_items.len(), 1);
    let ul_id = ul_items[0].task.id;

    let ul_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let task = mgr_ul
            .list_progress_items()
            .into_iter()
            .find(|item| item.task.id == ul_id)
            .expect("upload task must remain tracked")
            .task;
        if task.state != TransferState::Queued {
            assert_eq!(task.state, TransferState::Failed);
            assert!(
                task.error_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("远端磁盘空间不足")),
                "上传 Reject 失败原因缺失：{:?}",
                task.error_message
            );
            break;
        }
        assert!(
            Instant::now() < ul_deadline,
            "预注册上传任务在 Reject 后永久滞留 Queued"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 3. 选择本地目录发起 `spawn_uploads_to_dir` 时必须立即返回 1 条目录入队项（而非 0 项）。
    let folder = tmp.path().join("selected_folder");
    std::fs::create_dir_all(&folder).expect("mkdir folder");
    let mgr_dir = TransferManager::new(Arc::new(FileTransferService::new()));
    let dir_items = mgr_dir.spawn_uploads_to_dir(
        &handle,
        Arc::clone(&transport_ul) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec![folder.to_string_lossy().into_owned()],
        "/remote/inbox".to_owned(),
    );
    assert_eq!(
        dir_items.len(),
        1,
        "选择 1 个文件夹上传时必须返回 1 条初始入队记录，避免界面提示“已加入 0 项上传任务”"
    );
    assert_eq!(dir_items[0].task.file_name, "selected_folder");
}

/// 回归测试：`LiveViewerSession::clear_generation_caches` 清空跨代次显示器模式缓存与未消费控制回执队列。
#[tokio::test]
async fn viewer_session_clear_generation_caches_drops_stale_modes_and_acks() {
    let tmp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback"),
    );
    let target_ep = EndpointIdentity::parse("wave5_reconnect_peer_0123456789abcdef").expect("ep");
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(target_ep),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: b"123456".to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "wave5-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reconnect-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: endpoint.clone() as Arc<dyn TransportEndpoint>,
        request: req,
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: tmp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create session");

    session.update_display_modes(
        0,
        vec![DisplayModeDescriptor {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
        }],
    );
    session.push_system_control_ack(SystemControlAck {
        action: nndesk_application::SystemControlKind::DisplayScale,
        accepted: true,
        detail: Some("stale".to_owned()),
    });
    assert!(!session.available_display_modes(0).is_empty());
    assert!(session.has_pending_system_control_acks());

    session.clear_generation_caches();
    assert!(session.available_display_modes(0).is_empty());
    assert!(!session.has_pending_system_control_acks());

    let _ = endpoint
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
}
