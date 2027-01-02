//! 文件传输断点下载重试、上传队列预注册与拖入目录递归展开（`transfer_enqueue` 子模块）。
//!
//! @author kongweiguang

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::Utc;
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferTask, TransferTaskSpec, TransportPathKind,
};
use nndesk_ui::TransferProgressItem;

use super::super::{RetryTarget, STREAMING_UPLOAD_CHUNK_BYTES, TransferManager};
use super::PreparedWorkQueue;
use crate::file_browser_client::{join_remote_path, remote_path_basename};

impl TransferManager {
    /// 复用原 `transfer_id` 原地重试单个远端文件下载，自动续接已有 `.{transfer_id}.nndesk.part` 断点文件。
    pub fn retry_download_with_id(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        transfer_id: TransferId,
        target: RetryTarget,
        local_dir: String,
    ) -> Option<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        let endpoint_id = target.endpoint_id.clone();
        self.enqueue_retry_download_with_id(
            runtime_handle,
            transfer_id,
            target,
            local_dir,
            path_kind,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// 零阻塞入队重试单个下载任务（保持原 `transfer_id` 以续传已有 `.part` 临时文件）。
    pub fn enqueue_retry_download_with_id<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transfer_id: TransferId,
        target: RetryTarget,
        local_dir: String,
        initial_path_kind: TransportPathKind,
        resolve_transport: Fut,
    ) -> Option<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let base =
            remote_path_basename(&target.remote_path).unwrap_or_else(|| "download.bin".to_owned());
        let local_preview = Path::new(&local_dir)
            .join(&base)
            .to_string_lossy()
            .into_owned();
        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Download,
                file_name: base,
                local_path: local_preview,
                remote_path: target.remote_path.clone(),
                total_bytes: 0,
                chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                expected_blake3: None,
            },
            Utc::now(),
        )
        .ok()?;
        task.id = transfer_id;
        let ctrl = self.register_tracked_task(
            task.clone(),
            target.device_id,
            target.endpoint_id.clone(),
            Some(local_dir.clone()),
            initial_path_kind,
        );
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind: initial_path_kind,
        };
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            match resolve_transport.await {
                Ok((transport, endpoint_id)) => {
                    mgr.run_single_download(
                        transport,
                        target.device_id,
                        endpoint_id,
                        target.remote_path,
                        PathBuf::from(&local_dir),
                        Some((transfer_id, ctrl)),
                    )
                    .await;
                }
                Err(reason) => {
                    mgr.mark_streaming_failed(transfer_id, reason);
                }
            }
        });
        Some(item)
    }

    /// 预注册上传任务列表并返回初始进度条目与待处理队列。
    pub(super) fn prepare_upload_work_items(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: &str,
        path_kind: TransportPathKind,
        local_paths: Vec<String>,
        remote_dir: &str,
    ) -> (Vec<TransferProgressItem>, PreparedWorkQueue) {
        let mut initial_items = Vec::new();
        let mut work_items = Vec::new();
        for local_path in local_paths {
            let p = Path::new(&local_path);
            let spec_opt = if p.is_file()
                && let Ok(meta) = std::fs::metadata(p)
                && let Some(file_name) = p.file_name().and_then(|n| n.to_str())
            {
                Some((file_name.to_owned(), remote_dir.to_owned(), meta.len()))
            } else if p.is_dir()
                && let Some(dir_name) = p.file_name().and_then(|n| n.to_str())
            {
                Some((
                    dir_name.to_owned(),
                    join_remote_path(remote_dir, dir_name),
                    0,
                ))
            } else {
                None
            };
            if let Some((file_name, target_remote, total_bytes)) = spec_opt
                && let Ok(task) = TransferTask::new(
                    TransferTaskSpec {
                        direction: TransferDirection::Upload,
                        file_name,
                        local_path: local_path.clone(),
                        remote_path: target_remote,
                        total_bytes,
                        chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                        expected_blake3: None,
                    },
                    Utc::now(),
                )
            {
                let tid = task.id;
                let ctrl = self.register_tracked_task(
                    task.clone(),
                    device_id,
                    endpoint_id.to_owned(),
                    Some(remote_dir.to_owned()),
                    path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind,
                });
                work_items.push((local_path, Some((tid, ctrl))));
            } else {
                work_items.push((local_path, None));
            }
        }
        (initial_items, work_items)
    }
}

/// 递归收集拖入本地文件夹内的所有普通文件及以 `/` 分隔的相对目录路径（含顶层文件夹名，跳过符号链接防死循环）。
pub(super) async fn collect_dropped_dir_files(root_dir: &Path) -> Vec<(PathBuf, String)> {
    let Some(root_name) = root_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(ToOwned::to_owned)
    else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut stack = vec![(root_dir.to_path_buf(), root_name)];
    while let Some((cur_dir, cur_rel)) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&cur_dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let entry_path = entry.path();
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if let Some(name) = entry.file_name().to_str()
                    && !name.is_empty()
                {
                    stack.push((entry_path, format!("{cur_rel}/{name}")));
                }
            } else if ft.is_file() {
                files.push((entry_path, cur_rel.clone()));
            }
        }
    }
    files
}
