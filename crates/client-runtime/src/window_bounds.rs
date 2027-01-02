//! 零 GPUI 依赖的按设备与窗口槽位（主屏 / 独立副屏）窗口尺寸、最大化状态与画布缩放模式模型与求解器。
//!
//! 设计约束：
//! - 仅持久化逻辑尺寸（`width_px`, `height_px`）与 `maximized` 标记，不存绝对屏幕坐标，
//!   重开时在当前工作区夹紧居中，避免跨显示器拔插导致窗口落在屏幕外；
//! - 全屏态与紧凑迷你窗属于临时形态，绝不污染常规窗口尺寸记忆。
//!
//! @author kongweiguang

use std::collections::HashMap;

use nndesk_domain::DeviceId;
use serde::{Deserialize, Serialize};

/// 持久化窗口尺寸记录的 LRU 上限，防止长期使用后配置文件无限膨胀。
pub const MAX_REMEMBERED_WINDOW_ENTRIES: usize = 256;

/// 尺寸变更判重阈值（逻辑像素），忽略 DPI 舍入抖动以避免无意义的磁盘写入。
const SIZE_EPSILON_PX: f32 = 0.5;

/// 同一设备下相互独立的远程会话窗口槽位。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionWindowSlot {
    /// 主会话窗口。
    Primary,
    /// 拆出的独立副屏窗口（按远端显示器编号隔离）。
    Secondary { display_id: u16 },
}

/// 记忆的远程会话常规窗口尺寸与最大化状态。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RememberedWindowSize {
    pub width_px: f32,
    pub height_px: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl RememberedWindowSize {
    /// 校验宽高均为有限正数；`NaN`、`±inf` 或非正值均视为损坏数据并忽略。
    pub fn is_valid(self) -> bool {
        self.width_px.is_finite()
            && self.height_px.is_finite()
            && self.width_px > 0.0
            && self.height_px > 0.0
    }

    /// 以 `0.5px` 容差比较两条尺寸与最大化标记是否等价，避免浮点抖动触发重复落盘。
    pub fn approx_eq(self, other: Self) -> bool {
        self.maximized == other.maximized
            && (self.width_px - other.width_px).abs() <= SIZE_EPSILON_PX
            && (self.height_px - other.height_px).abs() <= SIZE_EPSILON_PX
    }
}

/// 持久化画布缩放模式，与界面层 `ScaleMode` 一一对应。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedScaleMode {
    /// 自适应窗口等比缩放。
    Fit,
    /// DPI 校正后的 1:1 原始物理像素显示。
    NativeOneToOne,
}

/// 单条持久化记录（以 `(device_id, slot)` 为逻辑主键，统一承载窗口尺寸与画布缩放模式）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedSessionWindowEntry {
    pub device_id: DeviceId,
    pub slot: SessionWindowSlot,
    #[serde(default)]
    pub size: Option<RememberedWindowSize>,
    #[serde(default)]
    pub scale_mode: Option<PersistedScaleMode>,
    pub updated_at_ms: u64,
}

/// 磁盘存储载体（对应 `session_window_bounds.json`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionWindowBoundsStore {
    #[serde(default)]
    pub entries: Vec<PersistedSessionWindowEntry>,
    #[serde(default)]
    pub last_window_size: Option<RememberedWindowSize>,
    #[serde(default)]
    pub last_scale_mode: Option<PersistedScaleMode>,
}

impl SessionWindowBoundsStore {
    /// 查询指定设备与窗口槽位的精确记忆尺寸；损坏条目自动视作缺失，不回退到全局兜底。
    pub fn get(
        &self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
    ) -> Option<RememberedWindowSize> {
        self.entries
            .iter()
            .find(|entry| entry.device_id == device_id && entry.slot == slot)
            .and_then(|entry| entry.size)
            .filter(|size| size.is_valid())
    }

    /// 按「设备精确记忆 → 全局最近尺寸 → None」解析会话窗口初始尺寸。
    pub fn resolve_window_size(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
    ) -> Option<RememberedWindowSize> {
        if let Some(did) = device_id
            && let Some(exact) = self.get(did, slot)
        {
            return Some(exact);
        }
        self.last_window_size.filter(|size| size.is_valid())
    }

    /// 写入或更新窗口尺寸；无效尺寸或未发生实质变化时返回 `false` 以便跳过写盘。
    pub fn upsert_window_size(
        &mut self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
        size: RememberedWindowSize,
        updated_at_ms: u64,
    ) -> bool {
        if !size.is_valid() {
            return false;
        }
        let Some(did) = device_id else {
            if self
                .last_window_size
                .is_some_and(|prev| prev.approx_eq(size))
            {
                return false;
            }
            self.last_window_size = Some(size);
            return true;
        };

        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.device_id == did && entry.slot == slot)
        {
            if self.entries[pos]
                .size
                .is_some_and(|prev| prev.approx_eq(size))
            {
                return false;
            }
            let mut entry = self.entries.remove(pos);
            entry.size = Some(size);
            entry.updated_at_ms = updated_at_ms;
            self.entries.push(entry);
        } else {
            self.entries.push(PersistedSessionWindowEntry {
                device_id: did,
                slot,
                size: Some(size),
                scale_mode: None,
                updated_at_ms,
            });
        }
        self.last_window_size = Some(size);
        enforce_entry_cap(&mut self.entries, |entry| entry.updated_at_ms);
        true
    }

    /// 写入或更新 `(device_id, slot)` 的记忆尺寸（委托给 `upsert_window_size` 保持单一写入路径）。
    pub fn upsert(
        &mut self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
        size: RememberedWindowSize,
        updated_at_ms: u64,
    ) -> bool {
        self.upsert_window_size(Some(device_id), slot, size, updated_at_ms)
    }

    /// 按「设备精确记忆 → 全局最近缩放模式 → None」解析会话初始画布缩放模式。
    pub fn resolve_scale_mode(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
    ) -> Option<PersistedScaleMode> {
        if let Some(did) = device_id
            && let Some(exact) = self
                .entries
                .iter()
                .find(|entry| entry.device_id == did && entry.slot == slot)
                .and_then(|entry| entry.scale_mode)
        {
            return Some(exact);
        }
        self.last_scale_mode
    }

    /// 写入或更新画布缩放模式；仅在值实际变化时同步更新全局兜底与合并记录表。
    pub fn upsert_scale_mode(
        &mut self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
        mode: PersistedScaleMode,
        updated_at_ms: u64,
    ) -> bool {
        let Some(did) = device_id else {
            if self.last_scale_mode == Some(mode) {
                return false;
            }
            self.last_scale_mode = Some(mode);
            return true;
        };

        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.device_id == did && entry.slot == slot)
        {
            if self.entries[pos].scale_mode == Some(mode) {
                return false;
            }
            let mut entry = self.entries.remove(pos);
            entry.scale_mode = Some(mode);
            entry.updated_at_ms = updated_at_ms;
            self.entries.push(entry);
        } else {
            self.entries.push(PersistedSessionWindowEntry {
                device_id: did,
                slot,
                size: None,
                scale_mode: Some(mode),
                updated_at_ms,
            });
        }
        self.last_scale_mode = Some(mode);
        enforce_entry_cap(&mut self.entries, |entry| entry.updated_at_ms);
        true
    }

    /// 清除指定设备的全部主/副屏窗口尺寸与缩放模式记忆，返回是否实际移除了任意条目。
    pub fn remove_device(&mut self, device_id: DeviceId) -> bool {
        let before_entries = self.entries.len();
        self.entries.retain(|entry| entry.device_id != device_id);
        self.entries.len() != before_entries
    }

    /// 清洗从磁盘反序列化的记录：清理无效字段、按 `(device_id, slot)` 合并去重并执行容量上限裁剪。
    pub fn sanitize(&mut self) {
        if self.last_window_size.is_some_and(|size| !size.is_valid()) {
            self.last_window_size = None;
        }
        for entry in &mut self.entries {
            if entry.size.is_some_and(|size| !size.is_valid()) {
                entry.size = None;
            }
        }
        let mut dedup: HashMap<
            (DeviceId, SessionWindowSlot),
            (usize, PersistedSessionWindowEntry),
        > = HashMap::new();
        for (idx, entry) in self.entries.drain(..).enumerate() {
            if entry.size.is_none() && entry.scale_mode.is_none() {
                continue;
            }
            let key = (entry.device_id, entry.slot);
            let should_replace = match dedup.get(&key) {
                None => true,
                Some((prev_idx, prev)) => {
                    (entry.updated_at_ms, idx) >= (prev.updated_at_ms, *prev_idx)
                }
            };
            if should_replace {
                dedup.insert(key, (idx, entry));
            }
        }
        let mut ordered: Vec<(usize, PersistedSessionWindowEntry)> = dedup.into_values().collect();
        ordered.sort_by_key(|(idx, entry)| (entry.updated_at_ms, *idx));
        if ordered.len() > MAX_REMEMBERED_WINDOW_ENTRIES {
            let overflow = ordered.len() - MAX_REMEMBERED_WINDOW_ENTRIES;
            ordered.drain(..overflow);
        }
        self.entries = ordered.into_iter().map(|(_, entry)| entry).collect();
    }
}

/// 将条目数裁剪至 `MAX_REMEMBERED_WINDOW_ENTRIES` 以内，按 `(updated_at_ms, 索引)` 淘汰最旧项。
fn enforce_entry_cap<T>(items: &mut Vec<T>, updated_at_of: impl Fn(&T) -> u64) {
    if items.len() <= MAX_REMEMBERED_WINDOW_ENTRIES {
        return;
    }
    let mut indexed: Vec<(usize, T)> = items.drain(..).enumerate().collect();
    indexed.sort_by_key(|(idx, entry)| (updated_at_of(entry), *idx));
    let overflow = indexed.len() - MAX_REMEMBERED_WINDOW_ENTRIES;
    indexed.drain(..overflow);
    *items = indexed.into_iter().map(|(_, entry)| entry).collect();
}

/// 零 UI 依赖的逻辑像素矩形。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl WindowRect {
    /// 判断矩形原点与宽高是否均为有限值且宽高严格为正。
    pub fn is_valid_area(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// 零 UI 依赖的窗口形态观测输入。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowGeometryState {
    Windowed(WindowRect),
    Maximized(WindowRect),
    Fullscreen(WindowRect),
}

fn sanitize_min_extent(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

fn extract_valid_normal_size(rect: WindowRect, min_w: f32, min_h: f32) -> Option<(f32, f32)> {
    let min_w = sanitize_min_extent(min_w);
    let min_h = sanitize_min_extent(min_h);
    if rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width > 0.0
        && rect.height > 0.0
        && rect.width >= min_w
        && rect.height >= min_h
    {
        Some((rect.width, rect.height))
    } else {
        None
    }
}

/// 计算新会话窗口初始矩形与是否最大化（无 GPUI 类型依赖）。
pub fn resolve_window_rect(
    saved: Option<RememberedWindowSize>,
    work_area: Option<WindowRect>,
    min_w: f32,
    min_h: f32,
    default_w: f32,
    default_h: f32,
) -> (WindowRect, bool) {
    let valid_saved = saved.filter(|item| item.is_valid());
    let (target_w, target_h, maximized) = match valid_saved {
        Some(item) => (item.width_px, item.height_px, item.maximized),
        None => (
            sanitize_min_extent(default_w),
            sanitize_min_extent(default_h),
            false,
        ),
    };
    let raw_min_w = sanitize_min_extent(min_w);
    let raw_min_h = sanitize_min_extent(min_h);

    let rect = match work_area.filter(|area| area.is_valid_area()) {
        Some(area) => {
            let eff_min_w = raw_min_w.min(area.width);
            let eff_min_h = raw_min_h.min(area.height);
            let w = target_w.clamp(eff_min_w, area.width);
            let h = target_h.clamp(eff_min_h, area.height);
            WindowRect {
                x: area.x + (area.width - w) * 0.5,
                y: area.y + (area.height - h) * 0.5,
                width: w,
                height: h,
            }
        }
        None => WindowRect {
            x: 0.0,
            y: 0.0,
            width: target_w.max(raw_min_w),
            height: target_h.max(raw_min_h),
        },
    };
    (rect, maximized)
}

/// 单个远程会话窗口生命周期内的尺寸观测状态机（无 GPUI 依赖）。
#[derive(Clone, Debug)]
pub struct TrackedWindowSize {
    baseline: RememberedWindowSize,
    normal_width_px: f32,
    normal_height_px: f32,
    maximized: bool,
    has_recorded_normal: bool,
    dirty: bool,
}

impl TrackedWindowSize {
    /// 以初始记忆尺寸与实际默认尺寸建立变更基线，未调整直接关闭时避免无效落盘。
    pub fn new(initial: Option<RememberedWindowSize>, default_w: f32, default_h: f32) -> Self {
        let initial = initial.filter(|item| item.is_valid());
        let (normal_width_px, normal_height_px, maximized, has_recorded_normal) = match initial {
            Some(item) => (item.width_px, item.height_px, item.maximized, true),
            None => (
                sanitize_min_extent(default_w),
                sanitize_min_extent(default_h),
                false,
                false,
            ),
        };
        let baseline = RememberedWindowSize {
            width_px: normal_width_px,
            height_px: normal_height_px,
            maximized,
        };
        Self {
            baseline,
            normal_width_px,
            normal_height_px,
            maximized,
            has_recorded_normal,
            dirty: false,
        }
    }

    /// 吸收一次窗口几何观测；迷你窗、最小化与过小矩形均被忽略。
    pub fn record_observation(
        &mut self,
        state: WindowGeometryState,
        is_mini_mode: bool,
        min_w: f32,
        min_h: f32,
    ) {
        if is_mini_mode {
            return;
        }
        let accepted = match state {
            WindowGeometryState::Windowed(rect) => {
                if let Some((w, h)) = extract_valid_normal_size(rect, min_w, min_h) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.maximized = false;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
            WindowGeometryState::Maximized(restore) => {
                self.maximized = true;
                if let Some((w, h)) = extract_valid_normal_size(restore, min_w, min_h) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                }
                true
            }
            WindowGeometryState::Fullscreen(restore) => {
                if !self.has_recorded_normal
                    && let Some((w, h)) = extract_valid_normal_size(restore, min_w, min_h)
                {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
        };
        if accepted {
            let current = self.current();
            self.dirty = current.is_valid() && !current.approx_eq(self.baseline);
        }
    }

    /// 若当前尺寸或最大化状态相对基线已发生实质变化且合法，返回待落盘快照。
    pub fn snapshot_if_changed(&self) -> Option<RememberedWindowSize> {
        self.dirty
            .then_some(self.current())
            .filter(|s| s.is_valid())
    }

    /// 标记当前快照已成功持久化并推进基线，避免重复写盘。
    pub fn mark_persisted(&mut self, saved: RememberedWindowSize) {
        self.baseline = saved;
        self.dirty = false;
    }

    fn current(&self) -> RememberedWindowSize {
        RememberedWindowSize {
            width_px: self.normal_width_px,
            height_px: self.normal_height_px,
            maximized: self.maximized,
        }
    }
}
