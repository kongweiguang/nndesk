//! Windows 更新失败回显单次消费与 Inno Setup 安装日志诊断解析。
//!
//! 拆分自 `updater/apply/platform/windows.rs`，保持纯文本日志解析与提权启动逻辑解耦。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use super::LAST_UPDATE_ERROR_FILE_NAME;

/// Windows 安装日志最大回读字节数（256 KiB），避免异常膨胀日志文件拖慢启动。
const MAX_INSTALL_LOG_READ_BYTES: u64 = 256 * 1024;
/// Inno Setup 安装日志失败摘要字符上限（按 Unicode 字符边界截断）。
const MAX_INSTALL_LOG_DETAIL_CHARS: usize = 240;
/// 通用安装器非零退出提示前缀；仅对此类笼统提示附加 `last-install.log` 的具体诊断。
const GENERIC_INSTALL_ABORT_PREFIX: &str = "升级安装程序未完成（退出码 ";

/// 读取并一次性消费（删除）上一次自更新留下的失败提示文本（如 UAC 被取消或安装器非零退出码）。
///
/// 设计原因、约束与取舍：
/// - 跳过符号链接与 >64 KiB 异常文件，剥离 PowerShell 5.1 UTF-8 BOM（`\u{FEFF}`），读取一次后删除防重复提示；
/// - 若提示仅为笼统的「升级安装程序未完成（退出码 N）」，则只读解析同目录 `last-install.log` 透出真实原因，
///   且保留 `last-install.log` 原文件便于人工排查。
pub fn take_last_update_failure_notice(updates_root: &Path) -> Option<String> {
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let meta = fs::symlink_metadata(&notice_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 {
        let _ = fs::remove_file(&notice_path);
        return None;
    }
    let raw = fs::read_to_string(&notice_path).ok();
    let _ = fs::remove_file(&notice_path);
    let cleaned = raw.as_deref()?.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.starts_with(GENERIC_INSTALL_ABORT_PREFIX)
        && let Some(detail) =
            read_inno_install_log_failure_detail(&updates_root.join("last-install.log"))
    {
        return Some(format!("{cleaned}：{detail}"));
    }
    Some(cleaned.to_owned())
}

/// 读取 `last-install.log` 并提取 Inno Setup 失败原因（跳过符号链接与超大文件，绝不删除原日志）。
fn read_inno_install_log_failure_detail(log_path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(log_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INSTALL_LOG_READ_BYTES {
        return None;
    }
    let bytes = fs::read(log_path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    extract_inno_install_log_failure_detail(&text)
}

/// 纯函数：从 Inno Setup `/LOG` 文本中提取面向用户的失败诊断摘要。
///
/// 解析优先级：
/// 1. 最后一个被静默吞掉或显式弹出的 MessageBox 正文（如缺少管理员权限），避免前序非致命提示掩盖真实中止原因；
/// 2. 最后一条 `Exception message:` / `Installation process failed` / `Aborting installation` 明确异常行。
///
/// 刻意忽略孤立的 `Got EAbort exception.`，避免掩盖上游真正原因或破坏既有测试契约。
pub fn extract_inno_install_log_failure_detail(log_content: &str) -> Option<String> {
    let lines: Vec<&str> = log_content.trim_start_matches('\u{feff}').lines().collect();
    let mut last_msgbox_detail: Option<String> = None;
    let mut last_exception_detail: Option<String> = None;

    for (idx, line) in lines.iter().enumerate() {
        let is_msgbox = (line.contains("Defaulting to ")
            && line.contains("for suppressed message box"))
            || line.contains("Message box (");
        if is_msgbox {
            let mut msg_parts = Vec::new();
            for cont in &lines[idx + 1..] {
                let trimmed = cont.trim();
                if trimmed.is_empty() {
                    if !msg_parts.is_empty() {
                        break;
                    }
                    continue;
                }
                let starts_with_ws = cont.starts_with([' ', '\t']);
                if !starts_with_ws || is_inno_timestamp_line(cont) {
                    break;
                }
                msg_parts.push(trimmed);
            }
            if !msg_parts.is_empty() {
                let joined = msg_parts.join(" ");
                let detail = if joined.to_ascii_lowercase().contains(
                    "you must be logged in as an administrator when installing this program",
                ) {
                    "安装程序未获得管理员权限，请彻底退出 nnDesk 后从开始菜单或桌面重新打开再重试更新"
                        .to_owned()
                } else {
                    truncate_chars(&joined, MAX_INSTALL_LOG_DETAIL_CHARS)
                };
                last_msgbox_detail = Some(detail);
            }
            continue;
        }

        for marker in [
            "Exception message:",
            "Installation process failed",
            "Aborting installation",
        ] {
            if let Some(pos) = line.find(marker) {
                let tail = line[pos..].trim();
                if !tail.is_empty() {
                    last_exception_detail =
                        Some(truncate_chars(tail, MAX_INSTALL_LOG_DETAIL_CHARS));
                    break;
                }
            }
        }
    }

    last_msgbox_detail.or(last_exception_detail)
}

/// 判断一行是否以 Inno Setup 日志时间戳（`YYYY-MM-DD HH:MM:SS.`）开头。
fn is_inno_timestamp_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.len() < 20 {
        return false;
    }
    b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b' '
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b':'
        && b[17..19].iter().all(u8::is_ascii_digit)
        && b[19] == b'.'
}

/// 按 Unicode 字符边界安全截断文本，避免在多字节 UTF-8 字符中间切开。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}
