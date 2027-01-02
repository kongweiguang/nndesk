//! 桌面内嵌被控端 Plane 3 双向 64 KiB 流式文件传输分流入口（薄适配层）。
//!
//! 设计原因：上传接收、断点续传、增量 BLAKE3 校验与下载回传已统一收口至
//! `nndesk-host-runtime::file_transfer_io`；本文件仅保留桌面端 `StreamRangeRequest`
//! 虚拟剪贴板桥接分流与既有模块导出兼容。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
pub use nndesk_host_runtime::file_transfer_io::{
    DropTargetDirResolver, IncomingFileOffer, parse_drop_target_remote_path,
    receive_file_from_offer_with_resolver, resolve_upload_target_path,
    send_file_for_download_request, send_file_for_download_request_with_guard, send_file_reject,
};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use tokio_util::sync::CancellationToken;

/// 分流处理单条 `BulkChannelKind::FileTransfer` 流（无显式文件守卫兼容入口）。
pub(crate) async fn dispatch_file_transfer_stream(
    stream: &dyn BulkStream,
    download_dir: &Path,
    drop_target_resolver: Option<DropTargetDirResolver>,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_full(
        stream,
        download_dir,
        drop_target_resolver,
        None,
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
            receive_file_from_offer_with_resolver(
                stream,
                download_dir,
                drop_target_resolver,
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
