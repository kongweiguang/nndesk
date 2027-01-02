//! XDG Desktop Portal token 生成、流元数据字典解析与 `restore_token` 磁盘持久化辅助子模块。
//!
//! 拆离自 `linux_wayland.rs` 以隔离纯解析/IO 细节与 D-Bus 异步状态机。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use nndesk_session_core::AppError;
use zbus::{
    Connection,
    zvariant::{Array, Dict, ObjectPath, OwnedValue, Structure, Value},
};

use super::WaylandPortalStreamInfo;
use crate::capture::linux_session::{
    LinuxSessionEnv, legacy_portal_restore_token_path, portal_restore_token_path,
    resolve_portal_token_dir,
};

static REQUEST_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// 按 XDG Portal 规范由当前 D-Bus 唯一名和 `handle_token` 预测 `Request` 对象路径。
pub(super) fn build_predicted_request_path(
    conn: &Connection,
    handle_token: &str,
) -> Result<String, AppError> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| AppError::Media("D-Bus 连接尚未分配 unique_name".to_owned()))?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

/// 生成进程内单调递增且跨进程不易碰撞的 Portal token。
pub(super) fn next_unique_token(prefix: &str) -> String {
    let seq = REQUEST_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

/// 从 `Start` 响应字典解析 `streams: a(ua{sv})` 并按显示器坐标 `(pos_x, pos_y)` 稳定排序。
pub(super) fn parse_portal_streams(
    results: &HashMap<String, OwnedValue>,
) -> Vec<WaylandPortalStreamInfo> {
    let Some(raw_streams) = results.get("streams") else {
        return Vec::new();
    };
    let Ok(arr) = <&Array<'_>>::try_from(raw_streams) else {
        return Vec::new();
    };

    let mut streams = Vec::with_capacity(arr.len());
    for elem in arr.iter() {
        let Ok(entry_struct) = <&Structure<'_>>::try_from(elem) else {
            continue;
        };
        let fields = entry_struct.fields();
        if fields.len() < 2 {
            continue;
        }
        let Ok(node_id) = u32::try_from(&fields[0]) else {
            continue;
        };
        let props_dict = <&Dict<'_, '_>>::try_from(&fields[1]).ok();
        let (width, height) = props_dict
            .and_then(|d| extract_i32_pair_from_dict(d, "size"))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(|(w, h)| (w as u32, h as u32))
            .unwrap_or((1920, 1080));
        let (pos_x, pos_y) = props_dict
            .and_then(|d| extract_i32_pair_from_dict(d, "position"))
            .unwrap_or((0, 0));
        let name = format!("Wayland-PW-{node_id} ({width}x{height})");
        streams.push(WaylandPortalStreamInfo {
            display_id: 0,
            pipewire_node_id: node_id,
            logical_width: width,
            logical_height: height,
            pos_x,
            pos_y,
            name,
        });
    }

    streams.sort_by(|a, b| a.pos_x.cmp(&b.pos_x).then_with(|| a.pos_y.cmp(&b.pos_y)));
    for (idx, item) in streams.iter_mut().enumerate() {
        item.display_id = u16::try_from(idx).unwrap_or(u16::MAX);
    }
    streams
}

/// 从 D-Bus `a{sv}` 字典中解析指定键对应的 `(i32, i32)` 结构（如 `size` 或 `position`）。
fn extract_i32_pair_from_dict(dict: &Dict<'_, '_>, target_key: &str) -> Option<(i32, i32)> {
    for (k, v) in dict.iter() {
        let Ok(key_str) = <&str>::try_from(k) else {
            continue;
        };
        if key_str != target_key {
            continue;
        }
        let inner = match v {
            Value::Value(boxed) => boxed.as_ref(),
            other => other,
        };
        if let Value::Structure(pair) = inner {
            let fields = pair.fields();
            if fields.len() >= 2 {
                let first = i32::try_from(&fields[0]).ok()?;
                let second = i32::try_from(&fields[1]).ok()?;
                return Some((first, second));
            }
        }
    }
    None
}

/// 从 `OwnedValue` 提取字符串（兼容 `String` 与 `ObjectPath`）。
pub(super) fn extract_string_from_owned_value(val: &OwnedValue) -> Option<String> {
    if let Ok(s) = <&str>::try_from(val) {
        return Some(s.to_owned());
    }
    <&ObjectPath<'_>>::try_from(val)
        .ok()
        .map(|p| p.as_str().to_owned())
}

/// 解析本会话对应的 Portal `restore_token` 落盘路径，并在首次升级时平滑迁移旧版无后缀文件。
pub(super) fn resolve_token_file_path(env: &LinuxSessionEnv) -> Option<PathBuf> {
    let xdg_data_home = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let base_dir = resolve_portal_token_dir(xdg_data_home.as_deref(), home.as_deref())?;
    let suffixed = portal_restore_token_path(&base_dir, env.xdg_session_desktop.as_deref());
    let legacy = legacy_portal_restore_token_path(&base_dir);
    if !suffixed.exists() && legacy.exists() {
        let _ = fs::rename(&legacy, &suffixed);
    }
    Some(suffixed)
}

/// 从磁盘读取保存的 `restore_token`。
pub(super) fn load_restore_token_from_disk(path: &std::path::Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// 将新 `restore_token` 以 `0o600` 最小权限持久化到磁盘。
pub(super) fn save_restore_token_to_disk(
    path: &std::path::Path,
    token: &str,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, token)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// 按显示器 ID 选择目标 PipeWire 流索引，未命中时回退第 0 个流。
pub(super) fn select_stream_index(
    streams: &[WaylandPortalStreamInfo],
    display_id: Option<u16>,
) -> usize {
    if let Some(id) = display_id
        && let Some(idx) = streams.iter().position(|s| s.display_id == id)
    {
        return idx;
    }
    0
}
