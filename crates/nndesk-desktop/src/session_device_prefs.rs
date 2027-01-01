//! 主控本机按规范化端点 ID 分层的会话媒体偏好持久化（`session_device_prefs.json`）：
//! - 以规范化 `endpoint_id` 字符串作为唯一主键（`by_endpoint_id: BTreeMap<String, DeviceSessionPrefs>`），
//!   消除原 `by_device_id` 与 BLAKE3 `by_endpoint_hash` 双表冗余；
//! - 存储绑定本机硬件环境的 `audio_volume`、`prefer_hardware_codec`，以及未入库设备（如未收藏 `LanMdns` / 快速协助）
//!   的 `desired_profile` 兜底；
//! - 落盘统一委托 `nndesk_infrastructure::storage::atomic::atomic_write_file`，杜绝手写 `.tmp` 竞态。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_domain::{DeviceId, EndpointIdentity, StreamProfile};
use nndesk_infrastructure::storage::atomic::atomic_write_file;
use serde::{Deserialize, Serialize};

/// 单机设备媒体偏好持久化文件名。
pub const SESSION_DEVICE_PREFS_FILE: &str = "session_device_prefs.json";
/// 端点偏好表允许保留的最大 LRU 条目数。
pub const MAX_DEVICE_MEDIA_PREFS: usize = 256;

/// 默认本地播放音量（100%）。
const fn default_audio_volume() -> f32 {
    1.0
}

/// 返回当前 Unix 毫秒时间戳，供 LRU 淘汰比较使用。
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// 将 `f32` 音量安全钳制至 `[0.0, 1.0]`，异常 `NaN`/无穷大回退为 `1.0`。
pub fn clamp_audio_volume(raw: f32) -> f32 {
    if raw.is_finite() {
        raw.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// 联合本机全局硬解开关、启动硬解门禁与单设备记忆偏好计算当次会话实际生效的硬解策略。
///
/// 设计约束：全局关闭或环境禁用时返回 `false`，但调用方绝不因此改写单设备已持久化的 `prefer_hardware_codec`。
pub const fn effective_prefer_hardware_codec(
    global_hw_enabled: bool,
    global_hw_allowed: bool,
    device_pref: Option<bool>,
) -> bool {
    if !global_hw_enabled || !global_hw_allowed {
        return false;
    }
    match device_pref {
        Some(pref) => pref,
        None => true,
    }
}

/// 单台远端设备绑定本机环境的会话偏好条目（以规范化 `endpoint_id` 为唯一主键）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceSessionPrefs {
    #[serde(default = "default_audio_volume")]
    pub audio_volume: f32,
    #[serde(default)]
    pub prefer_hardware_codec: Option<bool>,
    #[serde(default)]
    pub desired_profile: Option<StreamProfile>,
    #[serde(default)]
    pub updated_at_unix_ms: u64,
}

impl Default for DeviceSessionPrefs {
    /// 构造默认单设备会话偏好（100% 音量、未显式覆盖硬解与期望画质）。
    fn default() -> Self {
        Self {
            audio_volume: 1.0,
            prefer_hardware_codec: None,
            desired_profile: None,
            updated_at_unix_ms: 0,
        }
    }
}

/// 按规范化 `endpoint_id` 索引与全局兜底的会话媒体偏好存储结构（序列化为 `session_device_prefs.json`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionDevicePrefsStore {
    #[serde(default)]
    pub by_endpoint_id: BTreeMap<String, DeviceSessionPrefs>,
    #[serde(default)]
    pub last_audio_volume: Option<f32>,
    #[serde(default)]
    pub last_prefer_hardware_codec: Option<bool>,
    #[serde(default)]
    pub last_desired_profile: Option<StreamProfile>,
}

impl SessionDevicePrefsStore {
    /// 从数据根目录加载 `session_device_prefs.json`；文件不存在或损坏时安全回退默认空表。
    pub fn load(root_dir: &Path) -> Self {
        let path = root_dir.join(SESSION_DEVICE_PREFS_FILE);
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut store: Self = serde_json::from_str(&raw).unwrap_or_default();
        store.sanitize();
        store
    }

    /// 委托基础设施层 `atomic_write_file` 原子落盘 `session_device_prefs.json`。
    pub fn save(&self, root_dir: &Path) -> Result<(), String> {
        let target = root_dir.join(SESSION_DEVICE_PREFS_FILE);
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("序列化按设备媒体偏好失败：{err}"))?;
        atomic_write_file(&target, json.as_bytes())
            .map_err(|err| format!("原子写入按设备媒体偏好失败：{err}"))
    }

    /// 归一化内存中的音量范围并执行 LRU 上限修剪。
    fn sanitize(&mut self) {
        for entry in self.by_endpoint_id.values_mut() {
            entry.audio_volume = clamp_audio_volume(entry.audio_volume);
        }
        self.last_audio_volume = self.last_audio_volume.map(clamp_audio_volume);
        evict_lru(&mut self.by_endpoint_id, MAX_DEVICE_MEDIA_PREFS);
    }

    /// 按「端点精确 → 全局最近 → `1.0`」解析初始本地播放音量。
    pub fn resolve_audio_volume(
        &self,
        _device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> f32 {
        endpoint_id
            .and_then(|ep| self.by_endpoint_id.get(ep.as_str()))
            .map(|entry| clamp_audio_volume(entry.audio_volume))
            .or(self.last_audio_volume.map(clamp_audio_volume))
            .unwrap_or(1.0)
    }

    /// 按端点精确解析硬编解偏好：已保存设备（`device_id.is_some()`）或已命中条目绝不回退
    /// `last_prefer_hardware_codec`（返回 `None` 跟随全局），避免坏 GPU 设备 B 污染正常设备 A/C。
    pub fn resolve_prefer_hardware_codec(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<bool> {
        if let Some(ep) = endpoint_id
            && let Some(entry) = self.by_endpoint_id.get(ep.as_str())
        {
            return entry.prefer_hardware_codec;
        }
        if device_id.is_some() {
            return None;
        }
        self.last_prefer_hardware_codec
    }

    /// 解析指定端点兜底记忆的期望串流配置（覆盖未收藏 `LanMdns` 设备与快速协助会话）。
    pub fn resolve_desired_profile(
        &self,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<StreamProfile> {
        endpoint_id
            .and_then(|ep| self.by_endpoint_id.get(ep.as_str()))
            .and_then(|entry| entry.desired_profile.clone())
    }

    /// 解析无 `DeviceId` 临时协助会话的全局期望串流配置兜底。
    pub fn resolve_last_desired_profile(&self) -> Option<StreamProfile> {
        self.last_desired_profile.clone()
    }

    /// 记录指定端点的本地播放音量并同步更新全局兜底。
    pub fn set_audio_volume(
        &mut self,
        _device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        volume: f32,
    ) {
        let clamped = clamp_audio_volume(volume);
        let stamp = now_unix_ms();
        self.last_audio_volume = Some(clamped);
        self.update_entry(endpoint_id, stamp, |entry| {
            entry.audio_volume = clamped;
        });
    }

    /// 记录指定端点的硬编解偏好；仅无 `DeviceId` 的临时会话更新全局兜底，
    /// 避免在单一坏 GPU 设备上关闭硬解时污染其他已保存或新建设备。
    pub fn set_prefer_hardware_codec(
        &mut self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        prefer_hw: bool,
    ) {
        let stamp = now_unix_ms();
        if device_id.is_none() {
            self.last_prefer_hardware_codec = Some(prefer_hw);
        }
        self.update_entry(endpoint_id, stamp, |entry| {
            entry.prefer_hardware_codec = Some(prefer_hw);
        });
    }

    /// 记录指定端点的兜底期望串流配置（用于 `update_device_default_profile` 返回 `Ok(false)` 的未入库节点）。
    pub fn set_desired_profile(
        &mut self,
        endpoint_id: Option<&EndpointIdentity>,
        profile: StreamProfile,
    ) {
        let stamp = now_unix_ms();
        if endpoint_id.is_none() {
            self.last_desired_profile = Some(profile);
            return;
        }
        self.update_entry(endpoint_id, stamp, |entry| {
            entry.desired_profile = Some(profile.clone());
        });
    }

    /// 记录最近一次无 `DeviceId` 临时会话的用户期望串流配置兜底。
    pub fn set_last_desired_profile(&mut self, profile: StreamProfile) {
        self.last_desired_profile = Some(profile);
    }

    /// 删除设备时联动清理其在 `by_endpoint_id` 中的本机媒体偏好。
    pub fn remove_device(
        &mut self,
        _device_id: DeviceId,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> bool {
        endpoint_id.is_some_and(|ep| self.by_endpoint_id.remove(ep.as_str()).is_some())
    }

    /// 更新或创建目标规范化端点键对应的偏好条目并执行 256 条 LRU 淘汰。
    fn update_entry(
        &mut self,
        endpoint_id: Option<&EndpointIdentity>,
        stamp: u64,
        mut apply: impl FnMut(&mut DeviceSessionPrefs),
    ) {
        if let Some(ep) = endpoint_id {
            let entry = self
                .by_endpoint_id
                .entry(ep.as_str().to_owned())
                .or_default();
            apply(entry);
            entry.updated_at_unix_ms = stamp;
            evict_lru(&mut self.by_endpoint_id, MAX_DEVICE_MEDIA_PREFS);
        }
    }
}

/// 当映射条目数超过 `max_entries` 时，按最旧 `updated_at_unix_ms`（同戳按键名确定性排序）逐条淘汰。
fn evict_lru(map: &mut BTreeMap<String, DeviceSessionPrefs>, max_entries: usize) {
    while map.len() > max_entries {
        let oldest = map
            .iter()
            .min_by(|(ka, va), (kb, vb)| {
                va.updated_at_unix_ms
                    .cmp(&vb.updated_at_unix_ms)
                    .then_with(|| ka.cmp(kb))
            })
            .map(|(k, _)| k.clone());
        match oldest {
            Some(key) => {
                map.remove(&key);
            }
            None => break,
        }
    }
}
