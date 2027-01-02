//! Windows Session 0 交互式会话监控、UAC/锁屏安全桌面探测与 `CreateProcessAsUserW` Worker 派生。
//!
//! 关键安全机制：
//! - 桌面类型探测与线程桌面跟随拆离至 `desktop.rs`；
//! - 活跃物理控制台登录用户 Known Folder 与身份解析拆离至 `console_dirs.rs`；
//! - 跨会话 Worker 派生与 `CommandLineToArgvW` 命令行引用拆离至 `spawn.rs`。
//!
//! @author kongweiguang

mod console_dirs;
mod desktop;
mod spawn;

pub use console_dirs::{
    ActiveConsoleUserDirs, current_process_non_system_user_sid,
    resolve_active_console_user_identity, resolve_active_console_user_known_dirs,
};
pub use desktop::{detect_input_desktop, sync_current_thread_to_active_input_desktop};
pub use spawn::{
    SpawnedWorkerHandle, build_worker_command_line, quote_windows_command_arg,
    should_use_system_token_for_desktop, spawn_worker_in_session,
};

use std::{path::PathBuf, time::Duration};

use crate::error::InfraError;

/// Windows 交互式默认桌面名称（用于 `STARTUPINFOW::lpDesktop`）。
pub const WINDOWS_DEFAULT_DESKTOP: &str = "winsta0\\default";

/// Windows 安全桌面名称（UAC / 锁屏 / Winlogon）。
pub const WINDOWS_WINLOGON_DESKTOP: &str = "winsta0\\winlogon";

/// 当前输入桌面类型分类。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DesktopKind {
    /// 常规用户交互式桌面（`Default`）。
    InteractiveDefault,
    /// 安全桌面（`Winlogon`：锁屏界面、UAC 提权弹窗、Ctrl+Alt+Del）。
    SecureWinlogon,
    /// 屏幕保护桌面（`Screen-saver`）。
    ScreenSaver,
    /// 无活跃控制台会话或已断开。
    Disconnected,
    /// 未识别或跨会话无法直接查询桌面名称时的兜底分类。
    Unknown(String),
}

impl DesktopKind {
    /// 判断当前桌面是否处于需要提权/安全桌面感知的受保护状态。
    pub fn is_secure(&self) -> bool {
        matches!(self, Self::SecureWinlogon)
    }

    /// 根据 Win32 `GetUserObjectInformationW(UOI_NAME)` 返回的原始桌面名做标准化分类。
    pub fn from_desktop_name(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("default") {
            Self::InteractiveDefault
        } else if trimmed.eq_ignore_ascii_case("winlogon") {
            Self::SecureWinlogon
        } else if trimmed.eq_ignore_ascii_case("screen-saver") {
            Self::ScreenSaver
        } else if trimmed.is_empty() {
            Self::Disconnected
        } else {
            Self::Unknown(trimmed.to_owned())
        }
    }
}

/// 单次轮询采集到的控制台会话与桌面状态快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionSnapshot {
    pub active_console_session_id: Option<u32>,
    pub desktop: DesktopKind,
    pub session_locked: bool,
}

/// 受 Session 0 监管器托管的子 Worker 进程句柄抽象，便于测试注入模拟进程而不拉起真实子进程。
pub trait ManagedWorkerProcess: Send {
    /// 返回子进程 PID。
    fn pid(&self) -> u32;

    /// 返回该 Worker 绑定的目标 Windows 会话 ID。
    fn session_id(&self) -> u32;

    /// 返回该 Worker 启动时配置的桌面目标（典型为 `winsta0\\default`）。
    fn desktop(&self) -> &str;

    /// 查询子进程是否仍在运行。
    fn is_alive(&self) -> bool;

    /// 在有界时间内优雅或强制终止该子进程并回收句柄。
    fn terminate(&mut self, deadline: Duration) -> Result<(), InfraError>;
}

/// Session 0 监管器平台后端抽象：生产使用真实 Win32 WTS/Token/CreateProcessAsUserW，测试可注入确定性 Mock。
pub trait SessionSupervisorBackend: Send + Sync {
    /// 采集当前活跃控制台会话与安全桌面状态快照。
    fn query_session(&self) -> SessionSnapshot;

    /// 在指定 `session_id` 与目标桌面上派生一个新的交互式 `--worker` 进程。
    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError>;
}

/// 基于真实 Win32 WTS 与 `CreateProcessAsUserW` 的生产级 Session 0 监管后端。
#[derive(Clone, Debug)]
pub struct WindowsSessionSupervisorBackend {
    worker_exe: PathBuf,
    base_worker_args: Vec<String>,
}

impl WindowsSessionSupervisorBackend {
    /// 构造指定 Worker 可执行文件与基础参数的真实 Windows Session 0 后端。
    pub fn new(worker_exe: impl Into<PathBuf>, base_worker_args: Vec<String>) -> Self {
        Self {
            worker_exe: worker_exe.into(),
            base_worker_args,
        }
    }

    /// 针对指定会话和桌面拼装完整的 `--worker` 参数列表。
    pub fn build_worker_args(&self, session_id: u32, desktop: &str) -> Vec<String> {
        let mut args = vec![
            "--worker".to_owned(),
            "--session-id".to_owned(),
            session_id.to_string(),
            "--desktop".to_owned(),
            desktop.to_owned(),
        ];
        args.extend(self.base_worker_args.iter().cloned());
        args
    }
}

impl SessionSupervisorBackend for WindowsSessionSupervisorBackend {
    fn query_session(&self) -> SessionSnapshot {
        query_host_session_snapshot()
    }

    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError> {
        let args = self.build_worker_args(session_id, desktop);
        let handle = spawn_worker_in_session(session_id, &self.worker_exe, &args, desktop)?;
        Ok(Box::new(handle))
    }
}

/// 采集当前宿主控制台会话 ID、锁屏标记与输入桌面类型（完全只读，绝不改动会话状态）。
pub fn query_host_session_snapshot() -> SessionSnapshot {
    let active_console_session_id = active_console_session_id();
    let Some(session_id) = active_console_session_id else {
        return SessionSnapshot {
            active_console_session_id: None,
            desktop: DesktopKind::Disconnected,
            session_locked: false,
        };
    };
    let session_locked = is_session_locked(session_id);
    let detected = detect_input_desktop();
    let desktop = if session_locked && !matches!(detected, DesktopKind::SecureWinlogon) {
        DesktopKind::SecureWinlogon
    } else {
        detected
    };
    SessionSnapshot {
        active_console_session_id: Some(session_id),
        desktop,
        session_locked,
    }
}

/// 查询 Windows 当前活跃物理控制台会话 ID；无活跃会话时返回 `None`。
#[cfg(windows)]
pub fn active_console_session_id() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

    // SAFETY: `WTSGetActiveConsoleSessionId` 无参数、线程安全且无内存所有权转移。
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != u32::MAX).then_some(id)
}

/// 非 Windows 平台默认返回单一活跃控制台会话 `Some(0)`。
#[cfg(not(windows))]
pub fn active_console_session_id() -> Option<u32> {
    Some(0)
}

/// 显式 Windows 会话锁屏状态：WTS 查询失败或返回异常字段时必须是 `Unknown`，
/// 绝不静默视为已解锁；身份敏感的进程启动/附着/注入必须取得明确的 `Unlocked` 确认。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionLockState {
    Unlocked,
    Locked,
    Unknown,
}

/// Windows SDK `WtsApi32.h` 的会话锁屏标志：`WTS_SESSIONSTATE_LOCK = 0x00000000` 表示**已锁定**，
/// `WTS_SESSIONSTATE_UNLOCK = 0x00000001` 表示**已解锁**（两者语义与数值方向相反，极易写反）。
/// Windows 构建直接引用 `windows` crate 的 SDK 常量，非 Windows 构建使用同一镜像值保证纯逻辑可测。
#[cfg(windows)]
use windows::Win32::System::RemoteDesktop::{WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK};
#[cfg(not(windows))]
const WTS_SESSIONSTATE_LOCK: u32 = 0x0000_0000;
#[cfg(not(windows))]
const WTS_SESSIONSTATE_UNLOCK: u32 = 0x0000_0001;

/// 将 WTS `WTSSessionInfoEx` 的 Level 与 SessionFlags 纯函数归类为显式锁屏态。
/// 仅识别 `Level == 1` 且 `SessionFlags` 恰为 `WTS_SESSIONSTATE_LOCK`（锁定）或
/// `WTS_SESSIONSTATE_UNLOCK`（解锁），其余（含 `WTS_SESSIONSTATE_UNKNOWN`）一律 `Unknown`。
pub const fn parse_session_lock_state(level: u32, session_flags: i32) -> SessionLockState {
    if level != 1 {
        return SessionLockState::Unknown;
    }
    match session_flags as u32 {
        WTS_SESSIONSTATE_LOCK => SessionLockState::Locked,
        WTS_SESSIONSTATE_UNLOCK => SessionLockState::Unlocked,
        _ => SessionLockState::Unknown,
    }
}

/// 查询指定 Windows 会话当前锁屏状态（WTS 查询失败返回 `SessionLockState::Unknown`）。
#[cfg(windows)]
pub fn query_session_lock_state(session_id: u32) -> SessionLockState {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    };
    use windows::core::PWSTR;

    let mut buffer = PWSTR::null();
    let mut bytes_returned = 0u32;
    // SAFETY: 传入有效输出指针并在成功后保证调用 `WTSFreeMemory` 释放由 WTS 分配的缓冲区。
    let ok = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            session_id,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes_returned,
        )
    };
    if ok.is_err() || buffer.is_null() {
        return SessionLockState::Unknown;
    }
    let state = if usize::try_from(bytes_returned).unwrap_or(0) >= std::mem::size_of::<WTSINFOEXW>()
    {
        // SAFETY: `bytes_returned` 已验证不小于 `WTSINFOEXW` 大小且 `buffer` 非空。
        let info = unsafe { &*(buffer.0 as *const WTSINFOEXW) };
        let level = info.Level;
        if level == 1 {
            // SAFETY: `Level == 1` 时 `Data.WTSInfoExLevel1` 联合体分支有效。
            let flags = unsafe { info.Data.WTSInfoExLevel1.SessionFlags };
            parse_session_lock_state(level, flags)
        } else {
            SessionLockState::Unknown
        }
    } else {
        SessionLockState::Unknown
    };
    // SAFETY: `buffer` 由 `WTSQuerySessionInformationW` 分配且仅释放一次。
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    state
}

/// 非 Windows 平台无 Windows WTS 锁屏态语义，返回 `Unknown` 避免误判为已解锁。
#[cfg(not(windows))]
pub fn query_session_lock_state(_session_id: u32) -> SessionLockState {
    SessionLockState::Unknown
}

/// 查询指定 Windows 会话当前是否处于锁屏状态（`WTS_SESSIONSTATE_LOCK`）；
/// 向后兼容布尔接口：仅明确 `Locked` 返回 `true`，`Unknown` 不再被当作已解锁的授权依据。
#[cfg(windows)]
pub fn is_session_locked(session_id: u32) -> bool {
    query_session_lock_state(session_id) == SessionLockState::Locked
}

/// 非 Windows 平台无法查询 Windows WTS 锁屏态，返回 `false`。
#[cfg(not(windows))]
pub fn is_session_locked(_session_id: u32) -> bool {
    false
}

#[cfg(windows)]
pub(super) struct OwnedWinHandle(pub(super) windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 内核进程/令牌句柄可跨线程传递并安全关闭，所有权唯一。
unsafe impl Send for OwnedWinHandle {}

#[cfg(windows)]
impl Drop for OwnedWinHandle {
    /// 离开作用域时关闭 Win32 内核句柄，防止句柄泄漏。
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄有效且由本守卫独占释放一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
pub(super) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
