//! 文件传输零阻塞异步入队与目录任务编排入口（`TransferManager` 子模块入口）。
//!
//! @author kongweiguang

mod helpers;

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use chrono::Utc;
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferTask, TransferTaskSpec, TransportPathKind,
};
use nndesk_ui::TransferProgressItem;
use tracing::warn;

use super::{STREAMING_UPLOAD_CHUNK_BYTES, TransferFlowControl, TransferManager};
use crate::file_browser_client::{remote_list_dir, remote_path_basename};

/// 延迟异步入队时的初始设备与路径提示信息。
#[derive(Clone, Debug)]
pub struct EnqueueRoutingHint {
    pub device_id: Option<DeviceId>,
    pub initial_endpoint_id: String,
    pub initial_path_kind: TransportPathKind,
}

pub(super) type PreparedWorkQueue = Vec<(String, Option<(TransferId, TransferFlowControl)>)>;

impl TransferManager {
    /// 异步启动一批本地文件 64 KiB 流式上传至远端默认接收目录（兼容拖放与旧入口）。
    pub fn spawn_uploads(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
    ) {
        self.spawn_uploads_at(
            runtime_handle,
            transport,
            device_id,
            endpoint_id,
            local_paths,
            None,
        );
    }

    /// 异步启动一批拖放本地文件或文件夹 64 KiB 流式上传，并携带可选的远端画布落点目标标记（如 `/@drop/0/32768/32768`）。
    ///
    /// 设计原因：拖入文件夹时在本地安全递归展开普通文件（跳过符号链接防循环），
    /// 并通过向后兼容的 `{base}/@rel/{rel_subpath}` 保留完整相对子目录层级，实现文件与文件夹“拖到哪放哪”。
    pub fn spawn_uploads_at(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
        target_remote_dir: Option<String>,
    ) {
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let base_marker = target_remote_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("/incoming")
                .trim_end_matches('/')
                .to_owned();
            for local_path in local_paths {
                let path = PathBuf::from(&local_path);
                let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
                    warn!(path = %local_path, "读取待拖放上传本地路径元数据失败，已跳过");
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    let expanded = helpers::collect_dropped_dir_files(&path).await;
                    for (file_path, rel_dir) in expanded {
                        let remote_target = if rel_dir.is_empty() {
                            target_remote_dir.clone()
                        } else {
                            Some(format!("{base_marker}/@rel/{rel_dir}"))
                        };
                        mgr.run_single_upload(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            file_path.to_string_lossy().into_owned(),
                            remote_target,
                            None,
                        )
                        .await;
                    }
                } else if meta.is_file() {
                    mgr.run_single_upload(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        local_path,
                        target_remote_dir.clone(),
                        None,
                    )
                    .await;
                }
            }
        });
    }

    /// 异步将一批本机文件或文件夹递归上传到远端指定目录（已有活跃连接版本）。
    pub fn spawn_uploads_to_dir(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Vec<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        self.enqueue_uploads_to_dir(
            runtime_handle,
            EnqueueRoutingHint {
                device_id,
                initial_endpoint_id: endpoint_id.clone(),
                initial_path_kind: path_kind,
            },
            local_paths,
            remote_dir,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// GPUI 主线程零阻塞入队上传：0ms 同步注册排队任务并返回，后台协程按需解析/建立轻量 Plane 0+3 连接后执行流式上传。
    pub fn enqueue_uploads_to_dir<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        routing: EnqueueRoutingHint,
        local_paths: Vec<String>,
        remote_dir: String,
        resolve_transport: Fut,
    ) -> Vec<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let EnqueueRoutingHint {
            device_id,
            initial_endpoint_id,
            initial_path_kind,
        } = routing;
        let (initial_items, work_items) = self.prepare_upload_work_items(
            device_id,
            &initial_endpoint_id,
            initial_path_kind,
            local_paths,
            &remote_dir,
        );
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let (transport, endpoint_id) = match resolve_transport.await {
                Ok(pair) => pair,
                Err(reason) => {
                    for (_, pre_reg) in work_items {
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, reason.clone());
                        }
                    }
                    return;
                }
            };
            for (local_path, pre_reg) in work_items {
                let meta = match tokio::fs::metadata(&local_path).await {
                    Ok(m) => m,
                    Err(err) => {
                        warn!(path = %local_path, "读取待上传本地路径元数据失败：{err}");
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, format!("无法读取本地文件：{err}"));
                        }
                        continue;
                    }
                };
                if meta.is_dir() {
                    if let Some((placeholder_id, ctrl)) = pre_reg {
                        if ctrl.cancel_flag.load(Ordering::Acquire) {
                            continue;
                        }
                        mgr.remove_streaming_task(placeholder_id);
                    }
                    let _ = mgr
                        .upload_directory_recursive(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            PathBuf::from(&local_path),
                            remote_dir.clone(),
                        )
                        .await;
                } else {
                    mgr.run_single_upload(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        local_path,
                        Some(remote_dir.clone()),
                        pre_reg,
                    )
                    .await;
                }
            }
        });
        initial_items
    }

    /// 异步将一批远端文件或文件夹下载到本机指定目录（已有活跃连接版本）。
    pub fn spawn_downloads_to_dir(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Vec<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        self.enqueue_downloads_to_dir(
            runtime_handle,
            EnqueueRoutingHint {
                device_id,
                initial_endpoint_id: endpoint_id.clone(),
                initial_path_kind: path_kind,
            },
            remote_paths,
            local_dir,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// GPUI 主线程零阻塞入队下载：0ms 同步注册排队任务并返回，后台协程按需解析/建立轻量 Plane 0+3 连接后执行流式下载。
    pub fn enqueue_downloads_to_dir<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        routing: EnqueueRoutingHint,
        remote_paths: Vec<String>,
        local_dir: String,
        resolve_transport: Fut,
    ) -> Vec<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let EnqueueRoutingHint {
            device_id,
            initial_endpoint_id,
            initial_path_kind,
        } = routing;
        let mut initial_items = Vec::new();
        let mut work_items: PreparedWorkQueue = Vec::new();

        for remote_path in remote_paths {
            let base =
                remote_path_basename(&remote_path).unwrap_or_else(|| "download.bin".to_owned());
            let local_preview = Path::new(&local_dir)
                .join(&base)
                .to_string_lossy()
                .into_owned();
            if let Ok(task) = TransferTask::new(
                TransferTaskSpec {
                    direction: TransferDirection::Download,
                    file_name: base,
                    local_path: local_preview,
                    remote_path: remote_path.clone(),
                    total_bytes: 0,
                    chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                    expected_blake3: None,
                },
                Utc::now(),
            ) {
                let tid = task.id;
                let ctrl = self.register_tracked_task(
                    task.clone(),
                    device_id,
                    initial_endpoint_id.clone(),
                    Some(local_dir.clone()),
                    initial_path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind: initial_path_kind,
                });
                work_items.push((remote_path, Some((tid, ctrl))));
            } else {
                work_items.push((remote_path, None));
            }
        }

        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let (transport, endpoint_id) = match resolve_transport.await {
                Ok(pair) => pair,
                Err(reason) => {
                    for (_, pre_reg) in work_items {
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, reason.clone());
                        }
                    }
                    return;
                }
            };
            for (remote_path, pre_reg) in work_items {
                if let Ok(listing) = remote_list_dir(&*transport, &remote_path).await {
                    if let Some((placeholder_id, _)) = pre_reg {
                        mgr.remove_streaming_task(placeholder_id);
                    }
                    mgr.download_directory_recursive(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        remote_path,
                        listing.entries,
                        PathBuf::from(&local_dir),
                    )
                    .await;
                } else {
                    mgr.run_single_download(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        remote_path,
                        PathBuf::from(&local_dir),
                        pre_reg,
                    )
                    .await;
                }
            }
        });
        initial_items
    }
}
