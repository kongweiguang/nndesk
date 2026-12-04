//! Windows 物理显示器分辨率精准匹配、系统 DPI 缩放换算、按分辨率最适 DPI 持久化记忆与恢复注册表。
//!
//! 根因治本说明：
//! - 修复过去 `select_closest_physical_mode` 在物理屏 EDID 不含目标尺寸（如任意窗口尺寸或笔记本单模式 eDP 内屏）时
//!   无条件吸附回原分辨率并返回“假成功”的缺陷：不匹配时返回 `None` 并明确告知上层需走虚拟屏/超级屏适配；
//! - 支持像 UU 远程一样按每档分辨率持久化记忆最适 DPI（例如 `3840x2160` 默认匹配/记忆 `150%`，切回 `2560x1440` 恢复 `100%`）。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::ports::system::DisplayModeDescriptor;
use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    platform::virtual_display::DisplayModeCandidate,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 最小对外展示分辨率宽/高阈值，过滤陈旧 640x480 等不可用桌面档位。
const MIN_EXPOSED_DISPLAY_WIDTH: u32 = 800;
const MIN_EXPOSED_DISPLAY_HEIGHT: u32 = 600;

/// 物理显示器模式不匹配时的专用 `InfraError::Unsupported.feature` 标识，明确通知上层启用虚拟屏/超级屏适配。
pub const PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE: &str = "physical_display_mode_mismatch";

/// 按每档分辨率持久化记忆最适 DPI 的文件名。
pub const DISPLAY_DPI_MEMORY_FILENAME: &str = "display_dpi_memory.json";

/// Windows 系统标准 DPI 缩放百分比阶梯表（与 CCD 相对缩放索引一一对应）。
pub const WINDOWS_DPI_SCALE_TABLE: [u16; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 面向远控控制中心主推的 5 档常用 DPI 缩放比例（`100%..=200%`）。
pub const COMMON_WINDOWS_DPI_SCALES: [u16; 5] = [100, 125, 150, 175, 200];

/// 单个显示设备与其待恢复原始配置的配对条目 `(device_name, saved_setting)`。
pub type DeviceSettingEntry<T> = (String, T);

/// 恢复表对外导出的只读快照：`(pending_resolutions, pending_dpi_scales)`。
pub type DisplayRestoreSnapshot<R, D> = (Vec<DeviceSettingEntry<R>>, Vec<DeviceSettingEntry<D>>);

/// 判断错误是否表示物理屏 EDID 不支持目标尺寸、需要上层自动回退至虚拟屏/超级屏适配。
pub fn requires_virtual_display_fallback(err: &InfraError) -> bool {
    matches!(
        err,
        InfraError::Unsupported { feature, .. } if *feature == PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE
    )
}

/// 按目标分辨率像素密度计算默认推荐的系统 DPI 缩放比例（对标 UU 远程：`3840x2160 -> 150%`，`2560x1440 -> 100%`）。
pub const fn recommended_dpi_for_resolution(width: u32, height: u32) -> u16 {
    if width >= 5120 && height >= 2880 {
        200
    } else if width >= 3840 || height >= 2160 {
        150
    } else if width >= 2880 && height >= 1800 {
        125
    } else {
        100
    }
}

/// 按每档分辨率（`"<width>x<height>"`）记忆最适系统 DPI 缩放百分比的纯状态结构，支持原子 JSON 持久化。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResolutionDpiMemory {
    pub schema_version: u32,
    pub per_resolution_scale: BTreeMap<String, u16>,
}

impl ResolutionDpiMemory {
    /// 构造空的按分辨率 DPI 记忆表。
    pub fn new() -> Self {
        Self {
            schema_version: 1,
            per_resolution_scale: BTreeMap::new(),
        }
    }

    /// 从磁盘文件加载分辨率 DPI 记忆表；文件不存在时返回空表。
    pub fn load_from_path(path: &Path) -> Result<Self, InfraError> {
        ensure_regular_or_missing(path)?;
        let raw = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::new()),
            Err(err) => return Err(InfraError::storage_io("读取分辨率 DPI 记忆表", err)),
        };
        serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
            path: path.display().to_string(),
            reason: format!("解析分辨率 DPI 记忆表失败：{err}"),
        })
    }

    /// 将当前分辨率 DPI 记忆表原子落盘至指定路径。
    pub fn save_to_path(&self, path: &Path) -> Result<(), InfraError> {
        let mut normalized = self.clone();
        normalized.schema_version = 1;
        let bytes =
            serde_json::to_vec_pretty(&normalized).map_err(|err| InfraError::SystemControl {
                action: "save_dpi_memory",
                reason: format!("序列化分辨率 DPI 记忆表失败：{err}"),
            })?;
        atomic_write_file(path, &bytes)
    }

    /// 记录用户在 `(width, height)` 分辨率下偏好的系统 DPI 缩放比例。
    pub fn remember(
        &mut self,
        width: u32,
        height: u32,
        scale_percent: u16,
    ) -> Result<(), InfraError> {
        if width == 0 || height == 0 {
            return Err(InfraError::invalid_input(
                "resolution",
                "分辨率宽高不能为 0",
            ));
        }
        if !WINDOWS_DPI_SCALE_TABLE.contains(&scale_percent) {
            return Err(InfraError::invalid_input(
                "scale_percent",
                format!("不支持的系统 DPI 缩放比例 {scale_percent}%"),
            ));
        }
        self.per_resolution_scale
            .insert(Self::key(width, height), scale_percent);
        Ok(())
    }

    /// 查询切换到 `(width, height)` 分辨率时应联动的系统 DPI：优先读取用户历史记忆，未记忆则使用智能默认档位。
    pub fn resolve_scale_for(&self, width: u32, height: u32) -> u16 {
        self.per_resolution_scale
            .get(&Self::key(width, height))
            .copied()
            .filter(|pct| WINDOWS_DPI_SCALE_TABLE.contains(pct))
            .unwrap_or_else(|| recommended_dpi_for_resolution(width, height))
    }

    fn key(width: u32, height: u32) -> String {
        format!("{width}x{height}")
    }
}

/// 会话期间显示器原始分辨率与 DPI 缩放恢复注册表。
#[derive(Clone, Debug)]
pub struct DisplayRestoreTracker<R, D> {
    resolutions: HashMap<String, R>,
    dpi_scales: HashMap<String, D>,
}

impl<R, D> Default for DisplayRestoreTracker<R, D> {
    fn default() -> Self {
        Self {
            resolutions: HashMap::new(),
            dpi_scales: HashMap::new(),
        }
    }
}

impl<R, D> DisplayRestoreTracker<R, D> {
    /// 构造空的显示器原始配置恢复表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 仅在该设备尚无记录时保存其首次修改前的原始分辨率快照。
    pub fn record_resolution_if_absent(&mut self, device_name: String, original: R) {
        self.resolutions.entry(device_name).or_insert(original);
    }

    /// 仅在该设备尚无记录时保存其首次修改前的原始 DPI 缩放快照。
    pub fn record_dpi_scale_if_absent(&mut self, device_name: String, original: D) {
        self.dpi_scales.entry(device_name).or_insert(original);
    }

    /// 先执行分辨率修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照。
    pub fn apply_and_record_resolution<E, F>(
        &mut self,
        device_name: &str,
        original: R,
        apply: F,
    ) -> Result<(), E>
    where
        F: FnOnce() -> Result<(), E>,
    {
        apply()?;
        self.record_resolution_if_absent(device_name.to_owned(), original);
        Ok(())
    }

    /// 先执行 DPI 缩放修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照。
    pub fn apply_and_record_dpi_scale<E, F>(
        &mut self,
        device_name: &str,
        original: D,
        apply: F,
    ) -> Result<(), E>
    where
        F: FnOnce() -> Result<(), E>,
    {
        apply()?;
        self.record_dpi_scale_if_absent(device_name.to_owned(), original);
        Ok(())
    }

    /// 复制当前待恢复的分辨率与 DPI 条目快照。
    pub fn snapshot_entries(&self) -> DisplayRestoreSnapshot<R, D>
    where
        R: Clone,
        D: Clone,
    {
        let resolutions = self
            .resolutions
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let dpi_scales = self
            .dpi_scales
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        (resolutions, dpi_scales)
    }

    /// 仅移除本次已成功恢复的设备条目，自动保留失败条目以供后续重试。
    pub fn remove_restored(&mut self, restored_resolutions: &[String], restored_dpi: &[String]) {
        for device in restored_resolutions {
            self.resolutions.remove(device);
        }
        for device in restored_dpi {
            self.dpi_scales.remove(device);
        }
    }

    /// 使用外部恢复回调逐项恢复全部待复原条目；仅剔除成功条目并保留失败条目。
    pub fn restore_with<FR, FD>(
        &mut self,
        mut restore_resolution: FR,
        mut restore_dpi: FD,
    ) -> Vec<String>
    where
        R: Clone,
        D: Clone,
        FR: FnMut(&str, &R) -> Result<(), String>,
        FD: FnMut(&str, &D) -> Result<(), String>,
    {
        let (resolutions, dpi_scales) = self.snapshot_entries();
        let mut succeeded_resolutions = Vec::new();
        let mut succeeded_dpi = Vec::new();
        let mut failures = Vec::new();

        for (device_name, saved) in resolutions {
            match restore_resolution(&device_name, &saved) {
                Ok(()) => succeeded_resolutions.push(device_name),
                Err(reason) => failures.push(reason),
            }
        }
        for (device_name, saved) in dpi_scales {
            match restore_dpi(&device_name, &saved) {
                Ok(()) => succeeded_dpi.push(device_name),
                Err(reason) => failures.push(reason),
            }
        }

        self.remove_restored(&succeeded_resolutions, &succeeded_dpi);
        failures
    }

    /// 查询指定设备当前留存的待恢复原始分辨率快照。
    pub fn resolution(&self, device_name: &str) -> Option<&R> {
        self.resolutions.get(device_name)
    }

    /// 查询指定设备当前留存的待恢复原始 DPI 缩放快照。
    pub fn dpi_scale(&self, device_name: &str) -> Option<&D> {
        self.dpi_scales.get(device_name)
    }

    /// 判断恢复表是否已全部清空。
    pub fn is_empty(&self) -> bool {
        self.resolutions.is_empty() && self.dpi_scales.is_empty()
    }
}

/// 对枚举出的原始显示模式去重、过滤低于 800x600 的档位，并按像素面积与刷新率降序排列。
pub fn filter_and_sort_display_modes(
    candidates: &[DisplayModeCandidate],
) -> Vec<DisplayModeDescriptor> {
    let mut seen = BTreeSet::new();
    let mut modes = Vec::new();
    for item in candidates {
        if item.width < MIN_EXPOSED_DISPLAY_WIDTH || item.height < MIN_EXPOSED_DISPLAY_HEIGHT {
            continue;
        }
        let key = (item.width, item.height, item.refresh_hz);
        if seen.insert(key) {
            modes.push(DisplayModeDescriptor {
                width: item.width,
                height: item.height,
                refresh_hz: item.refresh_hz,
            });
        }
    }
    modes.sort_by(|a, b| {
        let area_a = u64::from(a.width).saturating_mul(u64::from(a.height));
        let area_b = u64::from(b.width).saturating_mul(u64::from(b.height));
        area_b
            .cmp(&area_a)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    modes
}

/// 在物理显示器支持的模式列表中挑选与目标 `(target_width, target_height, target_hz)` 真正匹配的档位。
///
/// 根因修复规则（杜绝静默吸附回原分辨率返回“假成功”）：
/// - 当显式指定刷新率（`target_hz > 0`）时，必须命中精确分辨率 `mode.width == target_width && mode.height == target_height`；
/// - 当窗口自适应（`target_hz == 0`）时：
///   1) 若物理屏仅上报单一固定分辨率（如笔记本单模式内屏 `2560x1600`）且与请求尺寸不同，直接返回 `None` 触发虚拟屏适配；
///   2) 仅允许宽高比误差 `<= 150 bps`（1.5%）且宽/高相对偏差均 `<= 8.3%`（`target / 12`）的紧邻桌面档位贴合，
///      超出阈值的任意窗口尺寸或超宽屏比例一律返回 `None` 交由虚拟屏/超级屏承载。
pub fn select_closest_physical_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    if candidates.is_empty() || target_width == 0 || target_height == 0 {
        return None;
    }

    if target_hz > 0 {
        return candidates
            .iter()
            .copied()
            .filter(|m| m.width == target_width && m.height == target_height)
            .min_by_key(|m| {
                (
                    u8::from(m.bits_per_pel < 32),
                    m.refresh_hz.abs_diff(target_hz),
                )
            });
    }

    let unique_resolutions: BTreeSet<(u32, u32)> = candidates
        .iter()
        .filter(|m| m.width >= MIN_EXPOSED_DISPLAY_WIDTH && m.height >= MIN_EXPOSED_DISPLAY_HEIGHT)
        .map(|m| (m.width, m.height))
        .collect();
    let is_single_mode_panel = unique_resolutions.len() <= 1;

    candidates
        .iter()
        .copied()
        .filter(|mode| {
            if mode.width == target_width && mode.height == target_height {
                return true;
            }
            if is_single_mode_panel {
                return false;
            }
            let lhs = u128::from(mode.width).saturating_mul(u128::from(target_height));
            let rhs = u128::from(target_width).saturating_mul(u128::from(mode.height));
            let denom = lhs.saturating_add(rhs).max(1);
            let aspect_diff_bps = lhs.abs_diff(rhs).saturating_mul(10_000) / denom;
            let max_w_delta = (target_width / 12).max(1);
            let max_h_delta = (target_height / 12).max(1);
            aspect_diff_bps <= 150
                && mode.width.abs_diff(target_width) <= max_w_delta
                && mode.height.abs_diff(target_height) <= max_h_delta
        })
        .min_by_key(|mode| {
            let bpp_penalty = u8::from(mode.bits_per_pel < 32);
            let exact_res_penalty =
                u8::from(mode.width != target_width || mode.height != target_height);
            let manhattan = u64::from(mode.width.abs_diff(target_width))
                .saturating_add(u64::from(mode.height.abs_diff(target_height)));
            let hz_cost = u32::from(u16::MAX.saturating_sub(mode.refresh_hz));
            (bpp_penalty, exact_res_penalty, manhattan, hz_cost)
        })
}

/// 将目标 DPI 缩放百分比（如 100/125/150/175/200/225/250）映射为 Windows CCD 相对缩放索引。
pub fn compute_relative_dpi_scale(
    scale_percent: u16,
    min_scale_rel: i32,
    max_scale_rel: i32,
) -> Result<i32, InfraError> {
    let Some(target_idx) = WINDOWS_DPI_SCALE_TABLE
        .iter()
        .position(|&pct| pct == scale_percent)
    else {
        return Err(InfraError::invalid_input(
            "scale_percent",
            format!("不支持的系统缩放比例 {scale_percent}%（可选 100/125/150/175/200/225/250 等）"),
        ));
    };
    if min_scale_rel > 0 || max_scale_rel < min_scale_rel {
        return Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!(
                "Windows CCD 返回异常 DPI 缩放区间（min={min_scale_rel}, max={max_scale_rel}）"
            ),
        });
    }

    let recommended_idx = min_scale_rel.unsigned_abs() as i32;
    let target_rel = (target_idx as i32) - recommended_idx;
    if target_rel < min_scale_rel || target_rel > max_scale_rel {
        let max_abs_idx = (recommended_idx + max_scale_rel)
            .clamp(0, (WINDOWS_DPI_SCALE_TABLE.len() - 1) as i32)
            as usize;
        let max_pct = WINDOWS_DPI_SCALE_TABLE[max_abs_idx];
        return Err(InfraError::invalid_input(
            "scale_percent",
            format!(
                "目标显示器不支持 {scale_percent}% 缩放（当前屏幕允许范围为 100%..={max_pct}%）"
            ),
        ));
    }
    Ok(target_rel)
}

/// 将 Windows CCD 读取到的 `(min_scale_rel, cur_scale_rel)` 还原为百分比（如 `100` / `150` / `200`）。
pub fn ccd_relative_to_dpi_percent(min_scale_rel: i32, cur_scale_rel: i32) -> u16 {
    let recommended_idx = min_scale_rel.unsigned_abs() as i32;
    let abs_idx = (recommended_idx + cur_scale_rel)
        .clamp(0, (WINDOWS_DPI_SCALE_TABLE.len() - 1) as i32) as usize;
    WINDOWS_DPI_SCALE_TABLE[abs_idx]
}

/// 列出指定 Windows 活跃显示器支持的可选分辨率与刷新率档位列表。
pub fn list_windows_display_modes(
    display_id: u16,
) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
    crate::platform::win_display_ccd_dpi::list_modes_entry(display_id)
}

/// 调整指定活跃显示器的临时分辨率与刷新率（`dwFlags = 0`），自动联动该分辨率记忆的最适 DPI；
/// 若物理 EDID 不支持目标分辨率，明确返回 `PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE` 提示上层走虚拟屏/超级屏。
pub fn set_windows_display_mode(
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    crate::platform::win_display_ccd_dpi::set_mode_entry(display_id, width, height, refresh_hz)
}

/// 实时查询指定 Windows 活跃显示器当前的系统 DPI 缩放百分比（如 `100` / `125` / `150` / `175` / `200`）。
pub fn get_windows_display_scale(display_id: u16) -> Result<u16, InfraError> {
    crate::platform::win_display_ccd_dpi::get_scale_entry(display_id)
}

/// 实时调整指定显示器的系统 DPI 缩放比例（100%~200%），同步持久化记忆到当前分辨率档位并在断开时自动还原。
pub fn set_windows_display_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
    crate::platform::win_display_ccd_dpi::set_scale_entry(display_id, scale_percent)
}

/// 恢复本次会话期间修改过的所有物理显示器原始分辨率与系统 DPI 缩放设置（幂等）。
pub fn restore_windows_display_settings() -> Result<(), InfraError> {
    crate::platform::win_display_ccd_dpi::restore_all_entry()
}

/// 返回配置根目录下分辨率 DPI 记忆表文件路径。
pub fn display_dpi_memory_path(config_root: &Path) -> PathBuf {
    config_root.join(DISPLAY_DPI_MEMORY_FILENAME)
}
