//! 被控端 Plane 3 批量通道处理器（远端文件浏览器、双向 64 KiB 流式文件传输与真实 TCP 端口映射）：
//! 强制执行 `AccessMode::FullControl` 与协助文件传输开关门控、Windows 安全文件名校验
//! （阻断盘符相对路径与 ADS 冒号）以及协议级拒绝回执。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::AccessMode;
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame, RemoteTerminalFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    host_file_transfer_io::{dispatch_file_transfer_stream, send_file_reject},
    host_fs_browser::{handle_file_browser_stream, reject_file_browser_request},
    port_forward_runtime::handle_host_port_forward_stream,
};

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量 BLAKE3 校验的分块上限（64 KiB），确保接收 GB 级大文件时堆内存恒定有界。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;

/// Windows 系统保留设备名，禁止作为落盘文件主名以免触发设备句柄逃逸或写入失败。
const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 动态解析接收文件目录的回调类型，支持设置页热切接收目录立即生效。
pub type DownloadDirResolver = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// Plane 3 批量通道接收任务装配参数。
pub struct BulkRxConfig {
    pub peer: Arc<IrohPeerTransport>,
    pub file_transfer: Arc<FileTransferService>,
    pub download_dir_resolver: DownloadDirResolver,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub granted_mode: AccessMode,
    pub cancel: CancellationToken,
}

/// 校验远端传入的文件名仅包含单一普通文件名组件，杜绝路径穿越、Windows 盘符前缀与 NTFS ADS 冒号注入。
pub fn sanitize_safe_file_name(file_name: &str) -> Result<String, AppError> {
    if file_name.is_empty()
        || file_name.len() > MAX_SAFE_FILENAME_LEN
        || file_name.trim().is_empty()
        || file_name == "."
        || file_name == ".."
    {
        return Err(AppError::PermissionDenied(
            "非法或空文件名被拒绝".to_owned(),
        ));
    }
    if file_name.ends_with(' ') || file_name.ends_with('.') {
        return Err(AppError::PermissionDenied(format!(
            "文件名不得以空格或点号结尾：{file_name}"
        )));
    }
    if file_name.chars().any(|ch| {
        ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(AppError::PermissionDenied(format!(
            "文件名包含非法或平台保留字符：{file_name}"
        )));
    }

    let mut components = Path::new(file_name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(normal)), None) if normal.to_str() == Some(file_name) => {}
        _ => {
            return Err(AppError::PermissionDenied(format!(
                "文件名必须为单一普通路径组件：{file_name}"
            )));
        }
    }

    let stem = file_name
        .split('.')
        .next()
        .unwrap_or(file_name)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_STEMS.contains(&stem.as_str()) {
        return Err(AppError::PermissionDenied(format!(
            "文件名命中系统保留设备名：{file_name}"
        )));
    }

    Ok(file_name.to_owned())
}

/// 生成单会话 Plane 3 批量子流接收任务，强制按 `granted_mode` 与 `allow_file_transfer` 门控全部子通道。
pub fn spawn_bulk_rx_task(cfg: BulkRxConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cfg.cancel.cancelled() => break,
                res = cfg.peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let ft = Arc::clone(&cfg.file_transfer);
            let dir = (cfg.download_dir_resolver)();
            let allow_ft = cfg.allow_file_transfer.load(Ordering::Relaxed);
            let stream_cancel = cfg.cancel.child_token();
            let mode = cfg.granted_mode;
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, ft, dir, allow_ft, mode, stream_cancel).await;
            });
        }
    })
}

/// 处理单条已接受的 Plane 3 批量流：`ViewOnly` 或禁用文件传输策略时显式回发协议级拒绝帧，
/// `FullControl` 分流 `FileBrowser`、双向 64 KiB `FileTransfer` 与真实 TCP 端口映射。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    _file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    allow_file_transfer: bool,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) {
    if granted_mode != AccessMode::FullControl {
        reject_unauthorized_bulk_stream(kind, &*stream, "观看模式会话禁止执行该批量通道操作").await;
        let _ = stream.close().await;
        return;
    }

    match kind {
        BulkChannelKind::FileTransfer => {
            if !allow_file_transfer {
                reject_unauthorized_bulk_stream(
                    kind,
                    &*stream,
                    "被控端安全设置已关闭远程协助文件传输",
                )
                .await;
                let _ = stream.close().await;
                return;
            }
            if let Err(err) = dispatch_file_transfer_stream(&*stream, &download_dir, cancel).await {
                warn!("处理 Plane 3 流式文件传输失败：{err}");
            }
            let _ = stream.close().await;
        }
        BulkChannelKind::FileBrowser => {
            handle_file_browser_stream(stream, granted_mode, allow_file_transfer, cancel).await;
        }
        BulkChannelKind::PortForward => {
            handle_host_port_forward_stream(stream, cancel).await;
        }
        BulkChannelKind::RemoteTerminal => {
            if let Ok(Some(BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
                terminal_id,
                ..
            }))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                        terminal_id,
                        exit_code: -1,
                    }))
                    .await;
            }
            let _ = stream.close().await;
        }
    }
}

/// 64 KiB 分块流式处理 Plane 3 文件传输流（兼容上传 `Offer` 指定目录/断点续传与下载 `DownloadRequest`），
/// 供测试与调用方直接复用双向流式文件传输与增量 BLAKE3 校验引擎。
pub async fn receive_file_streaming(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream(stream, download_dir, cancel).await
}

/// 在权限不足或策略禁用时读取首帧并回发明确协议级拒绝帧，避免对端超时挂起。
async fn reject_unauthorized_bulk_stream(
    kind: BulkChannelKind,
    stream: &dyn BulkStream,
    reason: &str,
) {
    match kind {
        BulkChannelKind::FileTransfer => {
            if let Ok(Some(BulkFrame::FileTransfer(
                FileTransferFrame::Offer { transfer_id, .. }
                | FileTransferFrame::DownloadRequest { transfer_id, .. },
            ))) = stream.recv_frame().await
            {
                send_file_reject(stream, transfer_id, reason.to_owned()).await;
            }
        }
        BulkChannelKind::FileBrowser => {
            reject_file_browser_request(stream, reason.to_owned()).await;
        }
        BulkChannelKind::PortForward => {
            if let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open { stream_id, .. }))) =
                stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                        stream_id,
                        accepted: false,
                        reason: Some(reason.to_owned()),
                    }))
                    .await;
            }
        }
        BulkChannelKind::RemoteTerminal => {
            if let Ok(Some(BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
                terminal_id,
                ..
            }))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Exit {
                        terminal_id,
                        exit_code: -1,
                    }))
                    .await;
            }
        }
    }
}
