//! Windows 命令行参数 CRT 解析、`CommandLineToArgvW` 桥接与 `cmd.exe /d /s /c start` 壳层激活命令行构造。
//!
//! 设计原因：
//! - `cmd.exe` 的 `/c` 尾部不经过 CRT 转义，因此壳层激活命令行与普通可执行文件参数转义显式分离。
//!
//! @author kongweiguang

use std::path::Path;

use super::error::{UserLaunchError, UserLaunchErrorKind};

/// 按 Microsoft CRT `argv[1..]` 规则解析 Windows 命令行参数片段。
///
/// 设计原因：跨平台启动逻辑和测试不能退化为空白分割；这里显式处理引号状态、反斜杠转义与空参数，
/// 同时作为 Windows `CommandLineToArgvW` 的纯 Rust 参照实现，便于两个平台直接比较解析结果。
pub fn parse_windows_command_line_args(command_line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = command_line.chars().peekable();
    let mut in_quotes = false;
    let mut arg_started = false;

    while let Some(ch) = chars.next() {
        if matches!(ch, ' ' | '\t') && !in_quotes {
            if arg_started {
                args.push(std::mem::take(&mut current));
                arg_started = false;
            }
            continue;
        }

        match ch {
            '\\' => {
                arg_started = true;
                let mut backslash_count = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    backslash_count += 1;
                }

                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.extend(std::iter::repeat_n('\\', backslash_count / 2));
                    if backslash_count % 2 == 1 {
                        // 奇数个反斜杠时，最后一个反斜杠转义引号，引号本身成为普通字符。
                        current.push('"');
                    } else if in_quotes && chars.peek() == Some(&'"') {
                        // Win2008+ CRT 将引号内的成对 `""` 解析为字面量引号，并结束当前引号段。
                        chars.next();
                        current.push('"');
                        in_quotes = false;
                    } else {
                        in_quotes = !in_quotes;
                    }
                } else {
                    // 不紧邻引号的反斜杠没有转义含义，必须原样保留。
                    current.extend(std::iter::repeat_n('\\', backslash_count));
                }
            }
            '"' => {
                // 仅引号也构成参数起点，从而保留 `""` 产生的空参数。
                arg_started = true;
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                    in_quotes = false;
                } else {
                    in_quotes = !in_quotes;
                }
            }
            _ => {
                arg_started = true;
                current.push(ch);
            }
        }
    }

    if arg_started {
        args.push(current);
    }
    args
}

/// 解析 Windows 命令行**参数片段**（`.lnk` 的 `COMMAND_LINE_ARGUMENTS` 或 `start` 参数）。
///
/// 设计原因：`CommandLineToArgvW` 对 `argv[0]` 采用与普通参数不同的解析规则（不剥离引号、
/// 反斜杠不参与转义），直接把参数片段当完整命令行解析会把带引号/转义的首个参数拆坏。
/// 因此先补一个占位可执行文件 token，解析后丢弃 `argv[0]`，只保留真实参数。
#[cfg(windows)]
pub fn split_windows_command_line(command_line: &str) -> Vec<String> {
    use windows::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    use windows::core::PCWSTR;

    if command_line.is_empty() {
        return Vec::new();
    }
    // 占位 argv[0] 让首个真实参数落入普通参数解析分支，避免首参数引号被当成可执行文件路径解析。
    // 不预先 trim：未闭合引号内的尾部空白以及 Unicode 空白都必须原样交给同一套 CRT 规则处理。
    const DUMMY_EXECUTABLE: &str = "nndesk.exe";
    let full = format!("{DUMMY_EXECUTABLE} {command_line}");
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut count = 0i32;
    // SAFETY: 输入为有效 NUL 结尾 UTF-16 字符串，`CommandLineToArgvW` 返回由 `LocalFree` 释放的数组。
    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
    if argv.is_null() || count <= 0 {
        return parse_windows_command_line_args(command_line);
    }
    let mut args = Vec::with_capacity(count as usize);
    // SAFETY: 返回数组包含 `count` 个有效宽字符串指针；`0` 为占位可执行文件 token。
    for idx in 1..count as usize {
        let ptr = unsafe { *argv.add(idx) };
        args.push(unsafe { ptr.to_string() }.unwrap_or_default());
    }
    // SAFETY: 释放 `CommandLineToArgvW` 分配的本地堆内存。
    unsafe {
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(argv.cast())));
    }
    args
}

/// 非 Windows 平台复用同一份 CRT 解析器，避免引号、转义和空参数语义随编译目标漂移。
#[cfg(not(windows))]
pub fn split_windows_command_line(command_line: &str) -> Vec<String> {
    parse_windows_command_line_args(command_line)
}

/// 按 Windows 而非宿主 OS 的路径规则判断绝对路径，避免 Linux/macOS 纯逻辑测试误拒驱动器及 UNC 路径。
fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc_absolute = value.strip_prefix("\\\\").is_some_and(|rest| {
        let mut parts = rest.split(['\\', '/']).filter(|part| !part.is_empty());
        parts.next().is_some() && parts.next().is_some()
    });
    drive_absolute || unc_absolute
}

/// 校验待交给 `cmd.exe` 的片段：命令解释器无法在不失真的前提下处理引号、百分号与换行，
/// 遇到这类字符一律拒绝，绝不拼接出一个“看起来对、实际指向另一个目标”的命令行。
fn validate_cmd_token(kind: &str, value: &str) -> Result<(), UserLaunchError> {
    if value
        .chars()
        .any(|ch| matches!(ch, '"' | '%' | '\0' | '\r' | '\n' | '\u{1a}'))
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("{kind} 含有无法安全交给 cmd.exe 的字符（引号/百分号/控制符）：{value}"),
        ));
    }
    Ok(())
}

/// 判断参数是否必须加引号才能保持 `cmd.exe` 语义（空白或命令解释器元字符）。
///
/// 设计取舍：不需要保护的参数（如 `cmd.exe` 的 `/c` 开关）绝不能多余地加引号，
/// 否则子进程会把 `"/c"` 当成要执行的命令字面量而不是开关。
fn cmd_arg_needs_quotes(value: &str) -> bool {
    value.is_empty()
        || value.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '&' | '|' | '<' | '>' | '^' | '(' | ')' | ';' | ',' | '=' | '!'
                )
        })
}

/// 构造 `cmd.exe /d /s /c start` 壳层激活的**完整命令行**（含 `cmd.exe` 本体路径）。
///
/// 设计原因：`cmd.exe` 只按命令解释器规则解释 `/c` 之后的尾部，绝不经过 CRT
/// `CommandLineToArgvW` 转义。若先把目标与工作目录手工加引号再交给 `build_worker_command_line`，
/// 双引号会被转义成 `\"`，`start` 最终收到的是非法路径（带空格的目录或 `.lnk` 必失败）。
/// 因此这里直接拼接原始尾部，并用最外层一对引号配合 `/s` 让解释器精确剥掉这对引号，
/// 从而完整保留路径中的空格与 Unicode。
pub fn build_shell_activation_command_line(
    comspec: &str,
    target: &str,
    args: &[String],
    working_directory: Option<&Path>,
) -> Result<String, UserLaunchError> {
    let comspec = comspec.trim();
    if comspec.is_empty() || !is_windows_absolute_path(comspec) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            format!("ComSpec 必须为绝对路径：{comspec}"),
        ));
    }
    validate_cmd_token("ComSpec", comspec)?;

    let target = target.trim();
    if target.is_empty() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::InvalidLaunchTarget,
            "壳层激活目标不能为空",
        ));
    }
    validate_cmd_token("壳层激活目标", target)?;

    // `start` 的第一个参数是窗口标题，必须显式给空标题，否则带引号的目标会被当成标题吞掉。
    let mut tail = String::from("start \"\"");
    if let Some(dir) = working_directory.filter(|p| !p.as_os_str().is_empty()) {
        let dir = dir.to_string_lossy();
        validate_cmd_token("工作目录", &dir)?;
        tail.push_str(" /D \"");
        tail.push_str(&dir);
        tail.push('"');
    }
    tail.push_str(" \"");
    tail.push_str(target);
    tail.push('"');
    for arg in args {
        validate_cmd_token("壳层激活参数", arg)?;
        tail.push(' ');
        if cmd_arg_needs_quotes(arg) {
            tail.push('"');
            tail.push_str(arg);
            tail.push('"');
        } else {
            tail.push_str(arg);
        }
    }

    // 仅 `cmd.exe` 自身路径使用 CRT 引号规则；`/c` 尾部保持原始文本，由解释器按 `/s` 语义剥掉最外层引号。
    let mut command_line =
        crate::win_session::quote_windows_command_arg(comspec, true).map_err(|err| {
            UserLaunchError::new(
                UserLaunchErrorKind::InvalidLaunchTarget,
                format!("构造 cmd.exe 命令行失败：{err}"),
            )
        })?;
    command_line.push_str(" /d /s /c \"");
    command_line.push_str(&tail);
    command_line.push('"');
    Ok(command_line)
}
