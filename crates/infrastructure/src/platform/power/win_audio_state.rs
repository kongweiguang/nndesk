//! 虚拟麦克风录音端点识别分级、多路同名端点去重与 `audio_endpoint_state.json` 崩溃安全持久化子模块。
//!
//! @author kongweiguang

mod pairing;

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_domain::AudioDeviceBrief;
use serde::{Deserialize, Serialize};

pub use self::pairing::{
    enumerate_paired_virtual_mic_devices, resolve_paired_virtual_mic_devices,
    select_best_virtual_microphone,
};
use crate::{
    error::InfraError,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程共享的默认麦克风原始端点备份文件名。
pub const AUDIO_ENDPOINT_STATE_FILENAME: &str = "audio_endpoint_state.json";

/// `audio_endpoint_state.json` 当前 schema 版本。
pub const AUDIO_ENDPOINT_STATE_SCHEMA_VERSION: u32 = 1;

const MAX_AUDIO_STATE_BYTES: u64 = 512 * 1024;

/// 常见虚拟音频线/虚拟麦克风渲染端点名称特征表（与 `nndesk-media::audio::devices` 保持严格一致）。
const VIRTUAL_MIC_RENDER_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio",
    "virtual cable",
    "blackhole",
    "voicemeeter",
    "nndesk virtual",
    "nndesk mic",
    "virtual mic",
    "steam streaming microphone",
    "gameviewer",
    "uuremote",
    "uu remote",
    "oray virtual",
    "虚拟音频",
    "虚拟声卡",
    "虚拟麦克风",
];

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

/// 虚拟声卡驱动家族分类，确保基础设施层默认麦克风切换与媒体层音频注入始终落在同一声卡家族。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualAudioFamily {
    Nndesk,
    VbCable,
    SteamStreaming,
    Voicemeeter,
    UuRemote,
    ToDesk,
    GenericVirtual,
}

impl VirtualAudioFamily {
    /// 返回虚拟声卡家族自动选择优先级（数值越小优先级越高）。
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Nndesk => 0,
            Self::VbCable => 1,
            Self::SteamStreaming => 2,
            Self::Voicemeeter => 3,
            Self::UuRemote => 4,
            Self::ToDesk => 5,
            Self::GenericVirtual => 6,
        }
    }

    /// 返回面向用户界面的中文驱动家族展示名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nndesk => "NNDesk 虚拟音频",
            Self::VbCable => "VB-Cable 虚拟声卡",
            Self::SteamStreaming => "Steam 虚拟声卡",
            Self::Voicemeeter => "VoiceMeeter 虚拟声卡",
            Self::UuRemote => "UU 远程虚拟音频",
            Self::ToDesk => "ToDesk 虚拟音频",
            Self::GenericVirtual => "通用虚拟声卡",
        }
    }
}

/// 严格同家族成对匹配的虚拟麦克风渲染端与录音端路由。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PairedVirtualMicRoute {
    /// 所属虚拟声卡家族。
    pub family: VirtualAudioFamily,
    /// 音频注入目标渲染设备唯一 ID。
    pub render_device_id: String,
    /// 音频注入目标渲染设备友好名称。
    pub render_device_name: String,
    /// 系统默认麦克风切换目标录音设备唯一 ID。
    pub capture_device_id: String,
    /// 系统默认麦克风切换目标录音设备友好名称。
    pub capture_device_name: String,
}

/// 纯函数：按中英文设备名称将虚拟音频端点归类至对应声卡家族；普通物理设备返回 `None`。
///
/// 排序约束：`VoiceMeeter` 必须在 `VB-Audio` 之前判断，防止 `VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)`
/// 被误归类为 `VbCable`。
pub fn classify_virtual_audio_family(friendly_name: &str) -> Option<VirtualAudioFamily> {
    let lower = friendly_name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("nndesk")
        && (lower.contains("virtual")
            || lower.contains("mic")
            || lower.contains("audio")
            || lower.contains("speaker")
            || lower.contains("虚拟"))
    {
        return Some(VirtualAudioFamily::Nndesk);
    }
    if lower.contains("voicemeeter") {
        return Some(VirtualAudioFamily::Voicemeeter);
    }
    if lower.contains("vb-audio") || lower.contains("cable input") || lower.contains("cable output")
    {
        return Some(VirtualAudioFamily::VbCable);
    }
    if lower.contains("steam streaming") {
        return Some(VirtualAudioFamily::SteamStreaming);
    }
    if lower.contains("uu远程虚拟")
        || lower.contains("uuremote")
        || lower.contains("uu remote")
        || lower.contains("gameviewer")
    {
        return Some(VirtualAudioFamily::UuRemote);
    }
    if lower.contains("todesk virtual audio")
        || lower.contains("oray virtual")
        || (lower.contains("todesk")
            && (lower.contains("virtual") || lower.contains("audio") || lower.contains("虚拟")))
    {
        return Some(VirtualAudioFamily::ToDesk);
    }
    if lower.contains("virtual audio")
        || lower.contains("virtual cable")
        || lower.contains("virtual mic")
        || lower.contains("virtual microphone")
        || lower.contains("virtual speaker")
        || lower.contains("blackhole")
        || lower.contains("scream")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟麦克风")
        || lower.contains("虚拟扬声器")
    {
        return Some(VirtualAudioFamily::GenericVirtual);
    }
    None
}

/// 识别中英文虚拟声卡录音端点并返回优先级（`0` 最高，`None` 表示普通物理麦克风）。
///
/// 根因约束：直接复用 `classify_virtual_audio_family` 作为唯一真值源，杜绝两套关键字表漂移导致
/// `VoiceMeeter Aux Output` / `BlackHole` / `Virtual Audio` 被误标为物理麦并污染崩溃恢复 WAL 备份。
pub fn classify_virtual_microphone_rank(friendly_name: &str) -> Option<u8> {
    classify_virtual_audio_family(friendly_name).map(VirtualAudioFamily::priority_rank)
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
