//! 被控端 Plane 3 远端文件浏览器处理器（UU 风格双栏“此电脑”盘符/快捷目录枚举、目录浏览与安全新建目录）。
//!
//! 设计约束：
//! - 严格校验 `AccessMode::FullControl && allow_file_transfer`，观看模式或策略禁用时返回协议级错误帧并关闭流；
//! - 所有文件系统阻塞 I/O 统一下沉至 `tokio::task::spawn_blocking`，避免慢速网络盘或光驱卡死 Tokio 异步调度器；
//! - `ListDir` 与 `CreateDir` 均拒绝 `..` 路径穿越，`CreateDir` 同时复用文件名安全校验拦截路径分隔符与 Windows 保留设备名。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering as CmpOrdering,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use nndesk_application::ports::transport::BulkStream;
use nndesk_domain::AccessMode;
use nndesk_protocol::{BulkFrame, FileBrowserFrame, RemoteFsEntry, RemoteFsEntryKind};
use tokio_util::sync::CancellationToken;

use crate::bulk_handler::sanitize_safe_file_name;

/// 处理单条 Plane 3 `FileBrowser` 批量流，支持单流多请求复用并在取消或对端关闭时优雅收尾。
/// 优先校验 `FullControl && allow_file_transfer` 权限，未授权时针对首帧回发明确错误响应而非静默断开。
pub async fn handle_file_browser_stream(
    stream: Box<dyn BulkStream>,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    cancel: CancellationToken,
) {
    if granted_mode != AccessMode::FullControl || !allow_file_transfer {
        let reason = if granted_mode != AccessMode::FullControl {
            "观看模式会话禁止浏览被控端文件系统".to_owned()
        } else {
            "被控端策略已禁用文件传输与文件浏览".to_owned()
        };
        reject_file_browser_request(&*stream, reason).await;
        let _ = stream.close().await;
        return;
    }

    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(_) => break,
            }
        };

        let response = match frame {
            BulkFrame::FileBrowser(FileBrowserFrame::ListRoots) => {
                match tokio::task::spawn_blocking(list_roots_blocking).await {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path: String::new(),
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!("枚举被控端根目录任务异常：{err}")),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::ListDir { path }) => {
                let target = path.clone();
                match tokio::task::spawn_blocking(move || list_directory_blocking(&target)).await {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path,
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!("读取被控端目录任务异常：{err}")),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::CreateDir { parent_path, name }) => {
                let fallback_path = parent_path.clone();
                match tokio::task::spawn_blocking(move || {
                    create_directory_blocking(&parent_path, &name)
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::OpResult {
                        ok: false,
                        path: fallback_path,
                        error: Some(format!("创建被控端目录任务异常：{err}")),
                    },
                }
            }
            _ => break,
        };

        if stream
            .send_frame(&BulkFrame::FileBrowser(response))
            .await
            .is_err()
        {
            break;
        }
    }

    let _ = stream.close().await;
}

/// 在权限不足或策略禁用时读取首帧并回发对应类型的拒绝响应，避免主控端文件面板长时间等待超时。
pub(crate) async fn reject_file_browser_request(stream: &dyn BulkStream, reason: String) {
    let Ok(Some(BulkFrame::FileBrowser(req))) = stream.recv_frame().await else {
        return;
    };
    let reply = match req {
        FileBrowserFrame::ListRoots => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::ListDir { path } => FileBrowserFrame::DirListing {
            path,
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::CreateDir { parent_path, .. } => FileBrowserFrame::OpResult {
            ok: false,
            path: parent_path,
            error: Some(reason),
        },
        _ => return,
    };
    let _ = stream.send_frame(&BulkFrame::FileBrowser(reply)).await;
}

/// 枚举被控端“此电脑”盘符与常用用户快捷目录（桌面、我的文档、下载、图片、视频、音乐）。
/// 快捷目录仅在真实存在时加入列表，盘符按 `A:\..Z:\`（Windows）或 `/`（Unix）枚举。
pub fn list_roots_blocking() -> FileBrowserFrame {
    let mut entries = Vec::new();

    #[cfg(windows)]
    {
        if let Some(home) = resolve_user_home_dir() {
            append_quick_dirs(&home, &mut entries);
        }
        for letter in b'A'..=b'Z' {
            let root_str = format!("{}:\\", letter as char);
            let root_path = Path::new(&root_str);
            if root_path.exists() {
                entries.push(RemoteFsEntry {
                    name: root_str.clone(),
                    path: root_str,
                    kind: RemoteFsEntryKind::Drive,
                    size_bytes: 0,
                    modified_unix_secs: 0,
                });
            }
        }
    }

    #[cfg(not(windows))]
    {
        entries.push(RemoteFsEntry {
            name: "/".to_owned(),
            path: "/".to_owned(),
            kind: RemoteFsEntryKind::Drive,
            size_bytes: 0,
            modified_unix_secs: 0,
        });
        if let Some(home) = resolve_user_home_dir() {
            if home.is_dir() {
                entries.push(RemoteFsEntry {
                    name: "主目录".to_owned(),
                    path: home.to_string_lossy().into_owned(),
                    kind: RemoteFsEntryKind::Directory,
                    size_bytes: 0,
                    modified_unix_secs: dir_modified_unix_secs(&home),
                });
            }
            append_quick_dirs(&home, &mut entries);
        }
    }

    FileBrowserFrame::DirListing {
        path: String::new(),
        parent: None,
        entries,
        error: None,
    }
}

/// 列出指定目录的直接子项并按“目录优先 + 名称字典序”排序；拒绝含 `..` 相对回溯组件的越权路径，
/// 盘符根或 `/` 的 `parent` 返回 `Some("")` 以便一键返回“此电脑”。
pub fn list_directory_blocking(raw_path: &str) -> FileBrowserFrame {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return list_roots_blocking();
    }

    let target = Path::new(trimmed);
    if target
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
        || trimmed.split(['/', '\\']).any(|seg| seg == "..")
    {
        return FileBrowserFrame::DirListing {
            path: trimmed.to_owned(),
            parent: None,
            entries: Vec::new(),
            error: Some("目录路径不得包含相对回溯组件 `..`".to_owned()),
        };
    }

    let parent = compute_parent_path(target);
    let read_dir = match std::fs::read_dir(target) {
        Ok(iter) => iter,
        Err(err) => {
            return FileBrowserFrame::DirListing {
                path: trimmed.to_owned(),
                parent,
                entries: Vec::new(),
                error: Some(format!("无法读取目录 {trimmed}：{err}")),
            };
        }
    };

    let mut entries = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let entry_path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => match std::fs::symlink_metadata(&entry_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            },
        };
        let is_dir = meta.is_dir();
        let kind = if is_dir {
            RemoteFsEntryKind::Directory
        } else {
            RemoteFsEntryKind::File
        };
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let modified_unix_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);

        entries.push(RemoteFsEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry_path.to_string_lossy().into_owned(),
            kind,
            size_bytes,
            modified_unix_secs,
        });
    }

    entries.sort_by(compare_fs_entries);

    FileBrowserFrame::DirListing {
        path: trimmed.to_owned(),
        parent,
        entries,
        error: None,
    }
}

/// 在指定父目录下安全新建子文件夹：严格校验 `name` 不含穿越或非法字符且父目录真实存在。
pub fn create_directory_blocking(parent_path: &str, name: &str) -> FileBrowserFrame {
    let trimmed_parent = parent_path.trim();
    if trimmed_parent.is_empty() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: String::new(),
            error: Some("父目录路径不能为空".to_owned()),
        };
    }

    let safe_name = match sanitize_safe_file_name(name) {
        Ok(valid) => valid,
        Err(err) => {
            return FileBrowserFrame::OpResult {
                ok: false,
                path: trimmed_parent.to_owned(),
                error: Some(err.to_string()),
            };
        }
    };

    let parent = Path::new(trimmed_parent);
    if parent
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some("父目录路径不得包含相对回溯组件 `..`".to_owned()),
        };
    }
    if !parent.is_dir() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!("目标父目录不存在或非目录：{trimmed_parent}")),
        };
    }

    let target = parent.join(&safe_name);
    if target.parent() != Some(parent) {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!("新建目录路径越出父目录：{safe_name}")),
        };
    }

    match std::fs::create_dir(&target) {
        Ok(()) => FileBrowserFrame::OpResult {
            ok: true,
            path: target.to_string_lossy().into_owned(),
            error: None,
        },
        Err(err) => FileBrowserFrame::OpResult {
            ok: false,
            path: target.to_string_lossy().into_owned(),
            error: Some(format!("创建文件夹失败：{err}")),
        },
    }
}

/// 计算目录浏览器的上级路径：盘符根或系统根返回 `Some("")` 以便跳转回“此电脑”根目录列表。
fn compute_parent_path(path: &Path) -> Option<String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ => Some(String::new()),
    }
}

/// 比较两条远端文件项顺序：盘符与文件夹始终排在普通文件之前，同类型按大小写不敏感字典序稳定排序。
fn compare_fs_entries(a: &RemoteFsEntry, b: &RemoteFsEntry) -> CmpOrdering {
    let rank = |kind: RemoteFsEntryKind| match kind {
        RemoteFsEntryKind::Drive => 0u8,
        RemoteFsEntryKind::Directory => 1u8,
        RemoteFsEntryKind::File => 2u8,
    };
    rank(a.kind)
        .cmp(&rank(b.kind))
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.name.cmp(&b.name))
}

/// 解析当前交互用户主目录（Windows 优先 `USERPROFILE`，Unix 使用 `HOME`）。
fn resolve_user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return Some(PathBuf::from(profile));
        }
        let drive = std::env::var("HOMEDRIVE").ok()?;
        let path = std::env::var("HOMEPATH").ok()?;
        let combined = format!("{drive}{path}");
        if combined.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(combined))
        }
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    }
}

/// 向根目录清单追加真实存在的常用用户快捷目录（桌面、我的文档、下载、图片、视频、音乐）。
fn append_quick_dirs(home: &Path, entries: &mut Vec<RemoteFsEntry>) {
    const QUICK_DIRS: &[(&str, &str)] = &[
        ("桌面", "Desktop"),
        ("我的文档", "Documents"),
        ("下载", "Downloads"),
        ("图片", "Pictures"),
        ("视频", "Videos"),
        ("音乐", "Music"),
    ];
    for (display_name, subdir) in QUICK_DIRS {
        let candidate = home.join(subdir);
        if candidate.is_dir() {
            entries.push(RemoteFsEntry {
                name: (*display_name).to_owned(),
                path: candidate.to_string_lossy().into_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: dir_modified_unix_secs(&candidate),
            });
        }
    }
}

/// 读取目录修改时间（秒级 UNIX 时间戳），读取失败时返回 `0` 以避免因元数据权限阻断列表。
fn dir_modified_unix_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}
