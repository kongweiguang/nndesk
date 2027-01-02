//! Windows 交互式用户进程创建（`CreateProcessAsUserW` / `CreateProcessW` / `CreateProcessWithTokenW`）。
//!
//! 设计约束：
//! - 锁屏态复核紧贴 `CreateProcessAsUserW`；
//! - 普通提升桌面进程遇到权限不足时仅对同一已校验受限主令牌尝试 `CreateProcessWithTokenW`。
//!
//! @author kongweiguang

use super::super::*;
use super::token::{
    current_process_session_id, current_process_token, token_elevation_type, token_session_id,
    token_sid_string,
};
use super::{
    CommandLineSource, ProcessCreateFlags, build_command_line, build_environment_block,
    capture_last_error, process_creation_flags, wide_null,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_PROCESS_LOGON_FLAGS,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW, CreateProcessWithTokenW,
        PROCESS_INFORMATION, STARTUPINFOW,
    },
};
use windows::core::{PCWSTR, PWSTR};

pub(in crate::platform::service_ipc::win_user_process) fn launch_with_primary_token(
    primary_token: HANDLE,
    executable: &Path,
    source: CommandLineSource<'_>,
    working_dir: Option<&Path>,
    create_no_window: bool,
    new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    // 锁屏/会话复核必须紧贴 `CreateProcessAsUserW`：快捷方式解析、参数展开与环境块构建期间
    // 用户可能已锁屏或切换会话，解析阶段的结论不能再当作创建阶段的授权依据。
    let token_session = token_session_id(primary_token).ok_or_else(|| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            "无法读取目标用户主令牌的会话 ID，拒绝创建进程",
        )
    })?;
    ensure_session_unlocked_for_launch(query_session_lock_state(token_session))?;
    let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
    let (environment_block, environment) = build_environment_block(primary_token)?;
    let resolved_dir = resolve_user_working_directory(working_dir, executable, &environment)?;
    let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
    let mut desktop_wide = wide_null(crate::platform::win_session::WINDOWS_DEFAULT_DESKTOP);

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.lpDesktop = PWSTR(desktop_wide.as_mut_ptr());
    let mut proc_info = PROCESS_INFORMATION::default();
    let mut flags = CREATE_UNICODE_ENVIRONMENT;
    if create_no_window {
        flags |= CREATE_NO_WINDOW;
    }
    if new_process_group {
        flags |= CREATE_NEW_PROCESS_GROUP;
    }
    // SAFETY: 所有宽字符串、环境块与 STARTUPINFOW 在调用期间保持有效；句柄不继承。
    let result = unsafe {
        CreateProcessAsUserW(
            Some(primary_token),
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            Some(environment_block.0),
            PCWSTR(dir_wide.as_mut_ptr()),
            &startup,
            &mut proc_info,
        )
    };
    if let Err(err) = result {
        let _ = err;
        let code = capture_last_error();
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::ProcessCreationFailed,
            format!(
                "CreateProcessAsUserW 启动 {} 失败（Win32 错误 {code}）",
                executable.display()
            ),
        ));
    }
    Ok(LaunchedUserProcess {
        pid: proc_info.dwProcessId,
        process: OwnedRawHandle(proc_info.hProcess),
        thread: OwnedRawHandle(proc_info.hThread),
    })
}

pub(in crate::platform::service_ipc::win_user_process) fn launch_with_context(
    context: &InteractiveUserContext,
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    create_no_window: bool,
    new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    launch_with_context_source(
        context,
        executable,
        CommandLineSource::Args(args),
        working_dir,
        create_no_window,
        new_process_group,
    )
}

/// 以已按 `cmd.exe` 语义构造好的原始命令行在用户上下文中启动进程（壳层激活专用）。
pub(in crate::platform::service_ipc::win_user_process) fn launch_command_line_with_context(
    context: &InteractiveUserContext,
    executable: &Path,
    command_line: &str,
    working_dir: Option<&Path>,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    launch_with_context_source(
        context,
        executable,
        CommandLineSource::RawTail(command_line),
        working_dir,
        true,
        true,
    )
}

fn launch_with_context_source(
    context: &InteractiveUserContext,
    executable: &Path,
    source: CommandLineSource<'_>,
    working_dir: Option<&Path>,
    create_no_window: bool,
    new_process_group: bool,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    // 若当前进程本身已是已验证的普通交互用户且令牌与上下文一致，可直接 `CreateProcessW`；
    // 否则（SYSTEM 服务上下文或降权受限令牌）统一走 `CreateProcessAsUserW`。
    let own_token = current_process_token()?;
    let own_sid = token_sid_string(own_token.raw());
    let own_elevation = token_elevation_type(own_token.raw());
    let own_session = token_session_id(own_token.raw()).or_else(current_process_session_id);
    let direct_own_user = own_sid
        .as_deref()
        .is_some_and(|sid| sid.eq_ignore_ascii_case(&context.user_sid))
        && own_session == Some(context.session_id)
        && !matches!(
            own_elevation,
            UserElevationType::Full | UserElevationType::Unknown
        );
    if direct_own_user {
        return launch_direct_process(
            executable,
            source,
            working_dir,
            &context.environment,
            &context.environment_block,
            ProcessCreateFlags {
                create_no_window,
                new_process_group,
            },
        );
    }
    let result = launch_with_primary_token(
        context.primary_token.raw(),
        executable,
        source,
        working_dir,
        create_no_window,
        new_process_group,
    );
    match result {
        Ok(process) => Ok(process),
        Err(err) => {
            // 普通提升桌面进程中 `CreateProcessAsUserW` 可能缺少 `SeAssignPrimaryTokenPrivilege`；
            // 对同一已校验受限主令牌尝试 `CreateProcessWithTokenW`，仍绝不以当前 SYSTEM/提升身份回退。
            if matches!(err.kind(), UserLaunchErrorKind::ProcessCreationFailed)
                && own_sid.as_deref().is_some_and(is_interactive_user_sid)
            {
                launch_with_token_fallback(
                    context.primary_token.raw(),
                    executable,
                    source,
                    working_dir,
                    &context.environment,
                    &context.environment_block,
                    ProcessCreateFlags {
                        create_no_window,
                        new_process_group,
                    },
                )
            } else {
                Err(err)
            }
        }
    }
}

fn launch_direct_process(
    executable: &Path,
    source: CommandLineSource<'_>,
    working_dir: Option<&Path>,
    environment: &UserEnvironmentSnapshot,
    environment_block: &OwnedEnvironmentBlock,
    flags_in: ProcessCreateFlags,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
    validate_user_environment(environment)?;
    let resolved_dir = resolve_user_working_directory(working_dir, executable, environment)?;
    let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut proc_info = PROCESS_INFORMATION::default();
    let flags = process_creation_flags(flags_in);
    // SAFETY: 所有宽字符串与环境块在调用期间有效，`CreateProcessW` 在本地普通用户上下文创建进程。
    let result = unsafe {
        CreateProcessW(
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            Some(environment_block.0),
            PCWSTR(dir_wide.as_mut_ptr()),
            &startup,
            &mut proc_info,
        )
    };
    if let Err(err) = result {
        let _ = err;
        let code = capture_last_error();
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::ProcessCreationFailed,
            format!(
                "CreateProcessW 启动 {} 失败（Win32 错误 {code}）",
                executable.display()
            ),
        ));
    }
    Ok(LaunchedUserProcess {
        pid: proc_info.dwProcessId,
        process: OwnedRawHandle(proc_info.hProcess),
        thread: OwnedRawHandle(proc_info.hThread),
    })
}

fn launch_with_token_fallback(
    primary_token: HANDLE,
    executable: &Path,
    source: CommandLineSource<'_>,
    working_dir: Option<&Path>,
    environment: &UserEnvironmentSnapshot,
    environment_block: &OwnedEnvironmentBlock,
    flags_in: ProcessCreateFlags,
) -> Result<LaunchedUserProcess, UserLaunchError> {
    let (exe_wide, mut cmd_wide) = build_command_line(executable, source)?;
    let resolved_dir = resolve_user_working_directory(working_dir, executable, environment)?;
    let mut dir_wide = wide_null(&resolved_dir.to_string_lossy());
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut proc_info = PROCESS_INFORMATION::default();
    let flags = process_creation_flags(flags_in);
    // SAFETY: 以受限用户主令牌通过 `CreateProcessWithTokenW` 启动，环境块与命令行在调用期间有效。
    let result = unsafe {
        CreateProcessWithTokenW(
            primary_token,
            CREATE_PROCESS_LOGON_FLAGS(0),
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            flags,
            Some(environment_block.0),
            PCWSTR(dir_wide.as_mut_ptr()),
            &startup,
            &mut proc_info,
        )
    };
    if let Err(err) = result {
        let _ = err;
        let code = capture_last_error();
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::ProcessCreationFailed,
            format!(
                "CreateProcessWithTokenW 启动 {} 失败（Win32 错误 {code}）",
                executable.display()
            ),
        ));
    }
    Ok(LaunchedUserProcess {
        pid: proc_info.dwProcessId,
        process: OwnedRawHandle(proc_info.hProcess),
        thread: OwnedRawHandle(proc_info.hThread),
    })
}
