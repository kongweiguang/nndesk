//! Windows Session 0 跨会话交互式 Worker 派生与 `CommandLineToArgvW` 命令行构造子模块。
//!
//! 关键约束：
//! - 统一以绑定目标会话且开启 `TokenUIAccess = 1` 的服务主令牌派生 Worker，以跨越 UIPI 边界；
//! - 所有进程/线程/令牌句柄均通过 `OwnedWinHandle` 自动回收。
//!
//! @author kongweiguang

use std::{path::Path, time::Duration};

use crate::error::InfraError;

#[cfg(windows)]
use super::{OwnedWinHandle, WINDOWS_DEFAULT_DESKTOP, to_wide_null};
use super::{ManagedWorkerProcess, WINDOWS_WINLOGON_DESKTOP};

/// 跨会话派生的真实 Windows 子进程句柄，退出作用域时自动 `CloseHandle` 绝不泄漏内核句柄。
pub struct SpawnedWorkerHandle {
    pid: u32,
    session_id: u32,
    desktop: String,
    #[cfg(windows)]
    process_handle: OwnedWinHandle,
}

impl ManagedWorkerProcess for SpawnedWorkerHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn session_id(&self) -> u32 {
        self.session_id
    }

    fn desktop(&self) -> &str {
        &self.desktop
    }

    #[cfg(windows)]
    fn is_alive(&self) -> bool {
        use windows::Win32::{Foundation::STILL_ACTIVE, System::Threading::GetExitCodeProcess};

        let mut exit_code = 0u32;
        // SAFETY: `process_handle` 由 `CreateProcessAsUserW` 返回且尚未关闭。
        let ok = unsafe { GetExitCodeProcess(self.process_handle.0, &mut exit_code) };
        ok.is_ok() && exit_code == STILL_ACTIVE.0 as u32
    }

    #[cfg(not(windows))]
    fn is_alive(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn terminate(&mut self, deadline: Duration) -> Result<(), InfraError> {
        use windows::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{TerminateProcess, WaitForSingleObject},
        };

        if !self.is_alive() {
            return Ok(());
        }
        // SAFETY: 终止本服务派生的子 Worker 进程。
        unsafe { TerminateProcess(self.process_handle.0, 0) }.map_err(|err| {
            InfraError::InvalidInput {
                field: "worker_process",
                reason: format!("终止 Worker 进程（pid={}）失败：{err}", self.pid),
            }
        })?;
        let wait_ms = u32::try_from(deadline.as_millis())
            .unwrap_or(5_000)
            .min(10_000);
        // SAFETY: 在有界时间内等待内核进程对象进入已信号态。
        let wait = unsafe { WaitForSingleObject(self.process_handle.0, wait_ms) };
        if wait != WAIT_OBJECT_0 {
            tracing::warn!(pid = self.pid, "等待 Worker 进程退出超时");
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn terminate(&mut self, _deadline: Duration) -> Result<(), InfraError> {
        Ok(())
    }
}

/// 判断给定目标桌面是否为 Windows 安全桌面（`winsta0\\winlogon`），需直接使用 SYSTEM 服务令牌跳过普通用户令牌。
pub fn should_use_system_token_for_desktop(desktop: &str) -> bool {
    desktop
        .trim()
        .eq_ignore_ascii_case(WINDOWS_WINLOGON_DESKTOP)
}

/// 在 Windows Session 0 服务上下文中统一使用 `LocalSystem` 服务令牌（绑定目标 `TokenSessionId` 并开启 `TokenUIAccess = 1`），
/// 配合 `DuplicateTokenEx` + `CreateProcessAsUserW` 拉起目标会话与桌面的交互式 Worker 进程：
/// - 彻底避免普通 `WTSQueryUserToken`（Medium IL）被管理员窗口、UAC 弹窗及 Windows 系统截屏覆盖层
///   （`ScreenClippingHost.exe` 等 `uiAccess=true` 高 Z-Band 窗口）通过 UIPI 拦截 `SendInput`；
/// - 远程持久化终端仍由独立 `--terminal-helper`（严格走 `WTSQueryUserToken` 非 `SYSTEM` 令牌）隔离，安全边界不变。
#[cfg(windows)]
pub fn spawn_worker_in_session(
    session_id: u32,
    exe_path: &Path,
    args: &[String],
    desktop: &str,
) -> Result<SpawnedWorkerHandle, InfraError> {
    use windows::Win32::{
        Foundation::HANDLE,
        Security::{
            DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS,
            TokenPrimary, TokenSessionId, TokenUIAccess,
        },
        System::Threading::{
            CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
            PROCESS_INFORMATION, STARTUPINFOW,
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    let cmd_line = build_worker_command_line(exe_path, args)?;
    let target_desktop = if desktop.trim().is_empty() {
        WINDOWS_DEFAULT_DESKTOP
    } else {
        desktop.trim()
    };

    // 1. 统一打开当前 LocalSystem 服务进程令牌：无论目标为 `winsta0\default` 还是 `winsta0\winlogon`，
    //    Worker 均需具备跨 UIPI 与系统截屏/提权窗口的输入注入及采集权限。
    let mut proc_token = HANDLE::default();
    // SAFETY: 获取当前 SYSTEM 服务进程令牌并交由 RAII 守卫释放。
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut proc_token) }.map_err(
        |err| InfraError::InvalidInput {
            field: "session_token",
            reason: format!("获取会话 {session_id} 所需服务令牌失败：{err}"),
        },
    )?;
    let base_token = OwnedWinHandle(proc_token);

    let mut primary_raw = HANDLE::default();
    // SAFETY: 复制为主令牌以便传入 `CreateProcessAsUserW`，交由 RAII 守卫管理。
    unsafe {
        DuplicateTokenEx(
            base_token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut primary_raw,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "primary_token",
        reason: format!("复制主令牌失败：{err}"),
    })?;
    let primary_token = OwnedWinHandle(primary_raw);

    // 2. 必须将 SYSTEM 主令牌强制绑定到目标控制台会话 ID；若失败绝不静默退回 Session 0 派生。
    let sid = session_id;
    // SAFETY: `sid` 为 4 字节 `u32`，与 `TokenSessionId` 要求的 `DWORD` 布局一致。
    unsafe {
        SetTokenInformation(
            primary_token.0,
            TokenSessionId,
            (&sid as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "token_session_id",
        reason: format!("将服务令牌绑定至目标会话 {session_id} 失败：{err}"),
    })?;

    // 3. 启用 `TokenUIAccess = 1`（需要 LocalSystem 的 `SE_TCB_NAME` 特权），确保对 Windows 10/11
    //    `ScreenClippingHost.exe` 等 `uiAccess=true` 系统截图/辅助覆盖层也能无障碍注入键鼠；
    //    非 SYSTEM 测试环境下若返回错误仅记录 warn 日志并放行，不阻断启动。
    let ui_access = 1u32;
    // SAFETY: `ui_access` 为 4 字节 `DWORD`，与 `TokenUIAccess` 布局一致。
    if let Err(err) = unsafe {
        SetTokenInformation(
            primary_token.0,
            TokenUIAccess,
            (&ui_access as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    } {
        tracing::warn!(
            session_id,
            desktop = target_desktop,
            "为 Worker 主令牌启用 TokenUIAccess 失败（对 uiAccess=true 的高权限窗口可能阻断 SendInput；非 SYSTEM 环境下可忽略）：{err}"
        );
    }

    let mut desktop_wide = to_wide_null(target_desktop);
    let mut cmd_wide = to_wide_null(&cmd_line);
    let startup_info = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: `desktop_wide` 与 `cmd_wide` 为可变 NUL 结尾 UTF-16 缓冲并在调用期间保持存活。
    unsafe {
        CreateProcessAsUserW(
            Some(primary_token.0),
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup_info,
            &mut proc_info,
        )
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "create_process_as_user",
        reason: format!("在会话 {session_id}（{target_desktop}）派生 Worker 进程失败：{err}"),
    })?;

    // 主线程句柄无需保留，立即通过 RAII 守卫关闭；仅保留进程句柄用于存活性检查与优雅终止。
    let _thread_guard = OwnedWinHandle(proc_info.hThread);
    Ok(SpawnedWorkerHandle {
        pid: proc_info.dwProcessId,
        session_id,
        desktop: target_desktop.to_owned(),
        process_handle: OwnedWinHandle(proc_info.hProcess),
    })
}

/// 非 Windows 平台对 Windows Session 0 跨会话派生返回明确未支持提示。
#[cfg(not(windows))]
pub fn spawn_worker_in_session(
    _session_id: u32,
    exe_path: &Path,
    args: &[String],
    _desktop: &str,
) -> Result<SpawnedWorkerHandle, InfraError> {
    let _ = build_worker_command_line(exe_path, args)?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，不支持 Session 0 CreateProcessAsUserW 派生",
    ))
}

/// 按 Win32 `CommandLineToArgvW` 标准规则引用单个命令行参数（成倍转义 `"` 前及结尾闭合 `"` 前的连续 `\`）。
pub fn quote_windows_command_arg(arg: &str, force_quote: bool) -> Result<String, InfraError> {
    if arg.contains('\0') {
        return Err(InfraError::invalid_input(
            "command_arg",
            "Windows 命令行参数不能包含 NUL 字节",
        ));
    }
    let needs_quotes = force_quote
        || arg.is_empty()
        || arg
            .chars()
            .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '"'));
    if !needs_quotes {
        return Ok(arg.to_owned());
    }

    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // `"` 前的每个反斜杠都须翻倍，再额外追加 1 个反斜杠转义双引号本身。
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(other);
                backslashes = 0;
            }
        }
    }
    // 闭合引号前的连续反斜杠必须翻倍，避免 `\"` 被解析成字面量引号破坏 argv 边界。
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

/// 构造遵循 `CommandLineToArgvW` 规则的 Worker 启动命令行，拒绝含 NUL 字节或空路径。
pub fn build_worker_command_line(exe_path: &Path, args: &[String]) -> Result<String, InfraError> {
    let exe = exe_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("exe_path", "Worker 可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "exe_path",
            "Worker 可执行文件路径不能为空",
        ));
    }
    let mut cmd = quote_windows_command_arg(exe, true)?;
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_command_arg(arg, false)?);
    }
    Ok(cmd)
}
