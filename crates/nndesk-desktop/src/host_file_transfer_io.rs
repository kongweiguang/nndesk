//! 桌面内嵌被控端 Plane 3 双向 64 KiB 流式文件传输引擎：
//! - 上传（主控端 → 被控端）：尊重 `Offer.remote_path` 目标目录，支持 `.{transfer_id}.nndesk.part`
//!   真实断点续传与增量 BLAKE3 校验，校验通过后原子重命名落盘并回发 `Ack`；
//! - 下载（被控端 → 主控端）：响应 `DownloadRequest`，流式计算 BLAKE3 后执行 `Offer -> Accept -> Chunk -> Complete -> Ack`；
//! - 全链路恒定 64 KiB 堆缓冲，杜绝 GB 级大文件整包载入内存导致的 OOM。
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
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
};
use tokio_util::sync::CancellationToken;

use crate::host_bulk::{STREAMING_FILE_CHUNK_BYTES, sanitize_safe_file_name};

/// 上传 `Offer` 帧解析出的核心传输元数据。
pub(crate) struct IncomingFileOffer {
    pub(crate) transfer_id: TransferId,
    pub(crate) file_name: String,
    pub(crate) remote_path: String,
    pub(crate) total_bytes: u64,
    pub(crate) blake3_hash: [u8; 32],
}

/// 根据 `Offer.remote_path`、已清洗文件名与默认下载目录解析实际落盘目录与目标路径；
/// 显式拦截包含 `..` 的路径穿越，传统 `/incoming/` 占位路径自动回落至 `download_dir`。
pub fn resolve_upload_target_path(
    remote_path: &str,
    safe_name: &str,
    download_dir: &Path,
) -> Result<(PathBuf, PathBuf), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
    {
        return Ok((download_dir.to_path_buf(), download_dir.join(safe_name)));
    }

    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(AppError::PermissionDenied(format!(
            "上传目标路径包含非法相对回溯组件：{trimmed}"
        )));
    }

    if candidate.is_dir() {
        let dest_dir = candidate.to_path_buf();
        let dest_path = dest_dir.join(safe_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "目标文件路径越出指定目录：{safe_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    if candidate.is_absolute()
        && let Some(parent) = candidate.parent()
        && parent.is_dir()
    {
        let leaf_name = candidate
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|raw| sanitize_safe_file_name(raw).ok())
            .unwrap_or_else(|| safe_name.to_owned());
        let dest_dir = parent.to_path_buf();
        let dest_path = dest_dir.join(&leaf_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "目标文件路径越出父目录：{leaf_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    Ok((download_dir.to_path_buf(), download_dir.join(safe_name)))
}

/// 分流处理单条 `BulkChannelKind::FileTransfer` 流：根据首帧区分上传（`Offer`）或下载（`DownloadRequest`）。
pub(crate) async fn dispatch_file_transfer_stream(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let first_frame = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("会话已取消".to_owned())),
        res = stream.recv_frame() => res?,
    };

    match first_frame {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path,
            total_bytes,
            blake3_hash,
            ..
        })) => {
            receive_file_from_offer(
                stream,
                download_dir,
                IncomingFileOffer {
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    blake3_hash,
                },
                cancel,
            )
            .await
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest {
            transfer_id,
            remote_path,
            resume_offset,
        })) => {
            send_file_for_download_request(stream, transfer_id, remote_path, resume_offset, cancel)
                .await
        }
        other => Err(AppError::Transport(format!(
            "期望 FileTransferFrame::Offer 或 DownloadRequest，收到 {other:?}"
        ))),
    }
}

/// 64 KiB 分块流式接收上传文件：尊重 `Offer.remote_path`、支持 `.{transfer_id}.nndesk.part` 断点续传与增量 BLAKE3 校验。
pub(crate) async fn receive_file_from_offer(
    stream: &dyn BulkStream,
    download_dir: &Path,
    offer: IncomingFileOffer,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let transfer_id = offer.transfer_id;
    let total_bytes = offer.total_bytes;
    let expected_hash = offer.blake3_hash;

    let safe_name = match sanitize_safe_file_name(&offer.file_name) {
        Ok(name) => name,
        Err(err) => {
            send_file_reject(stream, transfer_id, err.to_string()).await;
            return Err(err);
        }
    };
    let (dest_dir, dest_path) =
        match resolve_upload_target_path(&offer.remote_path, &safe_name, download_dir) {
            Ok(resolved) => resolved,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    if let Err(err) = tokio::fs::create_dir_all(&dest_dir).await {
        let reason = format!("创建目标接收目录失败：{err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    let part_path = dest_dir.join(format!(".{}.nndesk.part", transfer_id.0));
    let (file, resume_offset, mut hasher) =
        match prepare_part_file_for_resume(&part_path, total_bytes, &cancel).await {
            Ok(prepared) => prepared,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    let mut writer = BufWriter::with_capacity(STREAMING_FILE_CHUNK_BYTES, file);

    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        }))
        .await
    {
        drop(writer);
        if resume_offset == 0 {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        return Err(err);
    }

    let mut received_bytes = resume_offset;
    let mut keep_part_for_resume = false;
    let outcome: Result<(), AppError> = loop {
        let next_frame = tokio::select! {
            _ = cancel.cancelled() => {
                keep_part_for_resume = received_bytes > 0;
                break Err(AppError::Cancelled("文件接收因会话结束被取消".to_owned()));
            }
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    keep_part_for_resume = received_bytes > 0;
                    break Err(AppError::Transport("文件传输流在完成前意外中断".to_owned()));
                }
                Err(err) => {
                    keep_part_for_resume = received_bytes > 0;
                    break Err(err);
                }
            }
        };

        match next_frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            }) if id == transfer_id => {
                let end_offset = offset.checked_add(data.len() as u64);
                if offset != received_bytes || end_offset.is_none_or(|end| end > total_bytes) {
                    let reason = "收到乱序或超出声明总长度的非法文件分块".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                for piece in data.chunks(STREAMING_FILE_CHUNK_BYTES) {
                    if let Err(err) = writer.write_all(piece).await {
                        let reason = format!("流式写入临时文件失败：{err}");
                        send_file_reject(stream, transfer_id, reason.clone()).await;
                        return finalize_failed_upload(
                            writer,
                            &part_path,
                            false,
                            AppError::Storage(reason),
                        )
                        .await;
                    }
                    hasher.update(piece);
                }
                received_bytes = end_offset.expect("checked end offset");
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: id,
                blake3_hash: complete_hash,
            }) if id == transfer_id => {
                if received_bytes != total_bytes {
                    let reason =
                        format!("接收文件字节数不完整：期望 {total_bytes}，实际 {received_bytes}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                let actual_hash = *hasher.finalize().as_bytes();
                if actual_hash != expected_hash || complete_hash != expected_hash {
                    let reason = "接收文件增量 BLAKE3 完整性校验不匹配".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                }
                if let Err(err) = writer.flush().await {
                    let reason = format!("冲刷接收文件缓冲失败：{err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                if let Err(err) = writer.get_ref().sync_data().await {
                    let reason = format!("同步接收文件至磁盘失败：{err}");
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Storage(reason));
                }
                break Ok(());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                keep_part_for_resume = received_bytes > 0;
                break Err(AppError::Cancelled(reason));
            }
            other => {
                let reason = format!("收到非预期文件传输帧：{other:?}");
                send_file_reject(stream, transfer_id, reason.clone()).await;
                break Err(AppError::Transport(reason));
            }
        }
    };

    if let Err(err) = outcome {
        return finalize_failed_upload(writer, &part_path, keep_part_for_resume, err).await;
    }

    // Windows 要求先释放文件句柄再执行原子重命名。
    drop(writer);
    if let Err(err) = tokio::fs::rename(&part_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        let reason = format!("原子重命名接收文件失败：{err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset: total_bytes,
        }))
        .await?;
    Ok(dest_path)
}

/// 统一收尾失败或中断的上传流：按需冲刷保留 `.part` 供断点续传，或清理损坏临时文件。
async fn finalize_failed_upload(
    mut writer: BufWriter<File>,
    part_path: &Path,
    keep_part: bool,
    err: AppError,
) -> Result<PathBuf, AppError> {
    if keep_part {
        let _ = writer.flush().await;
    }
    drop(writer);
    if !keep_part {
        let _ = tokio::fs::remove_file(part_path).await;
    }
    Err(err)
}

/// 响应主控端 `DownloadRequest`：校验普通文件、64 KiB 流式计算 BLAKE3 后回传 `Offer -> Chunk -> Complete`。
pub(crate) async fn send_file_for_download_request(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    remote_path: String,
    _requested_resume_offset: u64,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty() {
        let reason = "下载文件路径不能为空".to_owned();
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::PermissionDenied(reason));
    }

    let source_path = PathBuf::from(trimmed);
    if source_path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        let reason = format!("下载路径包含非法相对回溯组件：{trimmed}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::PermissionDenied(reason));
    }

    let meta = match tokio::fs::metadata(&source_path).await {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            let reason = format!("目标路径不是普通文件，无法直接下载：{trimmed}");
            send_file_reject(stream, transfer_id, reason.clone()).await;
            return Err(AppError::PermissionDenied(reason));
        }
        Err(err) => {
            let reason = format!("无法访问待下载文件 {trimmed}：{err}");
            send_file_reject(stream, transfer_id, reason.clone()).await;
            return Err(AppError::NotFound(reason));
        }
    };
    let Some(file_name) = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
    else {
        let reason = format!("无法提取待下载文件名：{trimmed}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::PermissionDenied(reason));
    };

    let total_bytes = meta.len();
    let blake3_hash = match compute_file_blake3_streaming(&source_path, &cancel).await {
        Ok(hash) => hash,
        Err(err) => {
            send_file_reject(stream, transfer_id, err.to_string()).await;
            return Err(err);
        }
    };

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            remote_path: trimmed.to_owned(),
            total_bytes,
            chunk_size: STREAMING_FILE_CHUNK_BYTES as u32,
            blake3_hash,
        }))
        .await?;

    let start_offset = match tokio::select! {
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

    let mut file = File::open(&source_path)
        .await
        .map_err(|err| AppError::Storage(format!("打开待下载文件失败：{err}")))?;
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))
            .await
            .map_err(|err| AppError::Storage(format!("定位下载续传偏移失败：{err}")))?;
    }

    let mut offset = start_offset;
    let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
    while offset < total_bytes {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled(
                "下载分块发送因会话结束被取消".to_owned(),
            ));
        }
        let read_len = file
            .read(&mut buf)
            .await
            .map_err(|err| AppError::Storage(format!("流式读取待下载文件失败：{err}")))?;
        if read_len == 0 {
            let reason =
                format!("待下载文件在发送期间被截断：期望 {total_bytes}，实际读取 {offset}");
            send_file_reject(stream, transfer_id, reason.clone()).await;
            return Err(AppError::Storage(reason));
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

/// 准备 `.{transfer_id}.nndesk.part` 临时文件：存在有效前缀时按 64 KiB 重算前缀 BLAKE3 并定位到末尾实现断点续传。
async fn prepare_part_file_for_resume(
    part_path: &Path,
    total_bytes: u64,
    cancel: &CancellationToken,
) -> Result<(File, u64, blake3::Hasher), AppError> {
    let mut hasher = blake3::Hasher::new();
    if let Ok(meta) = tokio::fs::metadata(part_path).await
        && meta.is_file()
        && meta.len() > 0
        && meta.len() <= total_bytes
    {
        let existing_len = meta.len();
        let mut existing = File::open(part_path)
            .await
            .map_err(|err| AppError::Storage(format!("打开续传临时文件失败：{err}")))?;
        let mut buf = vec![0u8; STREAMING_FILE_CHUNK_BYTES];
        let mut hashed = 0u64;
        while hashed < existing_len {
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled("计算续传前缀哈希被取消".to_owned()));
            }
            let n = existing
                .read(&mut buf)
                .await
                .map_err(|err| AppError::Storage(format!("读取续传临时文件失败：{err}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed = hashed.saturating_add(n as u64);
        }
        drop(existing);

        if hashed == existing_len {
            let mut file = OpenOptions::new()
                .write(true)
                .open(part_path)
                .await
                .map_err(|err| AppError::Storage(format!("打开续传临时文件写入失败：{err}")))?;
            file.seek(SeekFrom::Start(existing_len))
                .await
                .map_err(|err| AppError::Storage(format!("定位续传写入偏移失败：{err}")))?;
            return Ok((file, existing_len, hasher));
        }
        hasher = blake3::Hasher::new();
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|err| AppError::Storage(format!("创建流式接收临时文件失败：{err}")))?;
    Ok((file, 0, hasher))
}

/// 以恒定 64 KiB 缓冲流式计算本地文件完整 BLAKE3 摘要。
async fn compute_file_blake3_streaming(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<[u8; 32], AppError> {
    let mut file = File::open(path)
        .await
        .map_err(|err| AppError::Storage(format!("打开文件计算 BLAKE3 失败：{err}")))?;
    let mut hasher = blake3::Hasher::new();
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
    Ok(*hasher.finalize().as_bytes())
}

/// 尽力向对端回发 `FileTransferFrame::Reject`，避免对端长时间等待。
pub(crate) async fn send_file_reject(
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    reason: String,
) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason,
        }))
        .await;
}
