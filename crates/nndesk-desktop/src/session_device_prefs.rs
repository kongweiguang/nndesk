//! 主控本机按设备分层媒体偏好持久化（`session_device_prefs.json`）：
//! - 独立拆离自 `desktop_prefs.rs`（避免继续膨胀超 1000 行巨型文件），专门存储绑定本机硬件环境的偏好：
//!   本地播放音量 `audio_volume`、会话级硬件编解码偏好 `prefer_hardware_codec`，
//!   以及无 `DeviceId` 临时协助会话的全局期望串流配置兜底 `last_desired_profile`；
//! - 支持按 `DeviceId` 主键与 `EndpointIdentity` BLAKE3 摘要双轨索引，各维持 256 条 LRU 上限并支持删设备联动清理；
//! - 全局硬解开关关闭时当次按软解运行，但绝不覆写单设备已记忆的 `prefer_hardware_codec`。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_domain::{DeviceId, EndpointIdentity, StreamProfile};
use serde::{Deserialize, Serialize};

/// 单机设备媒体偏好持久化文件名。
pub const SESSION_DEVICE_PREFS_FILE: &str = "session_device_prefs.json";
/// 每个索引表（按 `DeviceId` / 按端点摘要）允许保留的最大 LRU 条目数。
pub const MAX_DEVICE_MEDIA_PREFS: usize = 256;
/// 进程内递增临时文件序号，消除并发 `spawn_blocking` 原子写盘踩踏同一 `.tmp` 文件的竞态。
static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// 计算节点标识的稳定十六进制 BLAKE3 摘要，避免在本地偏好 JSON 中直接散落原始节点 ID。
pub fn endpoint_prefs_key(endpoint_id: &EndpointIdentity) -> String {
    blake3::hash(endpoint_id.as_str().as_bytes())
        .to_hex()
        .to_string()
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

/// 单台远端设备绑定本机环境的媒体偏好条目。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceLocalMediaPrefs {
    #[serde(default = "default_audio_volume")]
    pub audio_volume: f32,
    #[serde(default)]
    pub prefer_hardware_codec: Option<bool>,
    #[serde(default)]
    pub updated_at_unix_ms: u64,
}

impl Default for DeviceLocalMediaPrefs {
    /// 构造默认单设备本机偏好（100% 音量、未显式覆盖硬解偏好）。
    fn default() -> Self {
        Self {
            audio_volume: 1.0,
            prefer_hardware_codec: None,
            updated_at_unix_ms: 0,
        }
    }
}

/// 按设备分层与全局兜底的本机媒体偏好存储结构（序列化为 `session_device_prefs.json`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionDevicePrefsStore {
    #[serde(default)]
    pub by_device_id: HashMap<String, DeviceLocalMediaPrefs>,
    #[serde(default)]
    pub by_endpoint_hash: HashMap<String, DeviceLocalMediaPrefs>,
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

    /// 以同目录唯一临时文件原子替换方式落盘 `session_device_prefs.json`（进程内序号防并发踩踏）。
    pub fn save(&self, root_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(root_dir).map_err(|err| format!("创建偏好目录失败：{err}"))?;
        let target = root_dir.join(SESSION_DEVICE_PREFS_FILE);
        let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = root_dir.join(format!(
            "{SESSION_DEVICE_PREFS_FILE}.{}.{seq}.tmp",
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("序列化按设备媒体偏好失败：{err}"))?;
        fs::write(&tmp, json.as_bytes())
            .map_err(|err| format!("写入按设备媒体偏好临时文件失败：{err}"))?;
        if let Err(rename_err) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("原子替换按设备媒体偏好失败：{rename_err}"));
        }
        Ok(())
    }

    /// 归一化内存中的音量范围并执行 LRU 上限修剪。
    fn sanitize(&mut self) {
        for entry in self.by_device_id.values_mut() {
            entry.audio_volume = clamp_audio_volume(entry.audio_volume);
        }
        for entry in self.by_endpoint_hash.values_mut() {
            entry.audio_volume = clamp_audio_volume(entry.audio_volume);
        }
        self.last_audio_volume = self.last_audio_volume.map(clamp_audio_volume);
        evict_lru(&mut self.by_device_id, MAX_DEVICE_MEDIA_PREFS);
        evict_lru(&mut self.by_endpoint_hash, MAX_DEVICE_MEDIA_PREFS);
    }

    /// 按「`DeviceId` 精确 → 端点摘要 → 全局最近 → `1.0`」三级优先级解析初始本地播放音量。
    pub fn resolve_audio_volume(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> f32 {
        self.lookup(device_id, endpoint_id)
            .map(|entry| clamp_audio_volume(entry.audio_volume))
            .or(self.last_audio_volume.map(clamp_audio_volume))
            .unwrap_or(1.0)
    }

    /// 按设备精确解析硬编解偏好：已保存设备（`device_id.is_some()`）或已命中条目绝不回退
    /// `last_prefer_hardware_codec`（返回 `None` 跟随全局），彻底杜绝坏 GPU 设备 B 污染正常设备 A/C。
    pub fn resolve_prefer_hardware_codec(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<bool> {
        if let Some(entry) = self.lookup(device_id, endpoint_id) {
            return entry.prefer_hardware_codec;
        }
        if device_id.is_some() {
            return None;
        }
        self.last_prefer_hardware_codec
    }

    /// 解析无 `DeviceId` 临时协助会话的全局期望串流配置兜底。
    pub fn resolve_last_desired_profile(&self) -> Option<StreamProfile> {
        self.last_desired_profile.clone()
    }

    /// 记录指定设备（及可选端点摘要）的本地播放音量并同步更新全局兜底。
    pub fn set_audio_volume(
        &mut self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        volume: f32,
    ) {
        let clamped = clamp_audio_volume(volume);
        let stamp = now_unix_ms();
        self.last_audio_volume = Some(clamped);
        self.update_entry(device_id, endpoint_id, stamp, |entry| {
            entry.audio_volume = clamped;
        });
    }

    /// 记录指定设备（及可选端点摘要）的硬编解偏好；仅无 `DeviceId` 的临时会话更新全局兜底，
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
        self.update_entry(device_id, endpoint_id, stamp, |entry| {
            entry.prefer_hardware_codec = Some(prefer_hw);
        });
    }

    /// 记录最近一次无 `DeviceId` 临时会话的用户期望串流配置兜底。
    pub fn set_last_desired_profile(&mut self, profile: StreamProfile) {
        self.last_desired_profile = Some(profile);
    }

    /// 删除设备时联动清理其在 `by_device_id` 与 `by_endpoint_hash` 中的本机媒体偏好。
    pub fn remove_device(
        &mut self,
        device_id: DeviceId,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> bool {
        let mut removed = self.by_device_id.remove(&device_id.to_string()).is_some();
        if let Some(ep) = endpoint_id {
            removed |= self
                .by_endpoint_hash
                .remove(&endpoint_prefs_key(ep))
                .is_some();
        }
        removed
    }

    /// 按 `DeviceId` 优先、端点摘要次之查找缓存条目。
    fn lookup(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<&DeviceLocalMediaPrefs> {
        if let Some(id) = device_id
            && let Some(found) = self.by_device_id.get(&id.to_string())
        {
            return Some(found);
        }
        if let Some(ep) = endpoint_id
            && let Some(found) = self.by_endpoint_hash.get(&endpoint_prefs_key(ep))
        {
            return Some(found);
        }
        None
    }

    /// 更新或创建目标键对应的偏好条目并执行 256 条 LRU 淘汰。
    fn update_entry(
        &mut self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        stamp: u64,
        mut apply: impl FnMut(&mut DeviceLocalMediaPrefs),
    ) {
        if let Some(id) = device_id {
            let entry = self.by_device_id.entry(id.to_string()).or_default();
            apply(entry);
            entry.updated_at_unix_ms = stamp;
            evict_lru(&mut self.by_device_id, MAX_DEVICE_MEDIA_PREFS);
        }
        if let Some(ep) = endpoint_id {
            let entry = self
                .by_endpoint_hash
                .entry(endpoint_prefs_key(ep))
                .or_default();
            apply(entry);
            entry.updated_at_unix_ms = stamp;
            evict_lru(&mut self.by_endpoint_hash, MAX_DEVICE_MEDIA_PREFS);
        }
    }
}

/// 当映射条目数超过 `max_entries` 时，按最旧 `updated_at_unix_ms`（同戳按键名确定性排序）逐条淘汰。
fn evict_lru(map: &mut HashMap<String, DeviceLocalMediaPrefs>, max_entries: usize) {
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
