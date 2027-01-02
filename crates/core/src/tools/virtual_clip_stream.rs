//! 双向虚拟文件剪贴板 `8 MiB` 滑动窗口流式发送器（`tokio::select!` 0ms 响应取消并释放本地文件句柄）。
//!
//! 根因设计：
//! - 将对端反向 `stream.recv_frame()` 固定（pin）在分块循环外，在每一次磁盘读取与 `stream.send_frame(Chunk)`
//!   阻塞等待流控窗口期间，通过 `tokio::select! { biased; ... }` 并发监听 `FileTransferFrame::Cancel`、
//!   流关闭/重置与本地取消通道；
//! - 一旦触发取消，**0ms 执行 `drop(file)` 释放操作系统文件句柄**，绝不在满载套接字缓冲上滞留文件锁。
//!
//! @author kongweiguang

use std::{io::SeekFrom, path::Path};

use nndesk_proto::TransferId;
use nndesk_proto::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::watch,
};

pub use crate::tools::virtual_clip_reader::{
    VirtualStreamCancelHandle, VirtualStreamOpener, WindowedVirtualStreamReader,
};
use crate::{
    error::AppError,
    ports::transport::BulkStream,
    tools::virtual_clip_tree::{VIRTUAL_STREAM_CHUNK_BYTES, VIRTUAL_STREAM_WINDOW_BYTES},
};

/// 单个 `StreamRangeRequest` 窗口发送请求的参数集合。
pub struct StreamRangeServeParams<'a> {
    pub transfer_id: TransferId,
    pub authorized_local_path: &'a Path,
    pub remote_path_label: String,
    pub offset: u64,
    pub max_bytes: u64,
}

/// 响应对端 `FileTransferFrame::StreamRangeRequest`：按 `8 MiB` 窗口上限流式读取并写出分块，
/// 全程用 `tokio::select!` 并发监听对端 `Cancel` / 流重置，收到取消时 0ms 关闭本地文件句柄。
pub async fn serve_virtual_stream_range(
    stream: &dyn BulkStream,
    params: StreamRangeServeParams<'_>,
    mut local_cancel: Option<watch::Receiver<bool>>,
) -> Result<u64, AppError> {
    let StreamRangeServeParams {
        transfer_id,
        authorized_local_path,
        remote_path_label,
        offset,
        max_bytes,
    } = params;

    let meta = match tokio::fs::symlink_metadata(authorized_local_path).await {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => m,
        Ok(_) => {
            send_reject(stream, transfer_id, "目标路径不是普通文件或为符号链接").await;
            return Err(AppError::PermissionDenied(
                "拒绝流式发送非普通文件或符号链接".to_owned(),
            ));
        }
        Err(err) => {
            let reason = format!("无法读取待发送虚拟文件：{err}");
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::NotFound(reason));
        }
    };

    let total_file_bytes = meta.len();
    if offset > total_file_bytes {
        let reason = format!("流式请求偏移越界：offset={offset}, total={total_file_bytes}");
        send_reject(stream, transfer_id, &reason).await;
        return Err(AppError::Transport(reason));
    }

    let capped_max = max_bytes.min(VIRTUAL_STREAM_WINDOW_BYTES);
    let window_bytes = total_file_bytes.saturating_sub(offset).min(capped_max);
    let file_name = authorized_local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("virtual.bin")
        .to_owned();

    let mut file = match File::open(authorized_local_path).await {
        Ok(f) => f,
        Err(err) => {
            let reason = format!("打开虚拟剪贴板源文件失败：{err}");
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::Storage(reason));
        }
    };
    if offset > 0
        && window_bytes > 0
        && let Err(err) = file.seek(SeekFrom::Start(offset)).await
    {
        drop(file);
        let reason = format!("定位虚拟剪贴板源文件偏移失败：{err}");
        send_reject(stream, transfer_id, &reason).await;
        return Err(AppError::Storage(reason));
    }

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path: remote_path_label,
            total_bytes: total_file_bytes,
            chunk_size: VIRTUAL_STREAM_CHUNK_BYTES as u32,
            blake3_hash: [0u8; 32],
        }))
        .await
    {
        drop(file);
        return Err(err);
    }

    let peer_watch = stream.recv_frame();
    tokio::pin!(peer_watch);

    let mut hasher = blake3::Hasher::new();
    let mut sent_in_window = 0u64;
    let mut buf = vec![0u8; VIRTUAL_STREAM_CHUNK_BYTES];

    while sent_in_window < window_bytes {
        let want = ((window_bytes - sent_in_window) as usize).min(VIRTUAL_STREAM_CHUNK_BYTES);
        let read_len = tokio::select! {
            biased;
            _ = wait_optional_watch(&mut local_cancel) => {
                drop(file);
                return Err(AppError::Cancelled("本地会话中止了虚拟文件窗口发送".to_owned()));
            }
            peer_msg = &mut peer_watch => {
                drop(file);
                return Err(map_peer_interrupt(peer_msg));
            }
            rd = file.read(&mut buf[..want]) => match rd {
                Ok(n) => n,
                Err(err) => {
                    drop(file);
                    let reason = format!("流式读取本地虚拟文件失败：{err}");
                    send_reject(stream, transfer_id, &reason).await;
                    return Err(AppError::Storage(reason));
                }
            }
        };

        if read_len == 0 {
            drop(file);
            let reason = "本地虚拟文件在流式读取中途被截断".to_owned();
            send_reject(stream, transfer_id, &reason).await;
            return Err(AppError::Storage(reason));
        }

        hasher.update(&buf[..read_len]);
        let chunk_frame = BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id,
            offset: offset + sent_in_window,
            data: buf[..read_len].to_vec(),
        });

        tokio::select! {
            biased;
            _ = wait_optional_watch(&mut local_cancel) => {
                drop(file);
                return Err(AppError::Cancelled("本地会话在写出分块时取消了虚拟文件发送".to_owned()));
            }
            peer_msg = &mut peer_watch => {
                drop(file);
                return Err(map_peer_interrupt(peer_msg));
            }
            send_res = stream.send_frame(&chunk_frame) => {
                if let Err(err) = send_res {
                    drop(file);
                    return Err(err);
                }
            }
        }

        sent_in_window = sent_in_window.saturating_add(read_len as u64);
    }

    // 窗口分块一经读完立即释放操作系统文件句柄，不等待尾包网络往返。
    drop(file);

    let window_hash = *hasher.finalize().as_bytes();
    let complete_frame = BulkFrame::FileTransfer(FileTransferFrame::Complete {
        transfer_id,
        blake3_hash: window_hash,
    });
    tokio::select! {
        biased;
        _ = wait_optional_watch(&mut local_cancel) => {
            return Err(AppError::Cancelled("发送窗口 Complete 时会话已取消".to_owned()));
        }
        peer_msg = &mut peer_watch => {
            return Err(map_peer_interrupt(peer_msg));
        }
        send_res = stream.send_frame(&complete_frame) => {
            send_res?;
        }
    }

    let ack_res = tokio::select! {
        biased;
        _ = wait_optional_watch(&mut local_cancel) => {
            Err(AppError::Cancelled("等待窗口 Ack 时会话已取消".to_owned()))
        }
        peer_msg = &mut peer_watch => match peer_msg? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id: id,
                next_offset,
            })) if id == transfer_id && next_offset == offset + window_bytes => Ok(window_bytes),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
                Err(AppError::Cancelled(reason))
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::Transport(reason))
            }
            other => Err(AppError::Transport(format!(
                "等待窗口 Ack 收到非预期帧：{other:?}"
            ))),
        }
    };
    let _ = stream.close().await;
    ack_res
}

/// 将发送循环期间监听到的对端反向控制帧（`Cancel` / `Reject` / 流关闭）映射为应用层错误。
fn map_peer_interrupt(peer_msg: Result<Option<BulkFrame>, AppError>) -> AppError {
    match peer_msg {
        Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }))) => {
            AppError::Cancelled(reason)
        }
        Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. }))) => {
            AppError::Transport(reason)
        }
        Ok(None) => AppError::Cancelled("对端已关闭或重置虚拟文件拉流子流".to_owned()),
        Err(err) => AppError::Cancelled(format!("虚拟文件拉流子流中断：{err}")),
        Ok(Some(other)) => AppError::Transport(format!("发送期收到非预期反向帧：{other:?}")),
    }
}

/// 向对端发送窗口级 `FileTransferFrame::Reject` 并优雅关闭发送半部。
async fn send_reject(stream: &dyn BulkStream, transfer_id: TransferId, reason: &str) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason: reason.to_owned(),
        }))
        .await;
    let _ = stream.close().await;
}

/// 等待可选的本地取消信号通道变为 `true`；未传入通道时永远挂起以让出 `tokio::select!` 其它分支。
pub(crate) async fn wait_optional_watch(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(inner) => crate::tools::virtual_clip_reader::wait_watch_true(inner).await,
        None => std::future::pending::<()>().await,
    }
}
