//! 无头被控端 Plane 3 双向 64 KiB 流式文件传输引擎（分流入口与目标路径解析）：
//! - 上传（主控端 → 被控端）：委派 `upload` 子模块执行断点续传与增量 BLAKE3 校验；
//! - 下载（被控端 → 主控端）：委派 `file_transfer_download` 执行零预读断点续传与尾包 BLAKE3。
//!
//! @author kongweiguang

#[path = "../file_transfer_download.rs"]
mod download;
mod upload;

use std::path::{Component, Path, PathBuf};

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio_util::sync::CancellationToken;

pub use download::{send_file_for_download_request, send_file_for_download_request_with_guard};
pub(crate) use upload::receive_file_from_offer;
pub use upload::{DropTargetDirResolver, receive_file_from_offer_with_resolver};

use crate::bulk_handler::sanitize_safe_file_name;

/// 上传 `Offer` 帧提取出的关键元数据。
pub struct IncomingFileOffer {
    pub transfer_id: TransferId,
    pub file_name: String,
    pub remote_path: String,
    pub total_bytes: u64,
    pub blake3_hash: [u8; 32],
}

/// 剥离 Windows `canonicalize()` 产生的 `\\?\` / `\\?\UNC\` 扩展路径前缀，便于展示与复制。
pub fn format_resolved_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_owned()
    } else {
        raw.into_owned()
    }
}

/// 解析由主控端拖放画布生成的向后兼容落点标记 `/@drop/{display_id}/{x_norm}/{y_norm}[/@rel/{rel_subpath}]`。
///
/// 设计原因：完全复用现有 `Offer.remote_path: String` 线缆字段，老版本被控端自动回落默认接收目录，
/// 新版本无头被控端据此定位落点处资源管理器文件夹或桌面，与桌面内嵌被控端保持一致。
pub fn parse_drop_target_remote_path(remote_path: &str) -> Option<(u16, u16, u16)> {
    let trimmed = remote_path.trim();
    let rest = trimmed.strip_prefix("/@drop/")?;
    let mut parts = rest.split('/');
    let display_id = parts.next()?.parse::<u16>().ok()?;
    let x_norm = parts.next()?.parse::<u16>().ok()?;
    let y_norm = parts.next()?.parse::<u16>().ok()?;
    Some((display_id, x_norm, y_norm))
}

/// 根据 `Offer.remote_path`、清洗后文件名与默认下载目录解析目标落盘目录与最终文件路径；
/// 拦截任何含 `..` 的路径穿越，传统 `/incoming/` 与 `/@drop/` 占位路径自动回落至指定 `download_dir`。
pub fn resolve_upload_target_path(
    remote_path: &str,
    safe_name: &str,
    download_dir: &Path,
) -> Result<(PathBuf, PathBuf), AppError> {
    let trimmed = remote_path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
        || trimmed == "/incoming"
        || trimmed.starts_with("/@drop/")
    {
        let mut dest_dir = download_dir.to_path_buf();
        if let Some((_, raw_rel)) = trimmed.split_once("/@rel/") {
            for seg in raw_rel.split('/') {
                if seg.is_empty() {
                    continue;
                }
                let safe_seg = sanitize_safe_file_name(seg)?;
                dest_dir.push(safe_seg);
            }
        }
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
        .any(|comp| matches!(comp, Component::ParentDir))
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

/// 分流单条 `BulkChannelKind::FileTransfer` 子流（无显式文件守卫兼容入口）。
pub(crate) async fn dispatch_file_transfer_stream(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_with_shelf(stream, download_dir, None, None, false, cancel).await
}

/// 分流单条 `BulkChannelKind::FileTransfer` 子流：支持上传 `Offer`、旧版下载 `DownloadRequest` 与双向虚拟剪贴板 `StreamRangeRequest`。
pub(crate) async fn dispatch_file_transfer_stream_with_shelf(
    stream: &dyn BulkStream,
    download_dir: &Path,
    file_guard: Option<&HostFileAccessGuard>,
    shelf_ctx: Option<(&FileTransferService, &VirtualClipboardShelf)>,
    report_resolved_path: bool,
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
                file_guard,
                IncomingFileOffer {
                    transfer_id,
                    file_name,
                    remote_path,
                    total_bytes,
                    blake3_hash,
                },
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
                let reason = "当前会话未启用双向虚拟文件剪贴板窗口拉流服务".to_owned();
                send_file_reject(stream, transfer_id, reason.clone()).await;
                return Err(AppError::PermissionDenied(reason));
            };
            crate::session_vclip_bridge::serve_stream_range_request_with_cancel(
                file_transfer,
                shelf,
                stream,
                transfer_id,
                remote_path,
                (offset, max_bytes),
                cancel,
            )
            .await
        }
        other => Err(AppError::Transport(format!(
            "期望 FileTransferFrame::Offer、DownloadRequest 或 StreamRangeRequest，收到 {other:?}"
        ))),
    }
}

/// 尽力向对端回发 `FileTransferFrame::Reject`，避免对端长时间等待确认。
pub async fn send_file_reject(stream: &dyn BulkStream, transfer_id: TransferId, reason: String) {
    let _ = stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
            transfer_id,
            reason,
        }))
        .await;
}
