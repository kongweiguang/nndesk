//! Windows 交互式用户进程启动原生 Win32 实现（令牌与环境块/进程创建拆分为子模块）。
//!
//! @author kongweiguang

mod launch;
mod token;

pub(super) use launch::{
    launch_command_line_with_context, launch_with_context, launch_with_primary_token,
};
pub(super) use token::{resolve_context, token_sid_string};

use super::*;
use core::ffi::c_void;
use windows::Win32::{
    Foundation::{GetLastError, HANDLE},
    System::{
        Environment::CreateEnvironmentBlock,
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
            PROCESS_CREATION_FLAGS,
        },
    },
};

/// 立即读取线程最后 Win32 错误码，避免后续格式化或清理覆盖真实原因。
pub(super) fn capture_last_error() -> u32 {
    // SAFETY: 只在 Win32 API 返回失败后立即调用，无其他 Win32 调用插入。
    unsafe { GetLastError().0 }
}

#[derive(Clone, Copy)]
pub(super) struct ProcessCreateFlags {
    pub(super) create_no_window: bool,
    pub(super) new_process_group: bool,
}

/// 命令行来源：普通启动按 CRT 规则转义；壳层激活插入已按 `cmd.exe` 语义构造的原始尾部。
///
/// 设计原因：`cmd.exe` 的 `/c` 尾部由命令解释器自己的规则解析，绝不能二次经过
/// `CommandLineToArgvW` 转义，因此两条路径必须在命令行构造阶段就分开。
#[derive(Clone, Copy)]
pub(super) enum CommandLineSource<'a> {
    /// 可执行文件 + 参数列表。
    Args(&'a [String]),
    /// 已构造完成的原始参数尾部（例如 `cmd.exe` 的 `/d /s /c "..."`）。
    RawTail(&'a str),
}

pub(super) fn process_creation_flags(flags: ProcessCreateFlags) -> PROCESS_CREATION_FLAGS {
    let mut raw = CREATE_UNICODE_ENVIRONMENT;
    if flags.create_no_window {
        raw |= CREATE_NO_WINDOW;
    }
    if flags.new_process_group {
        raw |= CREATE_NEW_PROCESS_GROUP;
    }
    raw
}

pub(super) fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(super) fn build_environment_block(
    token: HANDLE,
) -> Result<(OwnedEnvironmentBlock, UserEnvironmentSnapshot), UserLaunchError> {
    let mut raw: *mut c_void = core::ptr::null_mut();
    // SAFETY: 由用户令牌创建独立环境块，成功后由 `OwnedEnvironmentBlock` 析构释放。
    unsafe { CreateEnvironmentBlock(&mut raw, Some(token), false) }.map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            format!("创建登录用户环境块失败：{err}"),
        )
    })?;
    if raw.is_null() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            "CreateEnvironmentBlock 返回空环境块",
        ));
    }
    let block = OwnedEnvironmentBlock(raw);
    let snapshot = parse_environment_block_from_ptr(raw)?;
    validate_user_environment(&snapshot)?;
    Ok((block, snapshot))
}

/// 从环境块指针解析字面量快照，寻找双 NUL 结束标记前读取上限防止越界。
fn parse_environment_block_from_ptr(
    raw: *const c_void,
) -> Result<UserEnvironmentSnapshot, UserLaunchError> {
    let mut units = Vec::new();
    let ptr = raw as *const u16;
    const MAX_UNITS: usize = 512 * 1024;
    loop {
        if units.len() >= MAX_UNITS {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "用户环境块长度异常（超过安全上限）",
            ));
        }
        // SAFETY: 环境块由 `CreateEnvironmentBlock` 返回，调用方保证指针有效直到本函数返回。
        let unit = unsafe { *ptr.add(units.len()) };
        units.push(unit);
        if unit == 0 && units.len() >= 2 && units.get(units.len().saturating_sub(2)) == Some(&0)
        {
            break;
        }
    }
    Ok(UserEnvironmentSnapshot::parse_unicode_block(&units))
}

/// 按来源渲染完整命令行：`Args` 走 CRT `CommandLineToArgvW` 转义，
/// `RawTail` 只前置带引号的可执行文件路径，尾部逐字保留给命令解释器。
fn render_command_line(
    executable: &Path,
    source: CommandLineSource<'_>,
) -> Result<String, UserLaunchError> {
    let exe = executable.to_str().ok_or_else(|| {
        UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            "可执行文件路径包含非 UTF-8 字符",
        )
    })?;
    if exe.trim().is_empty() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            "可执行文件路径不能为空",
        ));
    }
    if !executable.is_absolute() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("可执行文件必须为绝对路径：{exe}"),
        ));
    }
    let rendered = match source {
        CommandLineSource::Args(args) => {
            crate::platform::win_session::build_worker_command_line(executable, args)
        }
        CommandLineSource::RawTail(tail) => {
            crate::platform::win_session::quote_windows_command_arg(exe, true).map(
                |mut head| {
                    head.push(' ');
                    head.push_str(tail);
                    head
                },
            )
        }
    };
    rendered.map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("构造命令行失败：{err}"),
        )
    })
}

pub(super) fn build_command_line(
    executable: &Path,
    source: CommandLineSource<'_>,
) -> Result<(Vec<u16>, Vec<u16>), UserLaunchError> {
    let cmd_line = render_command_line(executable, source)?;
    // `lpApplicationName` 已显式传入可执行文件路径，这里只需与之保持一致的 UTF-16 副本。
    Ok((
        wide_null(&executable.to_string_lossy()),
        wide_null(&cmd_line),
    ))
}
