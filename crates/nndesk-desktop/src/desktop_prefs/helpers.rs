//! 偏好归一化、隔离环境检测、最近协助去重与原子 JSON 文件读写辅助（`desktop_prefs` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::ShareTicket;
use nndesk_domain::EndpointIdentity;
use nndesk_infrastructure::CONFIG_ROOT_ENV_VAR;
use serde::{Deserialize, Serialize};

use super::MAX_RECENT_ASSIST;

/// 归一化驱动偏好标识：去除首尾空白并将空串或 `"auto"` 折叠为 `None`（自动选择）。
pub(super) fn normalize_driver_pref(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
        .map(str::to_owned)
}

/// 检测当前进程是否处于 `NNDESK_CONFIG_ROOT` 隔离环境，隔离时绝不改写宿主机真实自启项或电源状态。
pub(super) fn is_isolated_config_root() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|val| !val.is_empty())
        .unwrap_or(false)
}

/// 按解析后的对端 `EndpointIdentity` 保序去重最近协助目标（保留首条最新记录，最多 `MAX_RECENT_ASSIST` 条），
/// 防止同一台设备因重启后动态端口变化产生多枚外观完全相同的 `nnd1:` 芯片。
pub fn deduplicate_recent_assist_targets(targets: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(targets.len().min(MAX_RECENT_ASSIST));
    for raw in targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonical_assist_target_key(trimmed);
        if seen.insert(key) {
            out.push(trimmed.to_owned());
            if out.len() >= MAX_RECENT_ASSIST {
                break;
            }
        }
    }
    out
}

/// 从协助目标字符串提取规范化去重键（票据或端点 ID 优先，其余保留原文）。
fn canonical_assist_target_key(trimmed: &str) -> String {
    let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
    if let Ok(ticket) = ShareTicket::decode(token) {
        return ticket.address.endpoint_id.as_str().to_owned();
    }
    if let Ok(endpoint_id) = EndpointIdentity::parse(token) {
        return endpoint_id.as_str().to_owned();
    }
    trimmed.to_owned()
}

/// 返回当前 Unix 毫秒时间戳（系统时钟回退时饱和为 `0`），供 LRU 淘汰排序使用。
pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 从磁盘读取并反序列化 JSON 文件，不存在或损坏时返回 `None`。
pub(super) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 将可序列化偏好值编码为 JSON，再通过同目录临时文件原子落盘。
pub(super) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| format!("序列化偏好失败：{err}"))?;
    write_raw_atomic(path, &bytes)
}

/// 委托基础设施层 `atomic_write_file` 原子替换目标路径，保证写入或替换失败时原文件保持完整。
pub(crate) fn write_raw_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    nndesk_infrastructure::storage::atomic::atomic_write_file(path, bytes)
        .map_err(|err| format!("原子写入偏好文件失败：{err}"))
}

/// 按事务前捕获的原始字节精确恢复偏好文件；此前不存在文件时删除当前文件。
pub(super) fn restore_raw_preference_file(
    path: &Path,
    previous: Option<&[u8]>,
) -> Result<(), String> {
    match previous {
        Some(bytes) => write_raw_atomic(path, bytes),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("删除新建偏好文件失败：{err}")),
        },
    }
}
