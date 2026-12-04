//! 无头被控端 Plane 3 零预读流式文件下载发送子模块（`DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack`）：
//! - 0ms 零预读立即发送 `Offer { blake3_hash: [0; 32] }`，杜绝 GB 级大文件下载前先全盘读一遍卡死在 0%；
//! - 真正按 `Accept.resume_offset` 或 `requested_resume_offset` 执行 `file.seek()` 断点续传；
//! - 边流式发送 `Chunk` 边增量计算全量 BLAKE3 并写入尾包 `Complete.blake3_hash`。
//!
//! @author kongweiguang

use std::{
    io::SeekFrom,
    path::{Component, Path, PathBuf},
};

use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_domain::TransferId;
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use tokio_util::sync::CancellationToken;

use crate::{
    bulk_handler::STREAMING_FILE_CHUNK_BYTES, file_transfer_io::send_file_reject,
    streaming_blake3::StreamingBlake3Hasher,
};

/// 响应主控端 `DownloadRequest`：零预读下发 `Offer`、真实 `seek()` 断点续传并在尾包 `Complete` 返回全量 BLAKE3。
pub(crate) async fn send_file_for_download_request(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    remote_path: String,
    requested_resume_offset: u64,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let (source_path, file_name, mut file, total_bytes) =
        match open_validated_download_source(&remote_path).await {
            Ok(opened) => opened,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path: remote_path.trim().to_owned(),
            total_bytes,
            chunk_size: STREAMING_FILE_CHUNK_BYTES as u32,
            blake3_hash: [0u8; 32],
        }))
        .await?;

    let accept_offset = match tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("下载任务因会话结束被取消".to_owned())),
        res = stream.recv_frame() => res?,
    } {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: id,
            resume_offset,
        })) if id == transfer_id => {
            if resume_offset > total_bytes {
                let reason = format!(
                    "下载续传偏移超出文件总长度：offset={resume_offset}，total={total_bytes}"
                );
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::Transport(reason));
            }
            resume_offset
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            return Err(AppError::PermissionDenied(reason));
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
            return Err(AppError::Cancelled(reason));
        }
        other => {
            return Err(AppError::Transport(format!(
                "等待下载 Accept 失败，收到 {other:?}"
            )));
        }
    };

    let start_offset = if accept_offset > 0 {
        accept_offset
    } else if requested_resume_offset <= total_bytes {
        requested_resume_offset
    } else {
        0
    };

    let mut resume_full_hash_task = None;
    let mut inline_hasher = StreamingBlake3Hasher::new();
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))
            .await
            .map_err(|err| AppError::Storage(format!("定位下载续传偏移失败：{err}")))?;
        let path_for_hash = source_path.clone();
        let cancel_for_hash = cancel.clone();
        resume_full_hash_task = Some(tokio::spawn(async move {
            compute_file_blake3_streaming(&path_for_hash, &cancel_for_hash).await
        }));
    }

    let mut offset = start_offset;
    let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
    while offset < total_bytes {
        if cancel.is_cancelled() {
            if let Some(h) = resume_full_hash_task {
                h.abort();
            }
            return Err(AppError::Cancelled(
                "下载分块发送因会话结束被取消".to_owned(),
            ));
        }
        let read_len = file
            .read(&mut buf)
            .await
            .map_err(|err| AppError::Storage(format!("流式读取待下载文件失败：{err}")))?;
        if read_len == 0 {
            if let Some(h) = resume_full_hash_task {
                h.abort();
            }
            let reason =
                format!("待下载文件在发送期间被截断：期望 {total_bytes}，实际读取 {offset}");
            send_file_reject(stream, transfer_id, reason.clone()).await;
            return Err(AppError::Storage(reason));
        }
        if resume_full_hash_task.is_none() {
            inline_hasher.update(&buf[..read_len]);
        }
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data: buf[..read_len].to_vec(),
            }))
            .await?;
        offset = offset.saturating_add(read_len as u64);
    }

    let blake3_hash = match resume_full_hash_task {
        Some(handle) => match handle.await {
            Ok(Ok(hash)) => hash,
            Ok(Err(err)) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
            Err(err) => {
                let reason = format!("计算续传文件完整 BLAKE3 任务异常：{err}");
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::Internal(reason));
            }
        },
        None => inline_hasher.finalize(),
    };

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id,
            blake3_hash,
        }))
        .await?;

    tokio::select! {
        _ = cancel.cancelled() => Err(AppError::Cancelled("等待下载 Ack 因会话结束被取消".to_owned())),
        res = stream.recv_frame() => match res? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
                transfer_id: id, ..
            })) if id == transfer_id => Ok(source_path),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::Transport(reason))
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. })) => {
                Err(AppError::Cancelled(reason))
            }
            other => Err(AppError::Transport(format!(
                "等待下载最终 Ack 失败，收到 {other:?}"
            ))),
        },
    }
}

/// 校验下载源路径安全且为普通可读文件，返回路径、安全文件名、文件句柄与总字节数。
async fn open_validated_download_source(
    remote_path: &str,
) -> Result<(PathBuf, String, File, u64), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty() {
        return Err(AppError::PermissionDenied(
            "下载文件路径不能为空".to_owned(),
        ));
    }
    let source_path = PathBuf::from(trimmed);
    if source_path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(AppError::PermissionDenied(format!(
            "下载路径包含非法相对回溯组件：{trimmed}"
        )));
    }
    let meta = match tokio::fs::metadata(&source_path).await {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            return Err(AppError::PermissionDenied(format!(
                "目标路径不是普通文件，无法直接下载：{trimmed}"
            )));
        }
        Err(err) => {
            return Err(AppError::NotFound(format!(
                "无法访问待下载文件 {trimmed}：{err}"
            )));
        }
    };
    let file_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| AppError::PermissionDenied(format!("无法提取待下载文件名：{trimmed}")))?;
    let file = File::open(&source_path)
        .await
        .map_err(|err| AppError::Storage(format!("打开待下载文件失败：{err}")))?;
    Ok((source_path, file_name, file, meta.len()))
}

/// 以恒定 64 KiB 缓冲流式计算本地文件完整 BLAKE3 摘要（仅非零续传时并发补算全量哈希）。
async fn compute_file_blake3_streaming(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AppError> {
    let mut file = File::open(path)
        .await
        .map_err(|err| AppError::Storage(format!("打开文件计算 BLAKE3 失败：{err}")))?;
    let mut hasher = StreamingBlake3Hasher::new();
    let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
    loop {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled("计算文件 BLAKE3 摘要被取消".to_owned()));
        }
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| AppError::Storage(format!("读取文件计算 BLAKE3 失败：{err}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}
