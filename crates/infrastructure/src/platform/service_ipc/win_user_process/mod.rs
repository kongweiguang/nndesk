//! Windows 交互式登录用户进程启动器（独立于 SYSTEM 服务身份）。
//!
//! 设计原因：
//! - Session 0 `LocalSystem` 服务进程若直接 `Command::spawn` / `ShellExecuteW`，DBX、WebView2、Electron
//!   与 Explorer 集成应用会继承 `SYSTEM` 令牌及 `systemprofile` 环境；
//! - 错误模型、安全策略、命令行解析与 Win32 实现已拆分为 `error.rs`、`policy.rs`、`command_line.rs` 与 `win_impl/`。
//!
//! @author kongweiguang

mod command_line;
mod error;
mod policy;
#[cfg(windows)]
mod win_impl;

pub use command_line::{
    build_shell_activation_command_line, parse_windows_command_line_args,
    split_windows_command_line,
};
pub use error::{UserLaunchError, UserLaunchErrorKind};
pub use policy::{
    InteractiveTokenChoice, UserElevationType, UserEnvironmentSnapshot,
    choose_interactive_user_token, ensure_session_unlocked_for_launch,
    expand_windows_environment_template, is_interactive_user_sid, is_system_or_profile_dir,
    resolve_user_working_directory, validate_user_environment,
};

use std::path::Path;

#[cfg(all(feature = "desktop", windows))]
use crate::platform::win_session::query_session_lock_state;

/// 已启动交互用户进程的 RAII 句柄集合；未显式 `into_raw_handles` 时析构自动关闭内核句柄。
pub struct LaunchedUserProcess {
    pid: u32,
    #[cfg(windows)]
    process: OwnedRawHandle,
    #[cfg(windows)]
    thread: OwnedRawHandle,
}

impl LaunchedUserProcess {
    /// 返回新进程 PID。
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// 显式转交底层进程/线程原始句柄所有权（供终端 Helper 等需要长期托管进程句柄的调用方使用）。
    #[cfg(windows)]
    pub fn into_raw_handles(self) -> (u32, *mut core::ffi::c_void, *mut core::ffi::c_void) {
        let pid = self.pid;
        let process = self.process.into_raw();
        let thread = self.thread.into_raw();
        (pid, process, thread)
    }
}

/// 请求启动一个交互式用户进程。
pub struct InteractiveUserProcessRequest<'a> {
    /// 目标可执行文件绝对路径（或壳层激活目标）。
    pub executable: &'a Path,
    /// 命令行参数（已由调用方完成 `.lnk` 参数拆分与环境变量展开）。
    pub args: &'a [String],
    /// 首选工作目录（快捷方式工作目录等，必须非系统服务目录）。
    pub working_dir: Option<&'a Path>,
    /// 期望启动的 Windows 会话 ID；`None` 时服务分支使用当前活动控制台会话。
    pub session_id: Option<u32>,
    /// 可选预期用户 SID（终端 Helper 等严格身份校验调用方传入）。
    pub expected_user_sid: Option<&'a str>,
    /// 是否以 `CREATE_NO_WINDOW` 派生无窗口后台进程。
    pub create_no_window: bool,
    /// 是否创建独立进程组，确保远端应用生命周期与宿主解耦。
    pub new_process_group: bool,
}

/// 已解析并固定下来的交互用户执行上下文（持有主令牌与用户环境块）。
pub struct InteractiveUserContext {
    #[cfg(windows)]
    primary_token: OwnedRawHandle,
    user_sid: String,
    session_id: u32,
    environment: UserEnvironmentSnapshot,
    #[cfg(windows)]
    environment_block: OwnedEnvironmentBlock,
}

impl InteractiveUserContext {
    /// 解析当前执行环境下的真实交互式登录用户上下文（自动区分 SYSTEM 服务与普通桌面用户）。
    pub fn resolve(
        session_id: Option<u32>,
        expected_user_sid: Option<&str>,
    ) -> Result<Self, UserLaunchError> {
        #[cfg(windows)]
        {
            win_impl::resolve_context(session_id, expected_user_sid)
        }
        #[cfg(not(windows))]
        {
            let _ = (session_id, expected_user_sid);
            Err(UserLaunchError::new(
                UserLaunchErrorKind::NoInteractiveUser,
                "当前平台非 Windows，不支持交互式 Windows 用户上下文解析",
            ))
        }
    }

    /// 返回已验证的用户 SID 字符串。
    pub fn user_sid(&self) -> &str {
        &self.user_sid
    }

    /// 返回绑定的 Windows 交互会话 ID。
    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    /// 返回用户环境变量快照（用于 `.lnk` 参数与目标路径的 `%VAR%` 展开）。
    pub fn environment(&self) -> &UserEnvironmentSnapshot {
        &self.environment
    }

    /// 以已解析的用户令牌、环境块和合法工作目录启动新进程。
    pub fn launch(
        &self,
        executable: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        create_no_window: bool,
        new_process_group: bool,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        #[cfg(windows)]
        {
            win_impl::launch_with_context(
                self,
                executable,
                args,
                working_dir,
                create_no_window,
                new_process_group,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (
                executable,
                args,
                working_dir,
                create_no_window,
                new_process_group,
            );
            Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                "当前平台非 Windows，不支持 CreateProcessAsUserW",
            ))
        }
    }

    /// 通过 `cmd.exe /d /s /c start` 在用户令牌与环境上下文中执行壳层激活（替代 SYSTEM 下直接 `ShellExecuteW`）。
    ///
    /// 设计约束：
    /// - `/c` 尾部按命令解释器语义直接拼接，绝不再经 CRT 转义，否则带空格的目录或 `.lnk` 会收到非法路径；
    /// - 壳层激活就是一个中转控制台，固定 `CREATE_NO_WINDOW` + 独立进程组，既不闪现黑窗也不与宿主生命周期耦合。
    pub fn launch_shell_activation(
        &self,
        target: &str,
        args: &[String],
        working_dir: Option<&Path>,
    ) -> Result<LaunchedUserProcess, UserLaunchError> {
        let trimmed = target.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                "壳层激活目标不能为空或包含 NUL 字符",
            ));
        }
        let resolved_dir =
            resolve_user_working_directory(working_dir, Path::new(trimmed), &self.environment)?;
        let comspec = self
            .environment
            .get("ComSpec")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(r"C:\Windows\System32\cmd.exe");
        let command_line =
            build_shell_activation_command_line(comspec, trimmed, args, Some(&resolved_dir))?;
        #[cfg(windows)]
        {
            win_impl::launch_command_line_with_context(
                self,
                Path::new(comspec),
                &command_line,
                Some(&resolved_dir),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (&command_line, resolved_dir);
            Err(UserLaunchError::new(
                UserLaunchErrorKind::ProcessCreationFailed,
                "当前平台非 Windows，不支持 cmd.exe 壳层激活",
            ))
        }
    }
}

/// 一步完成交互用户上下文解析与进程创建。
pub fn launch_process_as_interactive_user(
    request: &InteractiveUserProcessRequest<'_>,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    let context = InteractiveUserContext::resolve(request.session_id, request.expected_user_sid)?;
    context.launch(
        request.executable,
        request.args,
        request.working_dir,
        request.create_no_window,
        request.new_process_group,
    )
}

/// 在调用方已持有并完成严格 SID 校验的登录用户主令牌上，使用真实用户环境块与合法工作目录派生进程。
///
/// 供 `--terminal-helper` 等已有令牌安全校验链路复用，避免在服务环境中传入 `null` 环境与工作目录。
#[cfg(windows)]
pub fn spawn_process_with_primary_token(
    primary_token_raw: *mut core::ffi::c_void,
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    create_no_window: bool,
    new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    if primary_token_raw.is_null() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            "传入的主令牌句柄为空",
        ));
    }
    let token = windows::Win32::Foundation::HANDLE(primary_token_raw);
    win_impl::launch_with_primary_token(
        token,
        executable,
        win_impl::CommandLineSource::Args(args),
        working_dir,
        create_no_window,
        new_process_group,
    )
}

/// 非 Windows 平台不提供 Windows 主令牌派生。
#[cfg(not(windows))]
pub fn spawn_process_with_primary_token(
    _primary_token_raw: *mut core::ffi::c_void,
    _executable: &Path,
    _args: &[String],
    _working_dir: Option<&Path>,
    _create_no_window: bool,
    _new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    Err(UserLaunchError::new(
        UserLaunchErrorKind::ProcessCreationFailed,
        "当前平台非 Windows，不支持 Windows 主令牌进程派生",
    ))
}

/// 供 `win_session` 读取令牌 SID 字符串共享实现。
#[cfg(windows)]
pub(crate) fn token_user_sid_string_raw(raw_token: *mut core::ffi::c_void) -> Option<String> {
    if raw_token.is_null() {
        return None;
    }
    win_impl::token_sid_string(windows::Win32::Foundation::HANDLE(raw_token))
}

#[cfg(windows)]
#[derive(Debug)]
pub(super) struct OwnedRawHandle(pub(super) windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl OwnedRawHandle {
    pub(super) fn into_raw(self) -> *mut core::ffi::c_void {
        let raw = self.0.0;
        std::mem::forget(self);
        raw
    }

    pub(super) fn raw(&self) -> windows::Win32::Foundation::HANDLE {
        self.0
    }
}

#[cfg(windows)]
impl Drop for OwnedRawHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由本守卫独占持有，析构只关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
pub(super) struct OwnedEnvironmentBlock(pub(super) *mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for OwnedEnvironmentBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 环境块由 `CreateEnvironmentBlock` 分配，仅由本守卫调用 `DestroyEnvironmentBlock` 释放一次。
            let _ = unsafe { windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0) };
        }
    }
}
