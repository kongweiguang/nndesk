//! 无头被控端 Plane 3 批量通道处理器：
//! - 强制执行 `AccessMode::FullControl` 与 `allow_file_transfer` 门控及 Windows 安全文件名防穿越/防 ADS 校验；
//! - 分流 `FileBrowser` 远端双栏文件浏览、`FileTransfer` 双向 64 KiB 流式上传/下载与真实全双工 TCP 端口转发；
//! - `ViewOnly` 或禁用文件传输策略时显式回发协议级拒绝帧，避免对端超时挂起。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::{AccessMode, PortProtocol};
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame, RemoteTerminalFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    file_transfer_io::dispatch_file_transfer_stream,
    fs_browser::{handle_file_browser_stream, reject_file_browser_request},
};

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量哈希的分块上限（64 KiB），确保接收 GB 级大文件时堆内存恒定有界。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;
/// 端口映射建立目标 TCP 连接的有界超时。
const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 端口映射单次 TCP 读取载荷块大小（32 KiB）。
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// Windows 系统保留设备名列表，禁止远端文件传输与建目录以此命名落盘。
const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 校验远端传入文件名仅包含单一普通文件名组件，拦截目录穿越、Windows 盘符前缀与 NTFS ADS 冒号。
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

/// 生成单会话 Plane 3 批量子流接收循环，`ViewOnly` 模式显式拒绝一切写入、浏览与隧道请求，
/// `allow_file_transfer == false` 时拒绝文件浏览与文件双向传输。
pub fn spawn_bulk_rx_task(
    peer: Arc<IrohPeerTransport>,
    file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => break,
                res = peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let ft = Arc::clone(&file_transfer);
            let dir = download_dir.clone();
            let stream_cancel = cancel.child_token();
            tokio::spawn(async move {
                handle_bulk_stream(
                    kind,
                    stream,
                    ft,
                    dir,
                    granted_mode,
                    allow_file_transfer,
                    stream_cancel,
                )
                .await;
            });
        }
    })
}

/// 处理单条已接受的 Plane 3 批量流，统一收敛权限门控与四类子通道路由。
async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    _file_transfer: Arc<FileTransferService>,
    download_dir: PathBuf,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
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
                reject_unauthorized_bulk_stream(kind, &*stream, "被控端策略已禁用文件传输").await;
                let _ = stream.close().await;
                return;
            }
            if let Err(err) =
                dispatch_file_transfer_stream(&*stream, &download_dir, cancel.clone()).await
            {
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

/// 64 KiB 分块流式处理 Plane 3 文件传输流（兼容上传 `Offer` 与下载 `DownloadRequest`），
/// 供测试与调用方直接复用双向流式文件传输与增量 BLAKE3 校验引擎。
pub async fn receive_file_streaming(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream(stream, download_dir, cancel).await
}

/// 被控端处理单条 Plane 3 `PortForward` 批量流：真实连接目标 TCP 服务并全双工桥接载荷。
pub async fn handle_host_port_forward_stream(
    stream: Box<dyn BulkStream>,
    cancel: CancellationToken,
) {
    let open_frame = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stream.close().await;
            return;
        }
        res = tokio::time::timeout(PORT_FORWARD_CONNECT_TIMEOUT, stream.recv_frame()) => match res {
            Ok(Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open {
                stream_id,
                protocol,
                target_host,
                target_port,
                ..
            })))) => (stream_id, protocol, target_host, target_port),
            _ => {
                let _ = stream.close().await;
                return;
            }
        }
    };
    let (stream_id, protocol, target_host, target_port) = open_frame;

    if protocol != PortProtocol::Tcp {
        let _ = stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id,
                accepted: false,
                reason: Some("被控端当前仅支持 TCP 端口映射协议".to_owned()),
            }))
            .await;
        let _ = stream.close().await;
        return;
    }

    let connect_res = tokio::time::timeout(
        PORT_FORWARD_CONNECT_TIMEOUT,
        TcpStream::connect((target_host.as_str(), target_port)),
    )
    .await;

    let tcp = match connect_res {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!(
                        "被控端连接目标 {target_host}:{target_port} 失败：{err}"
                    )),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
        Err(_) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!("被控端连接目标 {target_host}:{target_port} 超时")),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
    };

    if stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
        .await
        .is_err()
    {
        let _ = stream.close().await;
        return;
    }

    debug!(stream_id, %target_host, target_port, "无头被控端已建立真实 TCP 端口转发桥接");
    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
}

/// 全双工桥接单条 `TcpStream` 与 Plane 3 `BulkStream`，任一端关闭或取消时同步收尾避免半开泄漏。
async fn bridge_tcp_and_bulk(
    tcp: TcpStream,
    bulk: Box<dyn BulkStream>,
    stream_id: u64,
    cancel: CancellationToken,
) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let bulk: Arc<dyn BulkStream> = Arc::from(bulk);

    let bridge_cancel = cancel.child_token();
    let cancel_tx = bridge_cancel.clone();
    let cancel_rx = bridge_cancel.clone();
    let stop_rx_on_local_close = bridge_cancel.clone();
    let stop_tx_on_remote_close = bridge_cancel.clone();

    let bulk_tx = Arc::clone(&bulk);
    let to_bulk = tokio::spawn(async move {
        let mut buf = vec![0u8; PORT_FORWARD_CHUNK_BYTES];
        loop {
            let n = tokio::select! {
                _ = cancel_tx.cancelled() => break,
                res = tcp_read.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };
            if bulk_tx
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id,
                    payload: buf[..n].to_vec(),
                }))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = bulk_tx
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason: None,
            }))
            .await;
        // 本端 TCP 读侧关闭或发送异常时同步通知远端读侧尽快退出，避免半开连接泄漏。
        stop_rx_on_local_close.cancel();
    });

    let bulk_rx = Arc::clone(&bulk);
    let from_bulk = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                _ = cancel_rx.cancelled() => break,
                res = bulk_rx.recv_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                }
            };
            match frame {
                BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id: id,
                    payload,
                }) if id == stream_id => {
                    if tcp_write.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                BulkFrame::PortForward(PortForwardFrame::Close { stream_id: id, .. })
                    if id == stream_id =>
                {
                    break;
                }
                _ => {}
            }
        }
        let _ = tcp_write.shutdown().await;
        // 若远端已主动关闭隧道，通知本地 TCP 读循环尽快退出以免目标服务端长连接挂死。
        stop_tx_on_remote_close.cancel();
    });

    let _ = tokio::join!(to_bulk, from_bulk);
    let _ = bulk.close().await;
}

/// 在权限不足或策略禁用时读取首帧并回发协议级拒绝帧，避免对端超时挂起。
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
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                        transfer_id,
                        reason: reason.to_owned(),
                    }))
                    .await;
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
