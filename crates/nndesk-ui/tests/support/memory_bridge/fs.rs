//! `InMemoryUiBridge` 的内存虚拟文件系统与批量传输队列辅助模块。
//!
//! 拆离自 `bridge_memory_ext.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::collections::HashMap;

use chrono::Utc;
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, DeviceId, TransferDirection, TransferState, TransferTask,
    TransferTaskSpec, TransportPathKind,
};

use super::helpers::InMemoryBridgeState;
use nndesk_ui::bridge::{
    FsDirectoryListing, RemoteFsEntry, RemoteFsEntryKind, TransferProgressItem,
};

/// 紧凑构造虚拟文件系统条目，消除表驱动初始化中的重复字段样板。
fn fs_entry(
    name: &str,
    path: &str,
    kind: RemoteFsEntryKind,
    size_bytes: u64,
    modified_unix_secs: i64,
) -> RemoteFsEntry {
    RemoteFsEntry {
        name: name.to_owned(),
        path: path.to_owned(),
        kind,
        size_bytes,
        modified_unix_secs,
    }
}

/// 构造内存态默认本机文件树（含「此电脑」根盘符与示例目录文件），供无磁盘测试稳定验证。
pub(super) fn default_local_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    use RemoteFsEntryKind::{Directory as Dir, Drive, File};
    HashMap::from([
        (
            String::new(),
            vec![
                fs_entry("本地磁盘 (C:)", r"C:\", Drive, 0, 0),
                fs_entry("桌面", r"C:\Users\Local\Desktop", Dir, 0, 1_735_000_000),
                fs_entry("下载", r"C:\Users\Local\Downloads", Dir, 0, 1_735_000_000),
            ],
        ),
        (
            r"C:\".to_owned(),
            vec![fs_entry("Users", r"C:\Users", Dir, 0, 1_735_000_000)],
        ),
        (
            r"C:\Users".to_owned(),
            vec![fs_entry("Local", r"C:\Users\Local", Dir, 0, 1_735_000_000)],
        ),
        (
            r"C:\Users\Local".to_owned(),
            vec![
                fs_entry("Desktop", r"C:\Users\Local\Desktop", Dir, 0, 1_735_000_000),
                fs_entry(
                    "Downloads",
                    r"C:\Users\Local\Downloads",
                    Dir,
                    0,
                    1_735_000_000,
                ),
            ],
        ),
        (
            r"C:\Users\Local\Desktop".to_owned(),
            vec![fs_entry(
                "release-notes.md",
                r"C:\Users\Local\Desktop\release-notes.md",
                File,
                4096,
                1_735_100_000,
            )],
        ),
        (
            r"C:\Users\Local\Downloads".to_owned(),
            vec![fs_entry(
                "archive.zip",
                r"C:\Users\Local\Downloads\archive.zip",
                File,
                2_097_152,
                1_735_200_000,
            )],
        ),
    ])
}

/// 构造内存态默认远端文件树，供双栏文件传输浏览器与单测校验跨端列目录与新建文件夹闭环。
pub(super) fn default_remote_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    use RemoteFsEntryKind::{Directory as Dir, Drive, File};
    HashMap::from([
        (
            String::new(),
            vec![
                fs_entry("系统盘 (C:)", r"C:\", Drive, 0, 0),
                fs_entry("工作盘 (D:)", r"D:\", Drive, 0, 0),
                fs_entry("桌面", r"C:\Users\Remote\Desktop", Dir, 0, 1_735_000_000),
            ],
        ),
        (
            r"C:\".to_owned(),
            vec![fs_entry("Users", r"C:\Users", Dir, 0, 1_735_000_000)],
        ),
        (
            r"D:\".to_owned(),
            vec![fs_entry("Work", r"D:\Work", Dir, 0, 1_735_000_000)],
        ),
        (
            r"D:\Work".to_owned(),
            vec![fs_entry(
                "report.pdf",
                r"D:\Work\report.pdf",
                File,
                524_288,
                1_735_300_000,
            )],
        ),
        (
            r"C:\Users\Remote\Desktop".to_owned(),
            vec![fs_entry(
                "remote-log.txt",
                r"C:\Users\Remote\Desktop\remote-log.txt",
                File,
                16_384,
                1_735_400_000,
            )],
        ),
    ])
}

/// 读取内存文件树指定路径的目录快照并自动推导父目录路径。
pub(super) fn list_fs_dir(
    fs_tree: &HashMap<String, Vec<RemoteFsEntry>>,
    path: &str,
) -> Result<FsDirectoryListing, String> {
    let normalized = normalize_fs_path(path);
    let entries = fs_tree
        .get(&normalized)
        .cloned()
        .ok_or_else(|| "目录不存在：{path}".to_owned().replace("{path}", path))?;
    let parent = compute_parent_path(&normalized);
    Ok(FsDirectoryListing {
        path: normalized,
        parent,
        entries,
    })
}

/// 在内存文件树指定父目录下创建新子文件夹，校验名称合法性与重名冲突。
pub(super) fn create_fs_dir(
    fs_tree: &mut HashMap<String, Vec<RemoteFsEntry>>,
    parent_path: &str,
    name: &str,
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err("文件夹名称不合法，不能包含路径分隔符".to_owned());
    }
    let normalized_parent = normalize_fs_path(parent_path);
    if normalized_parent.is_empty() {
        return Err("不能在「此电脑」根视图直接新建文件夹".to_owned());
    }
    let children = fs_tree.get_mut(&normalized_parent).ok_or_else(|| {
        "父目录不存在：{path}"
            .to_owned()
            .replace("{path}", parent_path)
    })?;
    if children
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(trimmed))
    {
        return Err("文件夹「{name}」已存在"
            .to_owned()
            .replace("{name}", trimmed));
    }
    let created_path = join_mock_path(&normalized_parent, trimmed);
    children.push(RemoteFsEntry {
        name: trimmed.to_owned(),
        path: created_path.clone(),
        kind: RemoteFsEntryKind::Directory,
        size_bytes: 0,
        modified_unix_secs: Utc::now().timestamp(),
    });
    fs_tree.entry(created_path.clone()).or_default();
    Ok(created_path)
}

/// 在内存态构造指定方向与目标目录的批量文件传输任务。
pub(super) fn enqueue_dir_transfers(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    direction: TransferDirection,
    source_paths: Vec<String>,
    target_dir: String,
) -> Result<Vec<TransferProgressItem>, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    if source_paths.is_empty() {
        return Err("请至少选择一个待传输文件".to_owned());
    }
    let target_trimmed = target_dir.trim();
    if target_trimmed.is_empty() {
        return Err("目标目录不能为空".to_owned());
    }
    let now = Utc::now();
    let mut created = Vec::new();
    for src in source_paths {
        let file_name = src
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("file.bin")
            .to_owned();
        let dest = join_mock_path(target_trimmed, &file_name);
        let (local_path, remote_path) = match direction {
            TransferDirection::Upload => (src, dest),
            TransferDirection::Download => (dest, src),
        };
        let task = TransferTask::new(
            TransferTaskSpec {
                direction,
                file_name,
                local_path,
                remote_path,
                total_bytes: 1_048_576,
                chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
                expected_blake3: None,
            },
            now,
        )
        .map_err(|err| err.to_string())?;
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind: TransportPathKind::DirectLan,
        };
        state.transfers.push(item.clone());
        created.push(item);
    }
    Ok(created)
}

/// 批量暂停全部处于 `InProgress` 状态的内存传输任务。
pub(super) fn pause_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::InProgress {
            let _ = item.task.transition_to(TransferState::Paused, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 批量恢复全部处于 `Paused` 状态的内存传输任务。
pub(super) fn resume_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::Paused {
            let _ = item.task.transition_to(TransferState::InProgress, now);
        }
    }
}

/// 批量取消全部未完结的内存传输任务。
pub(super) fn cancel_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        ) {
            let _ = item.task.transition_to(TransferState::Cancelled, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 清除全部已完成、已取消与已失败的内存传输记录。
pub(super) fn clear_finished_transfers(state: &mut InMemoryBridgeState) {
    state.transfers.retain(|item| {
        !matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });
}

/// 规整模拟目录路径（保留 Windows 盘符根如 `C:\`，去除普通子目录末尾分隔符）。
fn normalize_fs_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 3 && trimmed.as_bytes()[1] == b':' && trimmed.ends_with(['\\', '/']) {
        return format!("{}:\\", &trimmed[..1]);
    }
    if trimmed == "/" {
        return "/".to_owned();
    }
    trimmed.trim_end_matches(['\\', '/']).to_owned()
}

/// 推导内存模拟路径的上级目录；盘符根或 `/` 的上级为 `None`（回到「此电脑」）。
fn compute_parent_path(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    if path.len() == 3 && path.as_bytes()[1] == b':' && path.ends_with('\\') {
        return None;
    }
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let idx = path.rfind(sep)?;
    let prefix = &path[..idx];
    if prefix.is_empty() {
        return Some("/".to_owned());
    }
    if prefix.len() == 2 && prefix.as_bytes()[1] == b':' {
        return Some(format!("{prefix}\\"));
    }
    Some(prefix.to_owned())
}

/// 拼接父目录与子名称，兼容 Windows 反斜杠与 Unix 正斜杠风格。
fn join_mock_path(parent: &str, name: &str) -> String {
    let sep = if parent.contains('\\') || parent.contains(':') {
        '\\'
    } else {
        '/'
    };
    if parent.ends_with(['\\', '/']) {
        format!("{parent}{name}")
    } else {
        format!("{parent}{sep}{name}")
    }
}
