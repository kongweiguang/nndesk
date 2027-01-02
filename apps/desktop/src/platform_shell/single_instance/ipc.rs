//! 桌面端单实例本机回环 IPC 协议与唤醒监听子模块（`single_instance` 内部模块）：
//! 负责 128-bit 随机令牌生成、`.ipc` 端点记录原子落盘、监听线程协议校验与次实例探活/唤醒。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use tracing::{info, warn};

use super::{
    ListenerSharedState, WakeupLifecycle,
    lock::{grant_foreground_activation_permission, open_private_write_file},
};
use crate::{LaunchMode, runtime::WindowCommand};

pub(super) const IPC_FILE_NAME: &str = "nndesk-desktop.instance.ipc";
const CMD_FOCUS_PREFIX: &str = "FOCUS ";
const CMD_PING_PREFIX: &str = "PING ";
const REPLY_OK: &str = "OK";
const REPLY_SHUTTING_DOWN: &str = "SHUTTING_DOWN";
const MAX_IPC_LINE_BYTES: usize = 256;
const IPC_IO_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct IpcEndpointRecord {
    pub(super) pid: u32,
    pub(super) port: u16,
    pub(super) token: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WakeupAttempt {
    Activated { primary_pid: u32 },
    SilentExisting { primary_pid: u32 },
    PrimaryShuttingDown,
    Unavailable,
}

/// 生成 128-bit 加密随机十六进制令牌，隔离本机无关进程或跨站请求伪造唤醒消息。
pub(super) fn generate_ipc_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| io::Error::other(format!("生成唤醒令牌失败：{err}")))?;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// 原子写入 `<pid> <port> <token>\n` 至 `.ipc` 端点文件，防止并发次实例读到半截内容。
pub(super) fn write_ipc_record_atomically(
    ipc_path: &Path,
    record: &IpcEndpointRecord,
) -> io::Result<()> {
    let file_name = ipc_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(IPC_FILE_NAME);
    let tmp_path =
        ipc_path.with_file_name(format!("{file_name}.tmp.{}.{}", record.pid, record.port));
    let payload = format!("{} {} {}\n", record.pid, record.port, record.token);

    let mut file = open_private_write_file(&tmp_path)?;
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    drop(file);

    if fs::rename(&tmp_path, ipc_path).is_err() {
        let _ = fs::remove_file(ipc_path);
        if let Err(retry_err) = fs::rename(&tmp_path, ipc_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(retry_err);
        }
    }
    Ok(())
}

/// 读取并严格解析 `.ipc` 端点记录（格式异常或端口为 0 时返回 `None`）。
pub(super) fn read_ipc_record(ipc_path: &Path) -> Option<IpcEndpointRecord> {
    let raw = fs::read_to_string(ipc_path).ok()?;
    let mut parts = raw.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let port = parts.next()?.parse::<u16>().ok()?;
    let token = parts.next()?.to_owned();
    if pid == 0 || port == 0 || token.len() < 16 || parts.next().is_some() {
        return None;
    }
    Some(IpcEndpointRecord { pid, port, token })
}

/// 主实例唤醒监听循环：必须先读完并校验请求令牌再回复，避免 Winsock 在接收缓冲非空时关闭连接触发 TCP RST 冲掉 `SHUTTING_DOWN`。
pub(super) fn run_wakeup_listener(
    listener: TcpListener,
    expected_token: String,
    state: Arc<ListenerSharedState>,
) {
    for incoming in listener.incoming() {
        if state.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = incoming else {
            if state.stop.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        if state.stop.load(Ordering::SeqCst) {
            break;
        }

        let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

        let Some(line) = read_bounded_line(&stream) else {
            continue;
        };
        let trimmed = line.trim();
        let (is_ping, provided_token) = if let Some(tok) = trimmed.strip_prefix(CMD_FOCUS_PREFIX) {
            (false, tok)
        } else if let Some(tok) = trimmed.strip_prefix(CMD_PING_PREFIX) {
            (true, tok)
        } else {
            continue;
        };
        if !constant_time_eq(provided_token.as_bytes(), expected_token.as_bytes()) {
            warn!("忽略携带无效令牌的本机单实例唤醒/探活请求");
            continue;
        }

        let alive = if is_ping {
            check_ping_request(&state)
        } else {
            dispatch_focus_request(&state)
        };
        let reply = if alive { REPLY_OK } else { REPLY_SHUTTING_DOWN };
        let _ = writeln!(stream, "{reply}");
        let _ = stream.flush();
    }
}

/// 在单锁状态机内原子响应静默 `PING` 探活：仅区分存活与退出中，绝不置位 `pending_focus` 或发送窗口前置命令。
fn check_ping_request(state: &ListenerSharedState) -> bool {
    let guard = state
        .lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(
        &*guard,
        WakeupLifecycle::Starting { .. } | WakeupLifecycle::Ready(_)
    )
}

/// 在单锁状态机内原子处理唤醒请求：返回 `true` 表示已投递或已缓冲，返回 `false` 表示主实例已进入退出阶段。
fn dispatch_focus_request(state: &ListenerSharedState) -> bool {
    let mut guard = state
        .lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match &mut *guard {
        WakeupLifecycle::Starting { pending_focus } => {
            *pending_focus = true;
            true
        }
        WakeupLifecycle::Ready(tx) => {
            if tx.send(WindowCommand::FocusConsoleWindow).is_ok() {
                true
            } else {
                // 若 GPUI 接收端已先于 `begin_shutdown()` 销毁，自动收敛至 `ShuttingDown`，绝不谎报 `OK`。
                *guard = WakeupLifecycle::ShuttingDown;
                false
            }
        }
        WakeupLifecycle::ShuttingDown => false,
    }
}

/// 次实例尝试连接已有主实例：交互式模式交接前台激活权并发送 `FOCUS`；静默模式绝不授权前台并仅发送 `PING`。
pub(super) fn try_contact_existing_instance(
    ipc_path: &Path,
    launch_mode: LaunchMode,
) -> WakeupAttempt {
    let Some(record) = read_ipc_record(ipc_path) else {
        return WakeupAttempt::Unavailable;
    };
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), record.port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, IPC_IO_TIMEOUT) else {
        return WakeupAttempt::Unavailable;
    };
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

    let cmd_prefix = match launch_mode {
        LaunchMode::Interactive => {
            // Windows 下须在主实例调用 `SetForegroundWindow` 之前由当前刚启动的次实例交接前台激活权，
            // 否则系统前台锁会拦截后台主实例弹窗，仅闪烁任务栏图标而不真正前置。
            grant_foreground_activation_permission(record.pid);
            CMD_FOCUS_PREFIX
        }
        LaunchMode::MinimizedToTray => CMD_PING_PREFIX,
    };

    if writeln!(stream, "{cmd_prefix}{}", record.token).is_err() || stream.flush().is_err() {
        return WakeupAttempt::Unavailable;
    }

    match read_bounded_line(&stream).as_deref().map(str::trim) {
        Some(REPLY_OK) => match launch_mode {
            LaunchMode::Interactive => {
                info!(
                    primary_pid = record.pid,
                    "已通过单实例本机 IPC 唤醒运行中的 nnDesk 主控制台窗口"
                );
                WakeupAttempt::Activated {
                    primary_pid: record.pid,
                }
            }
            LaunchMode::MinimizedToTray => {
                info!(
                    primary_pid = record.pid,
                    "已通过单实例本机 IPC 确认已有 nnDesk 实例运行（静默探活，未唤醒窗口）"
                );
                WakeupAttempt::SilentExisting {
                    primary_pid: record.pid,
                }
            }
        },
        Some(REPLY_SHUTTING_DOWN) => WakeupAttempt::PrimaryShuttingDown,
        _ => WakeupAttempt::Unavailable,
    }
}

/// 从 TCP 流安全读取不超过 `MAX_IPC_LINE_BYTES` 的单行文本，防止异常载荷耗尽内存。
fn read_bounded_line(stream: &TcpStream) -> Option<String> {
    let mut reader = BufReader::new(stream.take(MAX_IPC_LINE_BYTES as u64));
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).ok()?;
    (bytes > 0).then_some(line)
}

/// 常量时间字节串相等校验，避免唤醒令牌时序侧信道。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
