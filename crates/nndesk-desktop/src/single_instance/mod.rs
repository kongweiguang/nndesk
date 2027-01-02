//! 桌面端跨平台单实例保护与已有窗口唤醒模块（`SingleInstanceGuard`）：
//! - 以规范化数据目录 `DataDirLayout::root()` 的 `blake3` 摘要作为实例作用域键：同一用户同一配置目录严格单实例，
//!   不同用户或显式设置 `NNDESK_CONFIG_ROOT` 的隔离验收/E2E 实例互不干扰；
//! - 借助 `single_instance_lock` 持有操作系统内核自动回收排他锁（Windows `Local\` 互斥体 / Unix `flock`），防僵尸锁；
//! - 主实例绑定 `127.0.0.1:0` 并以 128-bit 随机令牌原子落盘 `.ipc` 端点；次实例先校验并交接前台激活权，再唤醒已有主控制台；
//! - 内部用显式 `WakeupLifecycle` 状态机（`Starting` -> `Ready` -> `ShuttingDown`）单锁保护，彻底消除启动/退出竞态及 Winsock TCP RST。
//!
//! @author kongweiguang

mod ipc;
#[path = "../single_instance_lock.rs"]
mod lock;

use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;

use crate::{LaunchMode, runtime::WindowCommand};
use ipc::{
    IPC_FILE_NAME, IpcEndpointRecord, WakeupAttempt, generate_ipc_token, read_ipc_record,
    run_wakeup_listener, try_contact_existing_instance, write_ipc_record_atomically,
};
use lock::{OsInstanceLock, try_acquire_os_lock};

/// 默认等待已有实例响应或完成退出的最大宽限（略大于 `SHUTDOWN_BUDGET` 的 6 秒）。
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(7);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const SHUTDOWN_RETRY_INTERVAL: Duration = Duration::from_millis(80);

/// 单实例探测与接管结果。
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    /// 当前进程赢得单实例锁，成为唯一主实例；需在整个进程生命周期内持有此守卫。
    Primary(SingleInstanceGuard),
    /// 已有主实例在运行并已成功收到前置窗口唤醒请求，当前重复进程应立即安静退出。
    ActivatedExisting { primary_pid: u32 },
    /// 已有主实例在运行且静默启动模式仅完成 `PING` 探活（未请求前置窗口），当前重复进程应立即安静退出。
    AlreadyRunningSilent { primary_pid: u32 },
    /// 已有主实例持有锁，但在有界宽限内既未响应唤醒也未释放锁；调用方应记录告警并退出，避免双实例破坏数据。
    AlreadyRunningUnreachable,
}

/// 可跨线程克隆的单实例退出前信号句柄，供 GPUI 事件循环在执行 `cx.quit()` 前抢先标记 `ShuttingDown`。
#[derive(Clone, Debug)]
pub struct SingleInstanceShutdownHandle(Arc<ListenerSharedState>);

impl SingleInstanceShutdownHandle {
    /// 立即将单实例 IPC 状态机切换至 `ShuttingDown`，确保自重启新进程自动等待旧实例退出而绝不误判“已唤醒”。
    pub fn begin_shutdown(&self) {
        let mut guard = self
            .0
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = WakeupLifecycle::ShuttingDown;
    }
}

/// 主实例生命周期 RAII 守卫：持有内核级单实例锁与本机唤醒监听线程。
#[derive(Debug)]
pub struct SingleInstanceGuard {
    ipc_path: PathBuf,
    listen_addr: SocketAddr,
    token: String,
    state: Arc<ListenerSharedState>,
    listener_thread: Option<JoinHandle<()>>,
    // 必须位于结构体最末位（晚于监听线程与 `.ipc` 清理释放），确保退出交接无竞态。
    _os_lock: OsInstanceLock,
}

#[derive(Debug)]
pub(super) struct ListenerSharedState {
    pub(super) stop: AtomicBool,
    pub(super) lifecycle: Mutex<WakeupLifecycle>,
}

/// 唤醒投递的显式单向状态机：由同一把互斥锁保护，杜绝退出瞬间误把唤醒缓冲当成“启动中”。
#[derive(Debug)]
pub(super) enum WakeupLifecycle {
    Starting { pending_focus: bool },
    Ready(Sender<WindowCommand>),
    ShuttingDown,
}

impl SingleInstanceGuard {
    /// 以默认超时与交互式模式尝试获取指定数据目录的单实例锁；若已有实例运行则自动唤醒其主控制台窗口。
    pub fn acquire_or_activate(data_root: &Path) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(
            data_root,
            DEFAULT_ACQUIRE_TIMEOUT,
            LaunchMode::Interactive,
        )
    }

    /// 以默认超时与显式启动模式尝试获取单实例锁（静默模式仅发 `PING` 探活，绝不唤醒已有主窗口）。
    pub fn acquire_or_activate_with_mode(
        data_root: &Path,
        launch_mode: LaunchMode,
    ) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(
            data_root,
            DEFAULT_ACQUIRE_TIMEOUT,
            launch_mode,
        )
    }

    /// 以显式超时与交互式模式尝试获取指定数据目录的单实例锁（供既有调用方与确定性集成测试复用）。
    pub fn acquire_or_activate_with_timeout(
        data_root: &Path,
        timeout: Duration,
    ) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(data_root, timeout, LaunchMode::Interactive)
    }

    /// 以显式超时与启动模式尝试获取单实例锁；当已有实例处于 `ShuttingDown` 时两类模式均等待其退出后接管。
    pub fn acquire_or_activate_with_timeout_and_mode(
        data_root: &Path,
        timeout: Duration,
        launch_mode: LaunchMode,
    ) -> io::Result<SingleInstanceOutcome> {
        fs::create_dir_all(data_root)?;
        let scope_key = instance_scope_key(data_root);
        let ipc_path = data_root.join(IPC_FILE_NAME);
        let deadline = Instant::now() + timeout;

        loop {
            if let Some(os_lock) = try_acquire_os_lock(data_root, &scope_key)? {
                return Self::start_as_primary(os_lock, ipc_path)
                    .map(SingleInstanceOutcome::Primary);
            }

            match try_contact_existing_instance(&ipc_path, launch_mode) {
                WakeupAttempt::Activated { primary_pid } => {
                    return Ok(SingleInstanceOutcome::ActivatedExisting { primary_pid });
                }
                WakeupAttempt::SilentExisting { primary_pid } => {
                    return Ok(SingleInstanceOutcome::AlreadyRunningSilent { primary_pid });
                }
                WakeupAttempt::PrimaryShuttingDown => {
                    if Instant::now() >= deadline {
                        return Ok(SingleInstanceOutcome::AlreadyRunningUnreachable);
                    }
                    thread::sleep(SHUTDOWN_RETRY_INTERVAL);
                }
                WakeupAttempt::Unavailable => {
                    if Instant::now() >= deadline {
                        return Ok(SingleInstanceOutcome::AlreadyRunningUnreachable);
                    }
                    thread::sleep(RETRY_INTERVAL);
                }
            }
        }
    }

    /// 绑定 GPUI 窗口命令通道，并立即回放启动阶段尚未就绪时缓冲的早期唤醒请求。
    pub fn attach_window_command_sender(&self, sender: Sender<WindowCommand>) {
        let should_focus = {
            let mut guard = self
                .state
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                WakeupLifecycle::Starting { pending_focus } => {
                    let pending = *pending_focus;
                    *guard = WakeupLifecycle::Ready(sender.clone());
                    pending
                }
                WakeupLifecycle::Ready(_) => {
                    *guard = WakeupLifecycle::Ready(sender.clone());
                    false
                }
                WakeupLifecycle::ShuttingDown => false,
            }
        };
        if should_focus {
            let _ = sender.send(WindowCommand::FocusConsoleWindow);
        }
    }

    /// 标记主实例已离开事件循环并进入优雅回收阶段：此后收到合法令牌探测时回复 `SHUTTING_DOWN`，
    /// 让刚点击重启的新进程自动等待旧实例彻底收尾后无缝接管，而非误判已激活并消失。
    pub fn begin_shutdown(&self) {
        self.shutdown_handle().begin_shutdown();
    }

    /// 获取可传入窗口事件循环的轻量退出前信号句柄。
    pub fn shutdown_handle(&self) -> SingleInstanceShutdownHandle {
        SingleInstanceShutdownHandle(Arc::clone(&self.state))
    }

    /// 返回当前主实例本机唤醒监听端口（供诊断日志与集成测试校验）。
    pub fn listen_port(&self) -> u16 {
        self.listen_addr.port()
    }

    /// 作为唯一主实例启动本机回环唤醒监听并原子落盘 `.ipc` 端点记录。
    fn start_as_primary(os_lock: OsInstanceLock, ipc_path: PathBuf) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        let listen_addr = listener.local_addr()?;
        let token = generate_ipc_token()?;
        let record = IpcEndpointRecord {
            pid: std::process::id(),
            port: listen_addr.port(),
            token: token.clone(),
        };
        write_ipc_record_atomically(&ipc_path, &record)?;

        let state = Arc::new(ListenerSharedState {
            stop: AtomicBool::new(false),
            lifecycle: Mutex::new(WakeupLifecycle::Starting {
                pending_focus: false,
            }),
        });
        let thread_state = Arc::clone(&state);
        let expected_token = token.clone();
        let listener_thread = thread::Builder::new()
            .name("nndesk-single-instance".to_owned())
            .spawn(move || {
                run_wakeup_listener(listener, expected_token, thread_state);
            })?;

        Ok(Self {
            ipc_path,
            listen_addr,
            token,
            state,
            listener_thread: Some(listener_thread),
            _os_lock: os_lock,
        })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.state.stop.store(true, Ordering::SeqCst);

        // 发起一次极短本地自连以立即唤醒阻塞中的 `TcpListener::accept()`，零轮询延迟回收线程。
        let _ = TcpStream::connect_timeout(&self.listen_addr, Duration::from_millis(120));
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }

        // 仅当 `.ipc` 文件仍属于当前实例令牌时才清理，绝不误删继任实例刚写入的端点。
        if let Some(current) = read_ipc_record(&self.ipc_path)
            && current.token == self.token
        {
            let _ = fs::remove_file(&self.ipc_path);
        }
    }
}

/// 计算数据目录对应的规范化单实例作用域摘要（16 位小写十六进制 `blake3` 前缀）。
///
/// 设计约束：
/// - 若目录已存在则先 `canonicalize` 解析符号链接与相对段，并剥离 Windows `\\?\` 扩展前缀；
/// - Windows 路径大小写不敏感且分隔符可能混用，统一小写并规范分隔符，避免同目录算出两个不同锁名。
pub fn instance_scope_key(data_root: &Path) -> String {
    let canonical = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());
    let mut normalized = canonical.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        if let Some(stripped) = normalized.strip_prefix(r"\\?\UNC\") {
            normalized = format!(r"\\{stripped}");
        } else if let Some(stripped) = normalized.strip_prefix(r"\\?\") {
            normalized = stripped.to_owned();
        }
        normalized = normalized.replace('/', "\\").to_ascii_lowercase();
        while normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.pop();
        }
    }
    #[cfg(not(windows))]
    {
        while normalized.len() > 1 && normalized.ends_with('/') {
            normalized.pop();
        }
    }

    let hash = blake3::hash(normalized.as_bytes()).to_hex();
    hash[..16].to_owned()
}
