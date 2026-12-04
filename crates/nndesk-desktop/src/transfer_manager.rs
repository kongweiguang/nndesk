//! 双向文件传输实时追踪、暂停/恢复、取消、重试与 64 KiB 分块流式管理器（`TransferManager`）：
//! - 上传与下载全程采用 64 KiB 恒定堆缓冲流式读写与增量 BLAKE3 校验，彻底杜绝大文件 OOM；
//! - 支持目录递归上传/下载（自动按相对路径建目录）、合作式 `paused + Notify` 暂停/恢复不断流、
//!   下载 `.part` 断点续传与原子重命名落盘，以及批量暂停/恢复/取消/清空终态记录。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use chrono::Utc;
use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec,
    TransportPathKind,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, RemoteFsEntryKind};
use nndesk_ui::TransferProgressItem;
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::Notify,
};
use tracing::warn;

use crate::{
    file_browser_client::{
        join_remote_path, remote_create_dir, remote_list_dir, remote_path_basename,
    },
    host_bulk::sanitize_safe_file_name,
};

/// 流式文件读写、分块收发与增量 BLAKE3 计算的单块上限（64 KiB）。
pub const STREAMING_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

/// 失败或取消任务重试所需的方向与路径目标描述。
#[derive(Clone, Debug)]
pub struct RetryTarget {
    pub direction: TransferDirection,
    pub device_id: Option<DeviceId>,
    pub endpoint_id: String,
    pub local_path: String,
    pub remote_path: String,
    pub target_dir: Option<String>,
}

/// 单条传输任务的运行时追踪元数据（吞吐率、路径类型、取消标志与暂停唤醒原语）。
#[derive(Clone)]
struct TransferRuntimeMeta {
    direction: TransferDirection,
    device_id: Option<DeviceId>,
    endpoint_id: String,
    local_path: String,
    remote_path: String,
    target_dir: Option<String>,
    started_at: Instant,
    finished_throughput_bps: Option<u64>,
    path_kind: TransportPathKind,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    paused: Arc<AtomicBool>,
    pause_notify: Arc<Notify>,
}

/// 流式上传/下载协程共享的协同取消与暂停控制原语。
pub struct TransferFlowControl {
    pub cancel_flag: Arc<AtomicBool>,
    pub cancel_notify: Arc<Notify>,
    pub paused: Arc<AtomicBool>,
    pub pause_notify: Arc<Notify>,
}

impl TransferFlowControl {
    /// 构造默认未取消、未暂停的传输流控原语。
    pub fn new() -> Self {
        Self {
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            paused: Arc::new(AtomicBool::new(false)),
            pause_notify: Arc::new(Notify::new()),
        }
    }
}

impl Default for TransferFlowControl {
    /// 委托 `TransferFlowControl::new` 构造默认未暂停流控原语。
    fn default() -> Self {
        Self::new()
    }
}

/// 桌面端双向文件传输运行时协调器（支持 64 KiB 双向流式、目录递归、暂停/恢复与批量队列控制）。
pub struct TransferManager {
    service: Arc<FileTransferService>,
    streaming_tasks: Mutex<BTreeMap<TransferId, TransferTask>>,
    meta: Mutex<HashMap<TransferId, TransferRuntimeMeta>>,
    cleared_service_ids: Mutex<HashSet<TransferId>>,
}

impl TransferManager {
    /// 绑定应用层 `FileTransferService` 创建传输管理器。
    pub fn new(service: Arc<FileTransferService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            streaming_tasks: Mutex::new(BTreeMap::new()),
            meta: Mutex::new(HashMap::new()),
            cleared_service_ids: Mutex::new(HashSet::new()),
        })
    }

    /// 登记一条受管传输任务并返回其协同控制原语，供生产流任务与状态机测试共用。
    pub fn register_tracked_task(
        &self,
        task: TransferTask,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        target_dir: Option<String>,
        path_kind: TransportPathKind,
    ) -> TransferFlowControl {
        let ctrl = TransferFlowControl::new();
        let meta = TransferRuntimeMeta {
            direction: task.direction,
            device_id,
            endpoint_id,
            local_path: task.local_path.clone(),
            remote_path: task.remote_path.clone(),
            target_dir,
            started_at: Instant::now(),
            finished_throughput_bps: None,
            path_kind,
            cancel_flag: Arc::clone(&ctrl.cancel_flag),
            cancel_notify: Arc::clone(&ctrl.cancel_notify),
            paused: Arc::clone(&ctrl.paused),
            pause_notify: Arc::clone(&ctrl.pause_notify),
        };
        let task_id = task.id;
        self.meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id, meta);
        self.store_streaming_task(task);
        ctrl
    }

    /// 返回当前全部未被清除的文件传输任务快照，附带实时吞吐率与传输路径标签。
    pub fn list_progress_items(&self) -> Vec<TransferProgressItem> {
        let cleared = self
            .cleared_service_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut merged: BTreeMap<TransferId, TransferTask> = self
            .service
            .list_tasks()
            .into_iter()
            .filter(|task| !cleared.contains(&task.id))
            .map(|task| (task.id, task))
            .collect();
        for (id, task) in self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            merged.insert(*id, task.clone());
        }

        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        merged
            .into_values()
            .map(|task| {
                let (throughput, path_kind) = match meta_guard.get(&task.id) {
                    Some(m) => {
                        let bps = m.finished_throughput_bps.unwrap_or_else(|| {
                            if task.state == TransferState::Paused {
                                0
                            } else {
                                let elapsed = m.started_at.elapsed().as_secs_f64().max(0.05);
                                (task.transferred_bytes as f64 / elapsed) as u64
                            }
                        });
                        (bps, m.path_kind)
                    }
                    None => (0, TransportPathKind::DirectLan),
                };
                TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: throughput,
                    path_kind,
                }
            })
            .collect()
    }

    /// 异步启动一批本地文件 64 KiB 流式上传至远端默认接收目录（兼容拖放与旧入口）。
    pub fn spawn_uploads(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
    ) {
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            for local_path in local_paths {
                mgr.run_single_upload(
                    Arc::clone(&transport),
                    device_id,
                    endpoint_id.clone(),
                    local_path,
                    None,
                    None,
                )
                .await;
            }
        });
    }

    /// 判断指定设备当前是否存在尚未进入终态（`Queued` / `InProgress` / `Paused` / `Verifying`）的在途文件传输任务，
    /// 供独立文件传输窗关闭时决定是否可安全回收缓存传输连接，防止中途强拆在途批量流。
    pub fn has_active_transfers_for_device(&self, device_id: DeviceId) -> bool {
        let active_ids: Vec<TransferId> = {
            let guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .values()
                .filter(|task| !is_terminal_transfer_state(task.state))
                .map(|task| task.id)
                .collect()
        };
        if active_ids.is_empty() {
            return false;
        }
        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        active_ids.into_iter().any(|id| {
            meta_guard
                .get(&id)
                .is_some_and(|meta| meta.device_id == Some(device_id))
        })
    }

    /// 异步将一批本机文件或文件夹递归上传到远端指定目录，立即返回已入队的初始任务列表（目录同样预注册占位条目以保证计数准确）。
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
        let mut initial_items = Vec::new();
        let mut work_items: Vec<(String, Option<(TransferId, TransferFlowControl)>)> = Vec::new();

        for local_path in local_paths {
            let p = Path::new(&local_path);
            if p.is_file()
                && let Ok(meta) = std::fs::metadata(p)
                && let Some(file_name) = p.file_name().and_then(|n| n.to_str())
                && let Ok(task) = TransferTask::new(
                    TransferTaskSpec {
                        direction: TransferDirection::Upload,
                        file_name: file_name.to_owned(),
                        local_path: local_path.clone(),
                        remote_path: remote_dir.clone(),
                        total_bytes: meta.len(),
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
                    endpoint_id.clone(),
                    Some(remote_dir.clone()),
                    path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind,
                });
                work_items.push((local_path, Some((tid, ctrl))));
            } else if p.is_dir()
                && let Some(dir_name) = p.file_name().and_then(|n| n.to_str())
                && let Ok(task) = TransferTask::new(
                    TransferTaskSpec {
                        direction: TransferDirection::Upload,
                        file_name: dir_name.to_owned(),
                        local_path: local_path.clone(),
                        remote_path: join_remote_path(&remote_dir, dir_name),
                        total_bytes: 0,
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
                    endpoint_id.clone(),
                    Some(remote_dir.clone()),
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

        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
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
                    if let Err(err) = mgr
                        .upload_directory_recursive(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            PathBuf::from(&local_path),
                            remote_dir.clone(),
                        )
                        .await
                    {
                        warn!(path = %local_path, "递归上传目录失败：{err}");
                    }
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

    /// 异步将一批远端文件或文件夹下载到本机指定目录，预注册排队任务并支持递归目录与断点续传。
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
        let mut initial_items = Vec::new();
        let mut work_items: Vec<(String, Option<(TransferId, TransferFlowControl)>)> = Vec::new();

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
                    endpoint_id.clone(),
                    Some(local_dir.clone()),
                    path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind,
                });
                work_items.push((remote_path, Some((tid, ctrl))));
            } else {
                work_items.push((remote_path, None));
            }
        }

        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            for (remote_path, pre_reg) in work_items {
                if let Ok(listing) = remote_list_dir(&*transport, &remote_path).await {
                    // 目标实为远端目录：移除占位任务并按子目录结构递归拉取全部文件。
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

    /// 复用原 `transfer_id` 原地重试单个远端文件下载，自动续接已有 `.{transfer_id}.nndesk.part` 断点临时文件，
    /// 避免每次重试产生新 UUID 并遗留孤儿 `.part` 文件。
    pub fn retry_download_with_id(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        transfer_id: TransferId,
        target: RetryTarget,
        local_dir: String,
    ) -> Option<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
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
            path_kind,
        );
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind,
        };
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            mgr.run_single_download(
                transport,
                target.device_id,
                target.endpoint_id,
                target.remote_path,
                PathBuf::from(&local_dir),
                Some((transfer_id, ctrl)),
            )
            .await;
        });
        Some(item)
    }

    /// 暂停单条进行中的传输任务：置位 `paused` 并在不拆流前提下将状态切换为 `Paused`。
    pub fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut tasks = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let task = tasks
            .get_mut(&transfer_id)
            .ok_or_else(|| "未找到可暂停的文件传输任务".to_owned())?;
        if task.state == TransferState::Paused {
            return Ok(());
        }
        if matches!(
            task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        ) {
            return Err("传输任务已处于终态，无法暂停".to_owned());
        }
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
        {
            meta.paused.store(true, Ordering::Release);
        }
        if task.state == TransferState::InProgress {
            task.transition_to(TransferState::Paused, Utc::now())
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// 恢复单条已暂停的传输任务：清除 `paused`、唤醒等待协程并将状态切回 `InProgress`。
    pub fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut tasks = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let task = tasks
            .get_mut(&transfer_id)
            .ok_or_else(|| "未找到可恢复的文件传输任务".to_owned())?;
        if task.state != TransferState::Paused {
            return Err("仅已暂停的文件传输任务支持恢复".to_owned());
        }
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
        {
            meta.paused.store(false, Ordering::Release);
            meta.pause_notify.notify_waiters();
        }
        task.transition_to(TransferState::InProgress, Utc::now())
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// 取消进行中或暂停中的文件传输：置位取消标志、唤醒暂停协程并将状态切为 `Cancelled`。
    pub fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
        {
            meta.cancel_flag.store(true, Ordering::Release);
            meta.paused.store(false, Ordering::Release);
            meta.cancel_notify.notify_waiters();
            meta.pause_notify.notify_waiters();
        }
        {
            let mut guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(task) = guard.get_mut(&transfer_id) {
                if matches!(
                    task.state,
                    TransferState::Completed | TransferState::Cancelled | TransferState::Failed
                ) {
                    return Err("传输任务已处于终态，无法取消".to_owned());
                }
                task.transition_to(TransferState::Cancelled, Utc::now())
                    .map_err(|err| err.to_string())?;
                return Ok(());
            }
        }
        self.service
            .mark_cancelled(transfer_id)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    /// 批量暂停当前全部进行中的传输任务。
    pub fn pause_all(&self) -> Result<(), String> {
        let ids: Vec<TransferId> = {
            let guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .values()
                .filter(|t| matches!(t.state, TransferState::InProgress | TransferState::Queued))
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            let _ = self.pause_transfer(id);
        }
        Ok(())
    }

    /// 批量恢复当前全部已暂停的传输任务。
    pub fn resume_all(&self) -> Result<(), String> {
        let ids: Vec<TransferId> = {
            let guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .values()
                .filter(|t| t.state == TransferState::Paused)
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            let _ = self.resume_transfer(id);
        }
        Ok(())
    }

    /// 批量取消当前全部尚未进入终态的传输任务。
    pub fn cancel_all(&self) -> Result<(), String> {
        let mut ids: Vec<TransferId> = {
            let guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .values()
                .filter(|t| !is_terminal_transfer_state(t.state))
                .map(|t| t.id)
                .collect()
        };
        for task in self.service.list_tasks() {
            if !is_terminal_transfer_state(task.state) && !ids.contains(&task.id) {
                ids.push(task.id);
            }
        }
        for id in ids {
            let _ = self.cancel_transfer(id);
        }
        Ok(())
    }

    /// 清理全部已进入终态（`Completed` / `Cancelled` / `Failed`）的历史传输任务记录。
    pub fn clear_finished(&self) -> Result<(), String> {
        let removed_ids: Vec<TransferId> = {
            let mut guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let finished: Vec<TransferId> = guard
                .values()
                .filter(|t| is_terminal_transfer_state(t.state))
                .map(|t| t.id)
                .collect();
            for id in &finished {
                guard.remove(id);
            }
            finished
        };
        if !removed_ids.is_empty() {
            let mut meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
            for id in removed_ids {
                meta_guard.remove(&id);
            }
        }
        let mut cleared = self
            .cleared_service_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for task in self.service.list_tasks() {
            if is_terminal_transfer_state(task.state) {
                cleared.insert(task.id);
            }
        }
        Ok(())
    }

    /// 查询可重试失败/取消任务对应的目标端点、设备 ID 与本地文件路径（向后兼容旧签名）。
    pub fn retry_target(
        &self,
        transfer_id: TransferId,
    ) -> Result<(Option<DeviceId>, String, String), String> {
        let target = self.retry_meta(transfer_id)?;
        Ok((target.device_id, target.endpoint_id, target.local_path))
    }

    /// 查询可重试失败/取消任务的完整双向重试目标信息（含方向、远端路径与目标目录）。
    pub fn retry_meta(&self, transfer_id: TransferId) -> Result<RetryTarget, String> {
        let task = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
            .cloned()
            .or_else(|| self.service.get_task(transfer_id))
            .ok_or_else(|| "未找到需要重试的文件传输任务".to_owned())?;
        if !matches!(task.state, TransferState::Failed | TransferState::Cancelled) {
            return Err("仅失败或已取消的文件传输任务支持重试".to_owned());
        }
        let guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        let meta = guard
            .get(&transfer_id)
            .ok_or_else(|| "该任务缺少原始路径与对端会话信息，请重新选择文件".to_owned())?;
        Ok(RetryTarget {
            direction: meta.direction,
            device_id: meta.device_id,
            endpoint_id: meta.endpoint_id.clone(),
            local_path: meta.local_path.clone(),
            remote_path: meta.remote_path.clone(),
            target_dir: meta.target_dir.clone(),
        })
    }

    /// 更新或写入一条流式任务的内存快照，供抽屉与独立窗口实时展示进度。
    fn store_streaming_task(&self, task: TransferTask) {
        self.streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task.id, task);
    }

    /// 从内存表与元数据中移除指定占位任务（例如远端目录展开后移除原目录占位项）。
    fn remove_streaming_task(&self, id: TransferId) {
        self.streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }

    /// 将指定非终态任务标记为失败并保留可读错误说明。
    fn mark_streaming_failed(&self, id: TransferId, reason: String) {
        let mut guard = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(task) = guard.get_mut(&id)
            && !is_terminal_transfer_state(task.state)
        {
            let _ = task.mark_failed(reason, Utc::now());
        }
    }

    /// 根据流式传输返回的 `AppError` 兜底收敛仍处于非终态的任务（取消转 `Cancelled`，其余转 `Failed` 并写入错误原因），
    /// 彻底杜绝握手前失败或远端 `Reject` 未触发 `on_task_update` 导致任务永久卡在 `Queued`。
    fn finish_streaming_with_error(&self, id: TransferId, err: &AppError) {
        let mut guard = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(task) = guard.get_mut(&id)
            && !is_terminal_transfer_state(task.state)
        {
            if matches!(err, AppError::Cancelled(_)) {
                let _ = task.transition_to(TransferState::Cancelled, Utc::now());
            } else {
                let _ = task.mark_failed(err.to_string(), Utc::now());
            }
        }
    }

    /// 登记一条目录创建失败导致的终态 `Failed` 上传任务，确保界面与日志可观测且不静默吞错。
    fn record_failed_directory_upload(&self, info: FailedDirectoryUpload<'_>) {
        let target_remote = join_remote_path(info.remote_parent_dir, info.dir_name);
        if let Ok(mut task) = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Upload,
                file_name: info.dir_name.to_owned(),
                local_path: info.local_dir.to_string_lossy().into_owned(),
                remote_path: target_remote,
                total_bytes: 0,
                chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                expected_blake3: None,
            },
            Utc::now(),
        ) {
            let _ = task.mark_failed(info.reason, Utc::now());
            let _ = self.register_tracked_task(
                task,
                info.device_id,
                info.endpoint_id,
                Some(info.remote_parent_dir.to_owned()),
                info.path_kind,
            );
        }
    }

    /// 递归遍历本地文件夹，仅在远端目标目录创建成功或经 `ListDir` 确认已存在为目录时才上传内部文件，
    /// 彻底避免建目录失败后把多个文件重复覆盖写入到被 `resolve_upload_target_path` 误判为文件的路径。
    pub async fn upload_directory_recursive(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        root_local_dir: PathBuf,
        remote_parent_dir: String,
    ) -> Result<(), String> {
        let Some(root_name) = root_local_dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
        else {
            return Err(format!(
                "无法解析本地待上传目录名称：{}",
                root_local_dir.display()
            ));
        };
        let path_kind = transport.stats().path_kind;
        let root_remote_dir =
            match ensure_remote_upload_dir(&*transport, &remote_parent_dir, &root_name).await {
                Ok(dir) => dir,
                Err(reason) => {
                    warn!(
                        local_dir = %root_local_dir.display(),
                        remote_parent = %remote_parent_dir,
                        "递归上传创建远端根目录失败，已中止该目录上传：{reason}"
                    );
                    self.record_failed_directory_upload(FailedDirectoryUpload {
                        device_id,
                        endpoint_id,
                        local_dir: &root_local_dir,
                        dir_name: &root_name,
                        remote_parent_dir: &remote_parent_dir,
                        path_kind,
                        reason: reason.clone(),
                    });
                    return Err(reason);
                }
            };

        let mut first_error: Option<String> = None;
        let mut stack = vec![(root_local_dir, root_remote_dir)];
        while let Some((cur_local, cur_remote)) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&cur_local).await {
                Ok(rd) => rd,
                Err(err) => {
                    let reason =
                        format!("读取本地待上传目录「{}」失败：{err}", cur_local.display());
                    warn!(path = %cur_local.display(), "{reason}");
                    first_error.get_or_insert(reason);
                    continue;
                }
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let entry_path = entry.path();
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                if meta.is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        match ensure_remote_upload_dir(&*transport, &cur_remote, name).await {
                            Ok(next_remote_dir) => {
                                stack.push((entry_path, next_remote_dir));
                            }
                            Err(reason) => {
                                warn!(
                                    local_dir = %entry_path.display(),
                                    remote_parent = %cur_remote,
                                    "递归上传创建远端子目录失败，已跳过该子树：{reason}"
                                );
                                self.record_failed_directory_upload(FailedDirectoryUpload {
                                    device_id,
                                    endpoint_id: endpoint_id.clone(),
                                    local_dir: &entry_path,
                                    dir_name: name,
                                    remote_parent_dir: &cur_remote,
                                    path_kind,
                                    reason: reason.clone(),
                                });
                                first_error.get_or_insert(reason);
                            }
                        }
                    }
                } else if meta.is_file() {
                    self.run_single_upload(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        entry_path.to_string_lossy().into_owned(),
                        Some(cur_remote.clone()),
                        None,
                    )
                    .await;
                }
            }
        }

        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 递归遍历远端文件夹，在本机对应创建子目录并逐一下载内部普通文件。
    async fn download_directory_recursive(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        root_remote_dir: String,
        initial_entries: Vec<nndesk_protocol::RemoteFsEntry>,
        local_parent_dir: PathBuf,
    ) {
        let folder_name = match remote_path_basename(&root_remote_dir)
            .and_then(|raw| sanitize_safe_file_name(&raw).ok())
        {
            Some(name) => name,
            None => return,
        };
        let root_local = local_parent_dir.join(&folder_name);
        if let Err(err) = tokio::fs::create_dir_all(&root_local).await {
            warn!(path = %root_local.display(), "创建本地下载目标目录失败：{err}");
            return;
        }

        let mut stack = vec![(initial_entries, root_local)];
        while let Some((entries, cur_local)) = stack.pop() {
            for entry in entries {
                match entry.kind {
                    RemoteFsEntryKind::Directory => {
                        let Ok(safe_dir) = sanitize_safe_file_name(&entry.name) else {
                            continue;
                        };
                        let next_local = cur_local.join(safe_dir);
                        if tokio::fs::create_dir_all(&next_local).await.is_err() {
                            continue;
                        }
                        if let Ok(sub_listing) = remote_list_dir(&*transport, &entry.path).await {
                            stack.push((sub_listing.entries, next_local));
                        }
                    }
                    RemoteFsEntryKind::File => {
                        self.run_single_download(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            entry.path,
                            cur_local.clone(),
                            None,
                        )
                        .await;
                    }
                    RemoteFsEntryKind::Drive => {}
                }
            }
        }
    }

    /// 执行单个本地文件 64 KiB 流式上传（支持目标远端目录、合作式暂停/恢复、取消与最终速率定格）。
    async fn run_single_upload(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_path: String,
        target_remote_dir: Option<String>,
        pre_registered: Option<(TransferId, TransferFlowControl)>,
    ) {
        let file_name = Path::new(&local_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload.bin")
            .to_owned();
        let remote_path = target_remote_dir
            .clone()
            .unwrap_or_else(|| format!("/incoming/{file_name}"));

        let (preset_id, ctrl) = match pre_registered {
            Some((tid, ctrl)) => (Some(tid), ctrl),
            None => (None, TransferFlowControl::new()),
        };

        let stream = match transport
            .open_bulk_stream(BulkChannelKind::FileTransfer)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                warn!(path = %local_path, "打开 Plane 3 文件上传流失败：{err}");
                if let Some(tid) = preset_id {
                    self.mark_streaming_failed(tid, format!("打开文件上传通道失败：{err}"));
                }
                return;
            }
        };

        let started_at = Instant::now();
        let path_kind = transport.stats().path_kind;
        let recorded_id = Arc::new(Mutex::new(preset_id));
        let recorded_id_cb = Arc::clone(&recorded_id);
        let mgr_for_cb = Arc::clone(self);
        let mgr_progress = Arc::clone(self);
        let meta_template = TransferRuntimeMeta {
            direction: TransferDirection::Upload,
            device_id,
            endpoint_id,
            local_path: local_path.clone(),
            remote_path: remote_path.clone(),
            target_dir: target_remote_dir,
            started_at,
            finished_throughput_bps: None,
            path_kind,
            cancel_flag: Arc::clone(&ctrl.cancel_flag),
            cancel_notify: Arc::clone(&ctrl.cancel_notify),
            paused: Arc::clone(&ctrl.paused),
            pause_notify: Arc::clone(&ctrl.pause_notify),
        };

        let res = upload_file_streaming_controlled(
            &*stream,
            Path::new(&local_path),
            file_name,
            remote_path,
            preset_id,
            &ctrl,
            move |task| {
                let mut rec = recorded_id_cb.lock().unwrap_or_else(|p| p.into_inner());
                if rec.is_none() {
                    *rec = Some(task.id);
                    mgr_for_cb
                        .meta
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(task.id, meta_template.clone());
                }
                mgr_progress.store_streaming_task(task);
            },
        )
        .await;

        let ok_bytes = match res {
            Ok(task) => Some(task.transferred_bytes),
            Err(err) => {
                warn!(path = %local_path, "流式文件上传失败：{err}");
                let target_id = *recorded_id.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(tid) = target_id {
                    self.finish_streaming_with_error(tid, &err);
                }
                None
            }
        };

        let _ = stream.close().await;
        self.freeze_throughput(recorded_id, started_at, ok_bytes);
    }

    /// 执行单个远端文件 64 KiB 流式下载（支持 `.part` 续传、合作式暂停/恢复、增量 BLAKE3 与原子重命名）。
    async fn run_single_download(
        self: &Arc<Self>,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        remote_path: String,
        local_dir: PathBuf,
        pre_registered: Option<(TransferId, TransferFlowControl)>,
    ) {
        let (preset_id, ctrl) = match pre_registered {
            Some((tid, ctrl)) => (Some(tid), ctrl),
            None => (None, TransferFlowControl::new()),
        };

        let stream = match transport
            .open_bulk_stream(BulkChannelKind::FileTransfer)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                warn!(path = %remote_path, "打开 Plane 3 文件下载流失败：{err}");
                if let Some(tid) = preset_id {
                    self.mark_streaming_failed(tid, format!("打开文件下载通道失败：{err}"));
                }
                return;
            }
        };

        let started_at = Instant::now();
        let path_kind = transport.stats().path_kind;
        let local_dir_str = local_dir.to_string_lossy().into_owned();
        let recorded_id = Arc::new(Mutex::new(preset_id));
        let recorded_id_cb = Arc::clone(&recorded_id);
        let mgr_for_cb = Arc::clone(self);
        let mgr_progress = Arc::clone(self);
        let meta_template = TransferRuntimeMeta {
            direction: TransferDirection::Download,
            device_id,
            endpoint_id,
            local_path: local_dir_str.clone(),
            remote_path: remote_path.clone(),
            target_dir: Some(local_dir_str),
            started_at,
            finished_throughput_bps: None,
            path_kind,
            cancel_flag: Arc::clone(&ctrl.cancel_flag),
            cancel_notify: Arc::clone(&ctrl.cancel_notify),
            paused: Arc::clone(&ctrl.paused),
            pause_notify: Arc::clone(&ctrl.pause_notify),
        };

        let res = download_file_streaming_controlled(
            &*stream,
            &remote_path,
            &local_dir,
            preset_id,
            &ctrl,
            move |task| {
                let mut rec = recorded_id_cb.lock().unwrap_or_else(|p| p.into_inner());
                if rec.is_none() {
                    *rec = Some(task.id);
                    let mut m = meta_template.clone();
                    m.local_path = task.local_path.clone();
                    mgr_for_cb
                        .meta
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(task.id, m);
                }
                mgr_progress.store_streaming_task(task);
            },
        )
        .await;

        let ok_bytes = match res {
            Ok(task) => Some(task.transferred_bytes),
            Err(err) => {
                warn!(path = %remote_path, "流式文件下载失败：{err}");
                let target_id = *recorded_id.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(tid) = target_id {
                    self.finish_streaming_with_error(tid, &err);
                }
                None
            }
        };

        let _ = stream.close().await;
        self.freeze_throughput(recorded_id, started_at, ok_bytes);
    }

    /// 传输结束时定格任务最终平均吞吐率，避免终态后速率随时间推移持续衰减。
    fn freeze_throughput(
        &self,
        recorded_id: Arc<Mutex<Option<TransferId>>>,
        started_at: Instant,
        ok_bytes: Option<u64>,
    ) {
        if let Some(tid) = *recorded_id.lock().unwrap_or_else(|p| p.into_inner()) {
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let final_bytes = ok_bytes.unwrap_or_else(|| {
                self.streaming_tasks
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&tid)
                    .map(|t| t.transferred_bytes)
                    .unwrap_or(0)
            });
            if let Some(entry) = self
                .meta
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&tid)
            {
                entry.finished_throughput_bps = Some((final_bytes as f64 / elapsed) as u64);
            }
        }
    }
}

/// 登记递归目录上传失败记录的参数集合。
struct FailedDirectoryUpload<'a> {
    device_id: Option<DeviceId>,
    endpoint_id: String,
    local_dir: &'a Path,
    dir_name: &'a str,
    remote_parent_dir: &'a str,
    path_kind: TransportPathKind,
    reason: String,
}

/// 判断远端 `CreateDir` 返回的错误文案是否属于“目标已存在”（兼容 Windows/Unix 中英文系统错误）。
fn is_already_exists_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("already exists")
        || lower.contains("file exists")
        || lower.contains("os error 183")
        || lower.contains("os error 17")
        || err.contains("已存在")
}

/// 确保远端目标目录真实存在：优先执行 `CreateDir`，若返回“已存在”则经由 `ListDir` 二次验证其确为可访问目录，
/// 杜绝同名普通文件或权限拒绝时继续上传造成静默覆盖。
async fn ensure_remote_upload_dir(
    transport: &dyn PeerTransport,
    parent_dir: &str,
    dir_name: &str,
) -> Result<String, String> {
    let expected_remote_dir = join_remote_path(parent_dir, dir_name);
    match remote_create_dir(transport, parent_dir, dir_name).await {
        Ok(created_path) => {
            let trimmed = created_path.trim();
            if trimmed.is_empty() {
                Ok(expected_remote_dir)
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Err(err) if is_already_exists_error(&err) => {
            match remote_list_dir(transport, &expected_remote_dir).await {
                Ok(_) => Ok(expected_remote_dir),
                Err(list_err) => Err(format!(
                    "远端路径「{expected_remote_dir}」已存在但无法作为目录访问：{list_err}"
                )),
            }
        }
        Err(err) => Err(format!(
            "在远端创建目录「{expected_remote_dir}」失败：{err}"
        )),
    }
}

/// 判断文件传输状态是否已处于不可逆终态。
fn is_terminal_transfer_state(state: TransferState) -> bool {
    matches!(
        state,
        TransferState::Completed | TransferState::Cancelled | TransferState::Failed
    )
}

/// 64 KiB 分块流式上传本地文件（向后兼容旧签名，默认投递至远端 `/incoming/{file_name}`）。
pub async fn upload_file_streaming<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file_name: String,
    cancel_flag: &AtomicBool,
    on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    let paused = AtomicBool::new(false);
    let pause_notify = Notify::new();
    let remote_path = format!("/incoming/{file_name}");
    upload_file_streaming_inner(
        stream,
        UploadStreamOptions {
            local_path,
            file_name,
            remote_path,
            preset_id: None,
            cancel_flag,
            paused: &paused,
            pause_notify: &pause_notify,
        },
        on_task_update,
    )
    .await
}

/// 64 KiB 分块流式上传本地文件（支持自定义目标目录、预分配 `TransferId` 与合作式暂停/恢复）。
pub async fn upload_file_streaming_controlled<F>(
    stream: &dyn BulkStream,
    local_path: &Path,
    file_name: String,
    remote_path: String,
    preset_id: Option<TransferId>,
    ctrl: &TransferFlowControl,
    on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    upload_file_streaming_inner(
        stream,
        UploadStreamOptions {
            local_path,
            file_name,
            remote_path,
            preset_id,
            cancel_flag: &ctrl.cancel_flag,
            paused: &ctrl.paused,
            pause_notify: &ctrl.pause_notify,
        },
        on_task_update,
    )
    .await
}

/// 流式上传内部配置参数，避免函数参数过多导致调用歧义。
struct UploadStreamOptions<'a> {
    local_path: &'a Path,
    file_name: String,
    remote_path: String,
    preset_id: Option<TransferId>,
    cancel_flag: &'a AtomicBool,
    paused: &'a AtomicBool,
    pause_notify: &'a Notify,
}

/// 内部统一流式上传实现：第一遍 64 KiB 增量 BLAKE3，第二遍 `Offer -> Accept -> Chunk (支持暂停/取消) -> Complete -> Ack`。
async fn upload_file_streaming_inner<F>(
    stream: &dyn BulkStream,
    opts: UploadStreamOptions<'_>,
    mut on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    let mut file = tokio::fs::File::open(opts.local_path)
        .await
        .map_err(|err| AppError::Storage(format!("打开待上传文件失败：{err}")))?;
    let total_bytes = file
        .metadata()
        .await
        .map_err(|err| AppError::Storage(format!("读取待上传文件元数据失败：{err}")))?
        .len();

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
    loop {
        if opts.cancel_flag.load(Ordering::Acquire) {
            return Err(AppError::Cancelled(
                "计算校验摘要阶段取消了文件传输".to_owned(),
            ));
        }
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| AppError::Storage(format!("流式读取待上传文件失败：{err}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let blake3_hash = *hasher.finalize().as_bytes();

    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: opts.file_name,
            local_path: opts.local_path.to_string_lossy().into_owned(),
            remote_path: opts.remote_path,
            total_bytes,
            chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
            expected_blake3: Some(blake3_hash),
        },
        Utc::now(),
    )?;
    if let Some(id) = opts.preset_id {
        task.id = id;
    }
    on_task_update(task.clone());

    let outcome = run_streaming_upload_loop(
        stream,
        &mut file,
        &mut task,
        blake3_hash,
        UploadLoopFlow {
            cancel_flag: opts.cancel_flag,
            paused: opts.paused,
            pause_notify: opts.pause_notify,
        },
        &mut buf,
        &mut on_task_update,
    )
    .await;

    if let Err(err) = outcome {
        if matches!(err, AppError::Cancelled(_)) {
            let _ = task.transition_to(TransferState::Cancelled, Utc::now());
        } else {
            let _ = task.mark_failed(err.to_string(), Utc::now());
        }
        on_task_update(task);
        return Err(err);
    }

    Ok(task)
}

/// 上传分块循环借用的取消与暂停控制引用集合。
struct UploadLoopFlow<'a> {
    cancel_flag: &'a AtomicBool,
    paused: &'a AtomicBool,
    pause_notify: &'a Notify,
}

/// 在分块循环间响应合作式暂停与取消：每次检查暂停/取消标志前先注册并 `enable()` `Notify` 等待者，
/// 彻底消除 `resume_transfer` / `cancel_transfer` 落在状态读取与 `.await` 之间导致的永久唤醒丢失死锁。
pub async fn wait_if_paused<F>(
    task: &mut TransferTask,
    cancel_flag: &AtomicBool,
    paused: &AtomicBool,
    pause_notify: &Notify,
    on_task_update: &mut F,
) where
    F: FnMut(TransferTask),
{
    let mut marked_paused = task.state == TransferState::Paused;
    loop {
        let notified = pause_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        if !paused.load(Ordering::Acquire) {
            break;
        }
        if !marked_paused && task.state == TransferState::InProgress {
            let _ = task.transition_to(TransferState::Paused, Utc::now());
            on_task_update(task.clone());
            marked_paused = true;
        }
        notified.await;
    }
    if !cancel_flag.load(Ordering::Acquire) && task.state == TransferState::Paused {
        let _ = task.transition_to(TransferState::InProgress, Utc::now());
        on_task_update(task.clone());
    }
}

/// 执行流式上传协议状态机（`Offer` → `Accept` → 64 KiB `Chunk` 循环 → `Complete` → `Ack`）。
async fn run_streaming_upload_loop<F>(
    stream: &dyn BulkStream,
    file: &mut tokio::fs::File,
    task: &mut TransferTask,
    blake3_hash: [u8; 32],
    flow: UploadLoopFlow<'_>,
    buf: &mut [u8],
    on_task_update: &mut F,
) -> Result<(), AppError>
where
    F: FnMut(TransferTask),
{
    let task_id = task.id;
    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: task_id,
            file_name: task.file_name.clone(),
            remote_path: task.remote_path.clone(),
            total_bytes: task.total_bytes,
            chunk_size: task.chunk_size,
            blake3_hash,
        }))
        .await?;

    let resume_offset = match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        })) if transfer_id == task_id => resume_offset.min(task.total_bytes),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
            return Err(AppError::PermissionDenied(format!(
                "对端拒绝接收文件：{reason}"
            )));
        }
        other => {
            return Err(AppError::Transport(format!(
                "文件传输握手收到非预期响应：{other:?}"
            )));
        }
    };

    task.transition_to(TransferState::InProgress, Utc::now())?;
    if resume_offset > 0 {
        task.record_progress(resume_offset, Utc::now())?;
    }
    on_task_update(task.clone());

    file.seek(SeekFrom::Start(resume_offset))
        .await
        .map_err(|err| AppError::Storage(format!("定位文件续传偏移失败：{err}")))?;

    let mut offset = resume_offset;
    while offset < task.total_bytes {
        wait_if_paused(
            task,
            flow.cancel_flag,
            flow.paused,
            flow.pause_notify,
            on_task_update,
        )
        .await;
        if flow.cancel_flag.load(Ordering::Acquire) {
            let reason = "用户取消了文件传输".to_owned();
            let _ = stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id: task_id,
                    reason: reason.clone(),
                }))
                .await;
            return Err(AppError::Cancelled(reason));
        }
        let remaining = (task.total_bytes - offset).min(buf.len() as u64) as usize;
        let read_n = file
            .read(&mut buf[..remaining])
            .await
            .map_err(|err| AppError::Storage(format!("分块读取待上传文件失败：{err}")))?;
        if read_n == 0 {
            return Err(AppError::Storage(
                "待上传文件在发送途中被截断，已中止传输".to_owned(),
            ));
        }
        stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: task_id,
                offset,
                data: buf[..read_n].to_vec(),
            }))
            .await?;
        offset = offset.saturating_add(read_n as u64);
        task.record_progress(offset, Utc::now())?;
        on_task_update(task.clone());
    }

    task.transition_to(TransferState::Verifying, Utc::now())?;
    on_task_update(task.clone());

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: task_id,
            blake3_hash,
        }))
        .await?;

    match stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id,
            next_offset,
        })) if transfer_id == task_id && next_offset >= task.total_bytes => {
            task.finish_verification(blake3_hash, Utc::now())?;
            on_task_update(task.clone());
            Ok(())
        }
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => Err(
            AppError::Transport(format!("对端 BLAKE3 校验失败并拒收：{reason}")),
        ),
        other => Err(AppError::Transport(format!(
            "等待文件完成确认收到非预期帧：{other:?}"
        ))),
    }
}

/// 64 KiB 分块流式下载远端文件：发送 `DownloadRequest`、支持 `.part` 续传、合作式暂停/取消、增量 BLAKE3 校验与原子落盘。
pub async fn download_file_streaming_controlled<F>(
    stream: &dyn BulkStream,
    remote_path: &str,
    local_dir: &Path,
    preset_id: Option<TransferId>,
    ctrl: &TransferFlowControl,
    mut on_task_update: F,
) -> Result<TransferTask, AppError>
where
    F: FnMut(TransferTask),
{
    tokio::fs::create_dir_all(local_dir)
        .await
        .map_err(|err| AppError::Storage(format!("创建本地下载目录失败：{err}")))?;

    let transfer_id = preset_id.unwrap_or_default();
    stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id,
                remote_path: remote_path.to_owned(),
                resume_offset: 0,
            },
        ))
        .await?;

    let (offer_id, file_name, total_bytes, chunk_size, expected_hash) =
        match stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: id,
                file_name,
                total_bytes,
                chunk_size,
                blake3_hash,
                ..
            })) => (id, file_name, total_bytes, chunk_size, blake3_hash),
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                return Err(AppError::PermissionDenied(format!(
                    "对端拒绝下载文件：{reason}"
                )));
            }
            other => {
                return Err(AppError::Transport(format!(
                    "下载握手期望 Offer，收到 {other:?}"
                )));
            }
        };

    let safe_name = sanitize_safe_file_name(&file_name)?;
    let final_path = local_dir.join(&safe_name);
    let part_path = local_dir.join(format!(".{}.nndesk.part", offer_id.0));

    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Download,
            file_name: safe_name,
            local_path: final_path.to_string_lossy().into_owned(),
            remote_path: remote_path.to_owned(),
            total_bytes,
            chunk_size: chunk_size.max(1),
            expected_blake3: Some(expected_hash),
        },
        Utc::now(),
    )?;
    task.id = offer_id;
    on_task_update(task.clone());

    let outcome = run_streaming_download_loop(
        stream,
        &part_path,
        &final_path,
        &mut task,
        expected_hash,
        ctrl,
        &mut on_task_update,
    )
    .await;

    if let Err(err) = outcome {
        if matches!(err, AppError::Cancelled(_)) {
            let _ = task.transition_to(TransferState::Cancelled, Utc::now());
        } else {
            let _ = task.mark_failed(err.to_string(), Utc::now());
        }
        on_task_update(task);
        return Err(err);
    }

    Ok(task)
}

/// 执行流式下载协议状态机（`Accept` → 64 KiB `Chunk` 写 `.part` 与增量 BLAKE3 → 原子重命名 → `Ack`）。
async fn run_streaming_download_loop<F>(
    stream: &dyn BulkStream,
    part_path: &Path,
    final_path: &Path,
    task: &mut TransferTask,
    expected_hash: [u8; 32],
    ctrl: &TransferFlowControl,
    on_task_update: &mut F,
) -> Result<(), AppError>
where
    F: FnMut(TransferTask),
{
    let transfer_id = task.id;
    let total_bytes = task.total_bytes;

    let (file, resume_offset, mut hasher) = prepare_download_part(part_path, total_bytes).await?;
    let mut writer = BufWriter::with_capacity(STREAMING_UPLOAD_CHUNK_BYTES, file);

    stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id,
            resume_offset,
        }))
        .await?;

    task.transition_to(TransferState::InProgress, Utc::now())?;
    if resume_offset > 0 {
        task.record_progress(resume_offset, Utc::now())?;
    }
    on_task_update(task.clone());

    let mut received = resume_offset;
    loop {
        wait_if_paused(
            task,
            &ctrl.cancel_flag,
            &ctrl.paused,
            &ctrl.pause_notify,
            on_task_update,
        )
        .await;
        let cancelled_fut = ctrl.cancel_notify.notified();
        tokio::pin!(cancelled_fut);
        cancelled_fut.as_mut().enable();
        if ctrl.cancel_flag.load(Ordering::Acquire) {
            let reason = "用户取消了文件下载".to_owned();
            let _ = stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id,
                    reason: reason.clone(),
                }))
                .await;
            drop(writer);
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AppError::Cancelled(reason));
        }

        let maybe_frame = tokio::select! {
            _ = cancelled_fut => {
                let reason = "用户取消了文件下载".to_owned();
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                        transfer_id,
                        reason: reason.clone(),
                    }))
                    .await;
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Cancelled(reason));
            }
            res = stream.recv_frame() => res?,
        };
        let Some(frame) = maybe_frame else {
            let _ = writer.flush().await;
            return Err(AppError::Transport("文件下载流在完成前意外中断".to_owned()));
        };

        match frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: id,
                offset,
                data,
            }) if id == transfer_id => {
                let end_offset = offset.checked_add(data.len() as u64);
                if offset != received || end_offset.is_none_or(|end| end > total_bytes) {
                    let reason = "收到乱序或超出声明长度的下载分块".to_owned();
                    let _ = stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: reason.clone(),
                        }))
                        .await;
                    drop(writer);
                    let _ = tokio::fs::remove_file(part_path).await;
                    return Err(AppError::Transport(reason));
                }
                writer
                    .write_all(&data)
                    .await
                    .map_err(|err| AppError::Storage(format!("写入下载临时文件失败：{err}")))?;
                hasher.update(&data);
                received = end_offset.expect("checked end offset");
                task.record_progress(received, Utc::now())?;
                on_task_update(task.clone());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id: id,
                blake3_hash: complete_hash,
            }) if id == transfer_id => {
                writer
                    .flush()
                    .await
                    .map_err(|err| AppError::Storage(format!("冲刷下载缓冲失败：{err}")))?;
                let _ = writer.get_ref().sync_data().await;
                drop(writer);

                task.transition_to(TransferState::Verifying, Utc::now())?;
                on_task_update(task.clone());

                let actual_hash = *hasher.finalize().as_bytes();
                if actual_hash != expected_hash || complete_hash != expected_hash {
                    let reason = "下载文件 BLAKE3 完整性校验失败".to_owned();
                    let _ = stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: reason.clone(),
                        }))
                        .await;
                    let _ = tokio::fs::remove_file(part_path).await;
                    return Err(AppError::Transport(reason));
                }

                if final_path.exists() {
                    let _ = tokio::fs::remove_file(final_path).await;
                }
                tokio::fs::rename(part_path, final_path)
                    .await
                    .map_err(|err| AppError::Storage(format!("原子重命名下载文件失败：{err}")))?;

                task.finish_verification(actual_hash, Utc::now())?;
                stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                        transfer_id,
                        next_offset: total_bytes,
                    }))
                    .await?;
                on_task_update(task.clone());
                return Ok(());
            }
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { reason, .. }) => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Cancelled(reason));
            }
            BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. }) => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Transport(format!("对端中止文件下载：{reason}")));
            }
            other => {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(AppError::Transport(format!(
                    "下载过程收到非预期传输帧：{other:?}"
                )));
            }
        }
    }
}

/// 打开或复用 `.nndesk.part` 下载临时文件，若已存在合法前缀则增量计算其 BLAKE3 供断点续传。
async fn prepare_download_part(
    part_path: &Path,
    total_bytes: u64,
) -> Result<(tokio::fs::File, u64, blake3::Hasher), AppError> {
    let mut hasher = blake3::Hasher::new();
    let existing_len = tokio::fs::metadata(part_path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);

    if existing_len > 0 && existing_len <= total_bytes {
        let mut reader = tokio::fs::File::open(part_path)
            .await
            .map_err(|err| AppError::Storage(format!("读取续传临时文件失败：{err}")))?;
        let mut buf = vec![0u8; STREAMING_UPLOAD_CHUNK_BYTES];
        let mut hashed = 0u64;
        while hashed < existing_len {
            let n = reader
                .read(&mut buf)
                .await
                .map_err(|err| AppError::Storage(format!("校验续传前缀失败：{err}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed = hashed.saturating_add(n as u64);
        }
        drop(reader);
        let mut file = OpenOptions::new()
            .write(true)
            .open(part_path)
            .await
            .map_err(|err| AppError::Storage(format!("以续传模式打开临时文件失败：{err}")))?;
        file.seek(SeekFrom::Start(hashed))
            .await
            .map_err(|err| AppError::Storage(format!("定位续传写偏移失败：{err}")))?;
        return Ok((file, hashed, hasher));
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|err| AppError::Storage(format!("创建下载临时文件失败：{err}")))?;
    Ok((file, 0, hasher))
}
