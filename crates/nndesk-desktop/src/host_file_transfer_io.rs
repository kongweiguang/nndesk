//! 桌面内嵌被控端 Plane 3 双向 64 KiB 流式文件传输引擎（分流入口与流式上传接收）：
//! - 上传（主控端 → 被控端）：尊重 `Offer.remote_path` 目标目录，支持 `.{transfer_id}.nndesk.part`
//!   真实断点续传与增量 BLAKE3 校验，校验通过后原子重命名落盘并回发 `Ack`；
//! - 下载（被控端 → 主控端）：委派 `host_file_transfer_download` 执行零预读断点续传与尾包 BLAKE3。
//!
//! @author kongweiguang

#[path = "host_file_transfer_download.rs"]
mod download;
#[path = "host_file_transfer_resume.rs"]
mod resume;

use std::path::{Component, Path, PathBuf};

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::{FileAccessOperation, HostFileAccessGuard};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

pub(crate) use download::send_file_reject;
pub use download::{send_file_for_download_request, send_file_for_download_request_with_guard};
use resume::{finalize_failed_upload, prepare_part_file_for_resume};

use crate::host_bulk::{
    DropTargetDirResolver, STREAMING_FILE_CHUNK_BYTES, sanitize_safe_file_name,
};

/// 解析由主控端拖放画布生成的向后兼容落点标记 `/@drop/{display_id}/{x_norm}/{y_norm}[/@rel/{rel_subpath}]`。
///
/// 设计原因：完全复用现有 `Offer.remote_path: String` 线缆字段，老版本被控端收到后自动回落默认接收目录，
/// 新版本被控端据此定位落点处资源管理器文件夹或桌面，实现零协议破坏的“拖到哪放哪”。
pub fn parse_drop_target_remote_path(remote_path: &str) -> Option<(u16, u16, u16)> {
    let trimmed = remote_path.trim();
    let rest = trimmed.strip_prefix("/@drop/")?;
    let mut parts = rest.split('/');
    let display_id = parts.next()?.parse::<u16>().ok()?;
    let x_norm = parts.next()?.parse::<u16>().ok()?;
    let y_norm = parts.next()?.parse::<u16>().ok()?;
    Some((display_id, x_norm, y_norm))
}

/// 从 `/@drop/.../@rel/{rel_subpath}` 或 `/incoming/@rel/{rel_subpath}` 提取并严格校验相对子目录段。
///
/// 每一级子目录名均须通过 `sanitize_safe_file_name`，彻底拦截 `..`、盘符前缀、ADS 冒号与系统保留设备名。
fn extract_safe_marker_relative_subdir(trimmed: &str) -> Result<Option<PathBuf>, AppError> {
    let Some((_, raw_rel)) = trimmed.split_once("/@rel/") else {
        return Ok(None);
    };
    let mut rel_path = PathBuf::new();
    for seg in raw_rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        let safe_seg = sanitize_safe_file_name(seg)?;
        rel_path.push(safe_seg);
    }
    if rel_path.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(rel_path))
    }
}

/// 上传 `Offer` 帧解析出的核心传输元数据。
pub(crate) struct IncomingFileOffer {
    pub(crate) transfer_id: TransferId,
    pub(crate) file_name: String,
    pub(crate) remote_path: String,
    pub(crate) total_bytes: u64,
    pub(crate) blake3_hash: [u8; 32],
}

/// 根据 `Offer.remote_path`、已清洗文件名与默认下载目录解析实际落盘目录与目标路径；
/// 显式拦截包含 `..` 的路径穿越，传统 `/incoming/` 与 `/@drop/` 标记自动回落至 `download_dir`。
pub fn resolve_upload_target_path(
    remote_path: &str,
    safe_name: &str,
    download_dir: &Path,
) -> Result<(PathBuf, PathBuf), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty()
        || trimmed == "/incoming"
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
        || trimmed.starts_with("/@drop/")
    {
        let dest_dir = match extract_safe_marker_relative_subdir(trimmed)? {
            Some(rel_sub) => download_dir.join(rel_sub),
            None => download_dir.to_path_buf(),
        };
        let dest_path = dest_dir.join(safe_name);
        if dest_path.parent() != Some(dest_dir.as_path()) {
            return Err(AppError::PermissionDenied(format!(
                "目标文件路径越出接收目录：{safe_name}"
            )));
        }
        return Ok((dest_dir, dest_path));
    }

    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(AppError::PermissionDenied(format!(
            "上传目标路径包含非法相对回溯组件：{trimmed}"
        )));
    }
    if candidate.is_absolute() && candidate.is_dir() {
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

/// 分流处理单条 `BulkChannelKind::FileTransfer` 流（无显式文件守卫兼容入口）。
pub(crate) async fn dispatch_file_transfer_stream(
    stream: &dyn BulkStream,
    download_dir: &Path,
    drop_target_resolver: Option<DropTargetDirResolver>,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_with_guard(
        stream,
        download_dir,
        drop_target_resolver,
        None,
        cancel,
    )
    .await
}

/// 分流处理单条 `BulkChannelKind::FileTransfer` 流：强制通过 `HostFileAccessGuard` 校验上传/下载路径边界。
pub(crate) async fn dispatch_file_transfer_stream_with_guard(
    stream: &dyn BulkStream,
    download_dir: &Path,
    drop_target_resolver: Option<DropTargetDirResolver>,
    file_guard: Option<&HostFileAccessGuard>,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_full(
        stream,
        download_dir,
        drop_target_resolver,
        file_guard,
        None,
        false,
        cancel,
    )
    .await
}

/// 分流处理单条 `BulkChannelKind::FileTransfer` 流（支持 `Offer`、`DownloadRequest` 与 `8 MiB` 窗口 `StreamRangeRequest`）。
pub(crate) async fn dispatch_file_transfer_stream_full(
    stream: &dyn BulkStream,
    download_dir: &Path,
    drop_target_resolver: Option<DropTargetDirResolver>,
    file_guard: Option<&HostFileAccessGuard>,
    shelf_ctx: Option<(&FileTransferService, &VirtualClipboardShelf)>,
    report_resolved_path: bool,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let _ = dispatch_file_transfer_stream;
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
            let offer = IncomingFileOffer {
                transfer_id,
                file_name,
                remote_path,
                total_bytes,
                blake3_hash,
            };
            receive_file_from_offer(
                stream,
                download_dir,
                drop_target_resolver,
                file_guard,
                offer,
                report_resolved_path,
                cancel,
            )
            .await
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest {
            transfer_id,
            remote_path,
            resume_offset,
        })) => {
            send_file_for_download_request_with_guard(
                stream,
                transfer_id,
                remote_path,
                resume_offset,
                file_guard,
                cancel,
            )
            .await
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
            transfer_id,
            remote_path,
            offset,
            max_bytes,
        })) => {
            let Some((file_transfer, shelf)) = shelf_ctx else {
                let reason = "当前会话未挂载虚拟剪贴板文件货架".to_owned();
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::PermissionDenied(reason));
            };
            let cancel_rx = crate::virtual_clip_bridge::bridge_cancel_token_to_watch(cancel);
            file_transfer
                .serve_shelf_stream_range_request(
                    shelf,
                    stream,
                    transfer_id,
                    remote_path,
                    (offset, max_bytes),
                    Some(cancel_rx),
                )
                .await?;
            Ok(PathBuf::new())
        }
        other => Err(AppError::Transport(format!(
            "期望 FileTransferFrame::Offer、DownloadRequest 或 StreamRangeRequest，收到 {other:?}"
        ))),
    }
}

/// 64 KiB 分块流式接收上传文件：经 `HostFileAccessGuard` 校验落盘路径不触碰密钥库/系统目录且无符号链接越界。
pub(crate) async fn receive_file_from_offer(
    stream: &dyn BulkStream,
    download_dir: &Path,
    drop_target_resolver: Option<DropTargetDirResolver>,
    file_guard: Option<&HostFileAccessGuard>,
    offer: IncomingFileOffer,
    report_resolved_path: bool,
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
    let effective_download_dir = match (
        parse_drop_target_remote_path(&offer.remote_path),
        drop_target_resolver,
    ) {
        (Some((display_id, x_norm, y_norm)), Some(resolver)) => {
            let fallback = download_dir.to_path_buf();
            tokio::task::spawn_blocking(move || resolver(display_id, x_norm, y_norm, &fallback))
                .await
                .unwrap_or_else(|_| download_dir.to_path_buf())
        }
        _ => download_dir.to_path_buf(),
    };
    // 鉴权前置：对非内部标记的显式绝对路径或 UNC/双斜杠路径，先经 `HostFileAccessGuard` 校验边界，再进入 `resolve_upload_target_path` 探测 `is_dir()`。
    let trimmed_remote = offer.remote_path.trim();
    if let Some(guard) = file_guard
        && !trimmed_remote.is_empty()
        && !trimmed_remote.starts_with("/incoming/")
        && !trimmed_remote.starts_with("\\incoming\\")
        && trimmed_remote != "/incoming"
        && !trimmed_remote.starts_with("/@drop/")
    {
        let raw_candidate = Path::new(trimmed_remote);
        if (raw_candidate.is_absolute()
            || trimmed_remote.starts_with(r"\\")
            || trimmed_remote.starts_with("//"))
            && let Err(err) = guard.authorize(raw_candidate, FileAccessOperation::WriteUpload)
        {
            let app_err = AppError::from(err);
            send_file_reject(stream, transfer_id, app_err.to_string()).await;
            return Err(app_err);
        }
    }
    let (mut dest_dir, mut dest_path) =
        match resolve_upload_target_path(&offer.remote_path, &safe_name, &effective_download_dir) {
            Ok(resolved) => resolved,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    if let Some(guard) = file_guard {
        match guard.authorize(&dest_path, FileAccessOperation::WriteUpload) {
            Ok(canonical) => {
                if let Some(parent) = canonical.parent() {
                    dest_dir = parent.to_path_buf();
                }
                dest_path = canonical;
            }
            Err(err) => {
                let app_err = AppError::from(err);
                send_file_reject(stream, transfer_id, app_err.to_string()).await;
                return Err(app_err);
            }
        }
    }
    if let Err(err) = tokio::fs::create_dir_all(&dest_dir).await {
        let reason = format!("创建目标接收目录失败：{err}");
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::Storage(reason));
    }

    let part_path = dest_dir.join(format!(".{}.nndesk.part", transfer_id.0));
    if let Ok(meta) = tokio::fs::symlink_metadata(&part_path).await
        && meta.file_type().is_symlink()
    {
        let reason = "临时传输文件为符号链接，已拒绝覆盖写入".to_owned();
        send_file_reject(stream, transfer_id, reason.clone()).await;
        return Err(AppError::PermissionDenied(reason));
    }
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(&part_path, FileAccessOperation::WriteUpload)
    {
        let app_err = AppError::from(err);
        send_file_reject(stream, transfer_id, app_err.to_string()).await;
        return Err(app_err);
    }
    let (file, resume_offset, mut hasher) =
        match prepare_part_file_for_resume(&part_path, total_bytes, &cancel).await {
            Ok(prepared) => prepared,
            Err(err) => {
                send_file_reject(stream, transfer_id, err.to_string()).await;
                return Err(err);
            }
        };
    let mut writer = BufWriter::with_capacity(STREAMING_FILE_CHUNK_BYTES, file);

    let accept_frame = if report_resolved_path {
        let raw = dest_path.to_string_lossy();
        let resolved_path = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            stripped.to_owned()
        } else {
            raw.into_owned()
        };
        FileTransferFrame::AcceptWithPath {
            transfer_id,
            resume_offset,
            resolved_path,
        }
    } else {
        FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        }
    };
    if let Err(err) = stream
        .send_frame(&BulkFrame::FileTransfer(accept_frame))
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
                let Some(next_received) = offset.checked_add(data.len() as u64) else {
                    let reason = "收到乱序或超出声明总长度的非法文件分块".to_owned();
                    send_file_reject(stream, transfer_id, reason.clone()).await;
                    break Err(AppError::Transport(reason));
                };
                if offset != received_bytes || next_received > total_bytes {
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
                received_bytes = next_received;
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
                let offer_matches = expected_hash == [0u8; 32] || actual_hash == expected_hash;
                if !offer_matches || actual_hash != complete_hash {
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
