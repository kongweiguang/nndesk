//! Windows 自启动命令行构造、解析、模式分类与对账判定（纯函数，跨平台可测）。
//!
//! 拆分自 `power/win_autostart_sleep.rs`，隔离无副作用字符串/路径规则与注册表/线程适配器。
//!
//! @author kongweiguang

use std::path::Path;

use nndesk_session_core::ports::system::AutoStartMode;

use crate::{
    error::InfraError,
    platform::{
        autostart_args_request_minimized, normalize_autostart_args_for_mode,
        win_session::quote_windows_command_arg,
    },
};

/// 构造写入 Windows `HKCU\...\Run` 的启动命令行（遵循 `CommandLineToArgvW` 精确引号转义）。
pub fn build_windows_autostart_command(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_windows_command_arg(exe_str, true)?);
    for arg in args {
        parts.push(quote_windows_command_arg(arg, false)?);
    }
    Ok(parts.join(" "))
}

/// 按 `CommandLineToArgvW` 规则解析 Windows 命令行字符串，与 `quote_windows_command_arg` 严格互逆。
pub fn parse_windows_command_line(cmd_line: &str) -> Vec<String> {
    let mut chars = cmd_line.chars().peekable();
    let mut args = Vec::new();

    loop {
        while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            let _ = chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        let mut token = String::new();
        let mut in_quotes = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let mut backslashes = 1usize;
                    while matches!(chars.peek(), Some('\\')) {
                        let _ = chars.next();
                        backslashes += 1;
                    }
                    if matches!(chars.peek(), Some('"')) {
                        for _ in 0..(backslashes / 2) {
                            token.push('\\');
                        }
                        if backslashes % 2 == 1 {
                            let _ = chars.next();
                            token.push('"');
                        } else {
                            let _ = chars.next();
                            in_quotes = !in_quotes;
                        }
                    } else {
                        for _ in 0..backslashes {
                            token.push('\\');
                        }
                    }
                }
                '"' => {
                    in_quotes = !in_quotes;
                }
                ' ' | '\t' | '\n' | '\r' if !in_quotes => {
                    break;
                }
                other => {
                    token.push(other);
                }
            }
        }
        args.push(token);
    }

    args
}

/// 从 Windows 自启命令行中拆解 `(可执行文件路径, 参数列表)`；兼容未加引号且含空格的 `.exe` 路径。
pub fn parse_windows_autostart_parts(cmd_line: &str) -> Option<(String, Vec<String>)> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (exe, args) = if trimmed.starts_with('"') {
        let mut parts = parse_windows_command_line(trimmed);
        if parts.is_empty() {
            return None;
        }
        let exe = parts.remove(0);
        (exe, parts)
    } else {
        // 兼容历史未加引号且目录含空格的 `.exe` 启动项（截取至首个边界 `.exe` 结尾）。
        let lower = trimmed.to_ascii_lowercase();
        let exe_boundary = lower.match_indices(".exe").find_map(|(idx, _)| {
            let end = idx + 4;
            let next = trimmed.as_bytes().get(end).copied();
            (next.is_none() || next.is_some_and(|b| b.is_ascii_whitespace())).then_some(end)
        });
        match exe_boundary {
            Some(end) => {
                let exe = trimmed[..end].trim().to_owned();
                let rest = parse_windows_command_line(&trimmed[end..]);
                (exe, rest)
            }
            None => {
                let mut parts = parse_windows_command_line(trimmed);
                if parts.is_empty() {
                    return None;
                }
                let exe = parts.remove(0);
                (exe, parts)
            }
        }
    };

    let exe = exe.trim().to_owned();
    (!exe.is_empty()).then_some((exe, args))
}

/// 按目标 `AutoStartMode` 构造 Windows `HKCU\...\Run` 命令行（`Disabled` 返回 `Ok(None)`）。
pub fn windows_autostart_command_for_mode(
    executable_path: &Path,
    mode: AutoStartMode,
) -> Result<Option<String>, InfraError> {
    if !mode.is_enabled() {
        return Ok(None);
    }
    let args = normalize_autostart_args_for_mode(&[], mode);
    build_windows_autostart_command(executable_path, &args).map(Some)
}

/// 根据 Windows 注册表自启命令行识别其当前登记的自启模式（纯函数，可跨平台离线测试）。
pub fn classify_windows_autostart_command(cmd_line: &str) -> AutoStartMode {
    let Some((_, args)) = parse_windows_autostart_parts(cmd_line) else {
        return AutoStartMode::Disabled;
    };
    if autostart_args_request_minimized(&args) {
        AutoStartMode::MinimizedToTray
    } else {
        AutoStartMode::Interactive
    }
}

/// 比较 Windows 路径文本与目标 `Path` 是否指向同一可执行文件（忽略大小写、斜杠方向与 `\\?\` 前缀）。
fn windows_exe_paths_match(parsed_exe: &str, expected_exe: &Path) -> bool {
    let Some(expected_str) = expected_exe.to_str() else {
        return false;
    };
    let normalize = |raw: &str| -> String {
        let mut s = raw.trim().to_owned();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            s = format!(r"\\{stripped}");
        } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
            s = stripped.to_owned();
        }
        s.replace('/', "\\")
    };
    normalize(parsed_exe).eq_ignore_ascii_case(&normalize(expected_str))
}

/// 判断 Windows 注册表当前值是否需要按期望可执行文件与模式重新写入对账（纯函数，可跨平台离线测试）。
pub fn windows_autostart_needs_reconcile(
    existing_cmd: Option<&str>,
    expected_exe: &Path,
    desired: AutoStartMode,
) -> bool {
    windows_autostart_needs_reconcile_with_args(existing_cmd, expected_exe, &[], desired)
}

/// 带基础自定义参数的 Windows 注册表自启对账判定：精确核验可执行文件路径与规范化参数列表。
pub(super) fn windows_autostart_needs_reconcile_with_args(
    existing_cmd: Option<&str>,
    expected_exe: &Path,
    base_args: &[String],
    desired: AutoStartMode,
) -> bool {
    if !desired.is_enabled() {
        return existing_cmd.is_some();
    }
    let Some(raw) = existing_cmd else {
        return true;
    };
    let Some((parsed_exe, parsed_args)) = parse_windows_autostart_parts(raw) else {
        return true;
    };
    let expected_args = normalize_autostart_args_for_mode(base_args, desired);
    !(windows_exe_paths_match(&parsed_exe, expected_exe) && parsed_args == expected_args)
}
