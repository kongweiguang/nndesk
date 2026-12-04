//! 虚拟麦克风录音端点识别分级、多路同名端点去重与 `audio_endpoint_state.json` 崩溃安全持久化子模块。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_domain::AudioDeviceBrief;
use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程共享的默认麦克风原始端点备份文件名。
pub const AUDIO_ENDPOINT_STATE_FILENAME: &str = "audio_endpoint_state.json";

/// `audio_endpoint_state.json` 当前 schema 版本。
pub const AUDIO_ENDPOINT_STATE_SCHEMA_VERSION: u32 = 1;

const MAX_AUDIO_STATE_BYTES: u64 = 512 * 1024;

/// 计算指定配置根目录下 `audio_endpoint_state.json` 完整路径。
pub fn audio_endpoint_state_path(config_root: &Path) -> PathBuf {
    config_root.join(AUDIO_ENDPOINT_STATE_FILENAME)
}

/// 枚举到的单个录音输入设备摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CaptureEndpointInfo {
    /// Windows MMDevice Endpoint ID（如 `{0.0.1.00000000}.{...}`）。
    pub id: String,
    /// 设备友好名称（如 `CABLE Output (VB-Audio Virtual Cable)` 或 `Microphone (Realtek Audio)`）。
    pub friendly_name: String,
    /// 是否属于已知虚拟声卡录音端点。
    pub is_virtual_mic: bool,
    /// 虚拟麦克风选择优先级（数值越小越优先；物理麦克风为 `None`）。
    pub virtual_rank: Option<u8>,
}

/// 当前系统各角色默认录音设备 Endpoint ID 快照。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DefaultCaptureSnapshot {
    pub console_id: Option<String>,
    pub communications_id: Option<String>,
    pub multimedia_id: Option<String>,
}

/// 原子持久化至 `audio_endpoint_state.json` 的崩溃恢复记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersistedAudioEndpointState {
    pub schema_version: u32,
    pub original_console_id: Option<String>,
    pub original_communications_id: Option<String>,
    pub original_multimedia_id: Option<String>,
    pub active_virtual_endpoint_id: String,
    pub switched_at_unix_ms: i64,
}

/// 识别中英文虚拟声卡录音端点并返回优先级（`0` 最高，`None` 表示普通物理麦克风）。
pub fn classify_virtual_microphone_rank(friendly_name: &str) -> Option<u8> {
    let lower = friendly_name.to_lowercase();
    if lower.contains("nndesk")
        && (lower.contains("virtual") || lower.contains("mic") || lower.contains("虚拟"))
    {
        return Some(0);
    }
    if lower.contains("cable output")
        || lower.contains("vb-audio virtual cable")
        || lower.contains("vb-audio point")
    {
        return Some(1);
    }
    if lower.contains("steam streaming microphone") {
        return Some(2);
    }
    if lower.contains("voicemeeter out")
        || lower.contains("virtual audio cable")
        || lower.contains("scream")
    {
        return Some(3);
    }
    if lower.contains("todesk virtual audio")
        || lower.contains("gameviewer")
        || lower.contains("uu远程虚拟")
        || lower.contains("oray virtual")
        || lower.contains("virtual microphone")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟麦克风")
    {
        return Some(4);
    }
    None
}

/// 判断播放输出设备名称是否属于已知中英文虚拟扬声器端点。
pub fn is_virtual_render_endpoint_name(friendly_name: &str) -> bool {
    let lower = friendly_name.to_lowercase();
    classify_virtual_microphone_rank(friendly_name).is_some()
        || lower.contains("virtual")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟扬声器")
}

/// 对音频输入/输出设备列表做保序去重：消除多路 DP/HDMI（如 NVIDIA HDA）同名重复 Pin，冲突时优先保留 `is_default` 活跃端点。
pub fn deduplicate_audio_device_briefs(devices: Vec<AudioDeviceBrief>) -> Vec<AudioDeviceBrief> {
    let mut out: Vec<AudioDeviceBrief> = Vec::with_capacity(devices.len());
    for candidate in devices {
        let cid = candidate.id.trim();
        let cname = candidate.name.trim();
        if cid.is_empty() && cname.is_empty() {
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|item| {
            (!cid.is_empty() && item.id.trim().eq_ignore_ascii_case(cid))
                || (!cname.is_empty() && item.name.trim().eq_ignore_ascii_case(cname))
        }) {
            if candidate.is_default && !existing.is_default {
                *existing = candidate;
            }
            continue;
        }
        out.push(candidate);
    }
    out
}

/// 从在线录音端点列表中挑选最佳虚拟麦克风（支持按指定 ID/名称子串优先匹配）。
pub fn select_best_virtual_microphone<'a>(
    endpoints: &'a [CaptureEndpointInfo],
    preferred_id_or_name: Option<&str>,
) -> Option<&'a CaptureEndpointInfo> {
    if let Some(pref) = preferred_id_or_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pref_lower = pref.to_lowercase();
        if let Some(exact) = endpoints.iter().find(|ep| {
            ep.id.eq_ignore_ascii_case(pref)
                || ep.friendly_name.to_lowercase().contains(&pref_lower)
        }) {
            return Some(exact);
        }
    }
    endpoints
        .iter()
        .filter(|ep| ep.is_virtual_mic)
        .min_by_key(|ep| {
            (
                ep.virtual_rank.unwrap_or(u8::MAX),
                ep.friendly_name.as_str(),
            )
        })
}

/// 从磁盘加载 `audio_endpoint_state.json`；若文件不存在则返回 `Ok(None)`。
pub(crate) fn load_audio_state(
    path: &Path,
) -> Result<Option<PersistedAudioEndpointState>, InfraError> {
    ensure_regular_or_missing(path)?;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取麦克风恢复状态元数据", err)),
    };
    if meta.len() > MAX_AUDIO_STATE_BYTES {
        return Err(InfraError::CorruptConfiguration {
            path: path.display().to_string(),
            reason: "麦克风恢复状态文件异常过大".to_owned(),
        });
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取麦克风恢复状态文件", err)),
    };
    let parsed: PersistedAudioEndpointState =
        serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
            path: path.display().to_string(),
            reason: format!("解析 audio_endpoint_state.json 失败：{err}"),
        })?;
    Ok(Some(parsed))
}

/// 原子持久化写入 `audio_endpoint_state.json`（`sync_all` + `rename`）。
pub(crate) fn save_audio_state(
    path: &Path,
    state: &PersistedAudioEndpointState,
) -> Result<(), InfraError> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|err| InfraError::SystemControl {
        action: "save_audio_endpoint_state",
        reason: format!("序列化 audio_endpoint_state.json 失败：{err}"),
    })?;
    atomic_write_file(path, &bytes)
}

/// 幂等删除已成功恢复的 `audio_endpoint_state.json`。
pub(crate) fn remove_audio_state(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io("清理麦克风恢复状态文件", err)),
    }
}
