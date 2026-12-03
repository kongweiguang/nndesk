//! Windows 物理显示器分辨率、刷新率与系统 DPI 缩放动态切换及会话退出自动还原模块。
//!
//! 设计约束与取舍：
//! - 分辨率枚举与切换基于 `EnumDisplaySettingsExW` / `ChangeDisplaySettingsExW`，自动过滤低于 800x600 的过小模式；
//! - 自适应窗口触发 `set_display_mode` 时按“精确分辨率优先 -> 同宽高比最接近尺寸优先 -> 最近刷新率”规则贴合硬件支持档位，
//!   并在每个设备首次修改前保存原始 `DEVMODEW`，保证断开远控时 `restore_windows_display_settings()` 可无损复原；
//! - DPI 缩放基于 Windows CCD API（`QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS)` + `DisplayConfigGetDeviceInfo(-3)` /
//!   `DisplayConfigSetDeviceInfo(-4)`），首次修改前记录原相对 DPI 偏移并在断开时自动恢复。
//!
//! @author kongweiguang

use std::collections::{BTreeSet, HashMap};

use nndesk_application::ports::system::DisplayModeDescriptor;

use crate::{error::InfraError, platform::virtual_display::DisplayModeCandidate};

/// 最小对外展示分辨率宽/高阈值，过滤陈旧 640x480 等不可用桌面档位。
const MIN_EXPOSED_DISPLAY_WIDTH: u32 = 800;
const MIN_EXPOSED_DISPLAY_HEIGHT: u32 = 600;

/// Windows 系统标准 DPI 缩放百分比阶梯表（与 CCD 相对缩放索引一一对应）。
pub const WINDOWS_DPI_SCALE_TABLE: [u16; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 单个显示设备与其待恢复原始配置的配对条目 `(device_name, saved_setting)`。
pub type DeviceSettingEntry<T> = (String, T);

/// 恢复表对外导出的只读快照：`(pending_resolutions, pending_dpi_scales)`。
pub type DisplayRestoreSnapshot<R, D> = (Vec<DeviceSettingEntry<R>>, Vec<DeviceSettingEntry<D>>);

/// 会话期间显示器原始分辨率与 DPI 缩放恢复注册表（平台无关核心状态机）。
///
/// 设计原因与约束：
/// - 首次修改成功前绝不污染恢复表，防止 Win32 调用失败后把未改动设备误留在恢复表中；
/// - 同一设备多次修改仅保留首次修改前的原始快照，确保会话结束能无损回到会前状态；
/// - 恢复时绝不提前 `take` 清空整表，而是仅移除本次真实恢复成功的条目，保留失败条目以便下次重试。
#[derive(Clone, Debug)]
pub struct DisplayRestoreTracker<R, D> {
    resolutions: HashMap<String, R>,
    dpi_scales: HashMap<String, D>,
}

impl<R, D> Default for DisplayRestoreTracker<R, D> {
    /// 构造空的显示器原始配置恢复表。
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

    /// 先执行分辨率修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照，避免失败污染恢复表。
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

    /// 先执行 DPI 缩放修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照，避免失败污染恢复表。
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

    /// 复制当前待恢复的分辨率与 DPI 条目快照，供调用方在释放互斥锁后执行外部系统调用。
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

    /// 使用外部恢复回调逐项恢复全部待复原条目；仅剔除成功条目并保留失败条目，返回全部失败原因列表。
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

/// 在物理显示器支持的模式列表中挑选与目标 `(target_width, target_height, target_hz)` 最贴合的档位。
///
/// 匹配取舍：
/// - 优先 32-bit 色深；
/// - 精确分辨率命中优先于近似分辨率；
/// - 近似匹配优先保持相近宽高比（防止 16:9 窗口误切到 4:3 拉伸），其次按宽高曼哈顿距离最小，最后匹配最接近刷新率；
/// - 当 `target_hz == 0` 时，同分辨率下偏好最高刷新率（常见于自适应窗口场景未指定刷新率）。
pub fn select_closest_physical_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    if candidates.is_empty() || target_width == 0 || target_height == 0 {
        return None;
    }

    candidates.iter().copied().min_by_key(|mode| {
        let bpp_penalty = u8::from(mode.bits_per_pel < 32);
        let exact_res_penalty =
            u8::from(mode.width != target_width || mode.height != target_height);
        let lhs = u128::from(mode.width).saturating_mul(u128::from(target_height));
        let rhs = u128::from(target_width).saturating_mul(u128::from(mode.height));
        let denom = lhs.saturating_add(rhs).max(1);
        // 归一化的宽高比差异（万分比），同比例严格为 0。
        let aspect_diff_bps = lhs.abs_diff(rhs).saturating_mul(10_000) / denom;
        let aspect_bucket = if aspect_diff_bps <= 150 {
            0u8
        } else if aspect_diff_bps <= 600 {
            1u8
        } else {
            2u8
        };
        let manhattan = u64::from(mode.width.abs_diff(target_width))
            .saturating_add(u64::from(mode.height.abs_diff(target_height)));
        let hz_cost = if target_hz == 0 {
            u32::from(u16::MAX.saturating_sub(mode.refresh_hz))
        } else {
            u32::from(mode.refresh_hz.abs_diff(target_hz))
        };
        (
            bpp_penalty,
            exact_res_penalty,
            aspect_bucket,
            manhattan,
            aspect_diff_bps,
            hz_cost,
        )
    })
}

/// 将目标 DPI 缩放百分比（如 100/125/150/175/200/225/250）映射为 Windows CCD 相对缩放索引。
///
/// 约束说明：Windows CCD 返回的 `min_scale_rel` 恒为 `-recommended_index`（对应 100% 为绝对索引 0），
/// 若目标百分比不在标准表内或超出当前监视器允许范围 `[min_scale_rel, max_scale_rel]`，返回清晰中文错误。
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

/// 列出指定 Windows 活跃显示器支持的可选分辨率与刷新率档位列表。
pub fn list_windows_display_modes(
    display_id: u16,
) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
    #[cfg(windows)]
    {
        win_mode_impl::list_modes(display_id)
    }
    #[cfg(not(windows))]
    {
        let _ = display_id;
        Err(InfraError::Unsupported {
            feature: "display_mode_switch",
            reason: "当前非 Windows 平台，不支持查询 Windows 显示器分辨率档位".to_owned(),
        })
    }
}

/// 调整指定 Windows 活跃显示器的分辨率与刷新率，并在首次修改前保存原始配置以便断开时自动恢复。
pub fn set_windows_display_mode(
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_mode_impl::set_mode(display_id, width, height, refresh_hz)
    }
    #[cfg(not(windows))]
    {
        let _ = (display_id, width, height, refresh_hz);
        Err(InfraError::Unsupported {
            feature: "display_mode_switch",
            reason: "当前非 Windows 平台，不支持切换 Windows 显示器分辨率".to_owned(),
        })
    }
}

/// 调整指定 Windows 活跃显示器的系统 DPI 缩放比例，并在首次修改前保存原始相对缩放值以便断开恢复。
pub fn set_windows_display_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_mode_impl::set_scale(display_id, scale_percent)
    }
    #[cfg(not(windows))]
    {
        let _ = (display_id, scale_percent);
        Err(InfraError::Unsupported {
            feature: "display_scale_switch",
            reason: "当前非 Windows 平台，不支持修改 Windows 系统 DPI 缩放比例".to_owned(),
        })
    }
}

/// 恢复本次会话期间修改过的所有物理显示器原始分辨率与系统 DPI 缩放设置（幂等）。
pub fn restore_windows_display_settings() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_mode_impl::restore_all()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod win_mode_impl {
    use std::{
        mem::size_of,
        sync::{Mutex, OnceLock},
    };

    use nndesk_application::ports::system::DisplayModeDescriptor;
    use windows::{
        Win32::{
            Devices::Display::{
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
                DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
                DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
                DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
                QueryDisplayConfig,
            },
            Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
            Graphics::{
                Dxgi::{
                    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
                },
                Gdi::{
                    CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW,
                    DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
                    DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                    EnumDisplaySettingsExW,
                },
            },
        },
        core::PCWSTR,
    };

    use super::{
        DisplayRestoreTracker, compute_relative_dpi_scale, filter_and_sort_display_modes,
        select_closest_physical_mode,
    };
    use crate::{
        error::InfraError,
        platform::{
            virtual_display::format_disp_change_error,
            virtual_display_win::{enumerate_host_display_adapters, enumerate_supported_modes},
        },
    };

    /// Windows CCD 私有设备信息类型：读取与写入源显示器相对 DPI 缩放值。
    const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE =
        DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
    const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE =
        DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);

    /// Windows CCD `DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE` 结构体布局。
    #[repr(C)]
    struct DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        min_scale_rel: i32,
        cur_scale_rel: i32,
        max_scale_rel: i32,
    }

    /// Windows CCD `DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE` 结构体布局。
    #[repr(C)]
    struct DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        scale_rel: i32,
    }

    /// 首次修改前保存的显示器分辨率快照。
    #[derive(Clone, Copy)]
    struct SavedResolution {
        width: u32,
        height: u32,
        refresh_hz: u32,
        bits_per_pel: u32,
    }

    /// 首次修改前保存的显示器 CCD 相对 DPI 缩放快照。
    #[derive(Clone, Copy)]
    struct SavedDpiScale {
        adapter_id: LUID,
        source_id: u32,
        scale_rel: i32,
    }

    /// 全局会话内显示器原始设置备份表，保证仅记录“首次修改成功前的原态”，并在断开时按成功与否增量还原。
    static RESTORE_REGISTRY: OnceLock<
        Mutex<DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
    > = OnceLock::new();

    /// 通过 DXGI 按与采集端 `win_dxgi_enum` 完全一致的顺序枚举所有附着桌面的硬件显示输出设备名。
    ///
    /// 设计原因：多显卡或含虚拟显示器主机上，GDI `EnumDisplayDevicesW` 序号常与 DXGI `EnumAdapters1`
    /// （跳过 `DXGI_ADAPTER_FLAG_SOFTWARE`）-> `EnumOutputs` 序号不一致；优先按 DXGI 顺序映射可确保
    /// 远端选中的 `display_id` 精确落到同一物理或虚拟屏幕。
    fn enumerate_dxgi_active_device_names() -> Result<Vec<String>, InfraError> {
        let mut names = Vec::new();
        // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举，与 `win_dxgi_enum::collect_output_bindings` 保持 1:1 顺序一致。
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|err| InfraError::SystemControl {
                    action: "display_mode_switch",
                    reason: format!("CreateDXGIFactory1 失败：{err}"),
                })?;
            let mut adapter_index = 0u32;
            loop {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                    Ok(a) => a,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        return Err(InfraError::SystemControl {
                            action: "display_mode_switch",
                            reason: format!("EnumAdapters1 失败：{err}"),
                        });
                    }
                };
                let adesc = adapter
                    .GetDesc1()
                    .map_err(|err| InfraError::SystemControl {
                        action: "display_mode_switch",
                        reason: format!("IDXGIAdapter1::GetDesc1 失败：{err}"),
                    })?;
                let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
                if !is_software {
                    let mut output_index = 0u32;
                    loop {
                        let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                            Ok(o) => o,
                            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                            Err(err) => {
                                return Err(InfraError::SystemControl {
                                    action: "display_mode_switch",
                                    reason: format!("EnumOutputs 失败：{err}"),
                                });
                            }
                        };
                        if let Ok(odesc) = output.GetDesc()
                            && odesc.AttachedToDesktop.as_bool()
                        {
                            names.push(utf16_null_terminated(&odesc.DeviceName));
                        }
                        output_index += 1;
                    }
                }
                adapter_index += 1;
            }
        }
        if names.is_empty() {
            return Err(InfraError::SystemControl {
                action: "display_mode_switch",
                reason: "DXGI 未枚举到任何附着桌面的硬件显示输出".to_owned(),
            });
        }
        Ok(names)
    }

    /// 将 0-based `display_id` 映射到对应的活跃 Windows GDI 设备名（如 `\\.\DISPLAY1`）。
    ///
    /// 优先通过 DXGI 枚举与采集端 `win_dxgi_enum` 保持 1:1 序号对齐；仅在 DXGI 枚举失败时回退 GDI `EnumDisplayDevicesW`。
    fn resolve_active_device_name(display_id: u16) -> Result<String, InfraError> {
        if let Ok(dxgi_names) = enumerate_dxgi_active_device_names() {
            if let Some(found) = dxgi_names.get(usize::from(display_id))
                && !found.is_empty()
            {
                return Ok(found.clone());
            }
            return Err(InfraError::invalid_input(
                "display_id",
                format!(
                    "显示器编号 {display_id} 超出当前活跃显示器数量（共 {} 块）",
                    dxgi_names.len()
                ),
            ));
        }

        let adapters = enumerate_host_display_adapters()?;
        let active: Vec<_> = adapters
            .into_iter()
            .filter(|item| item.active && !item.mirroring_driver && !item.device_name.is_empty())
            .collect();
        if active.is_empty() {
            return Err(InfraError::SystemControl {
                action: "display_mode_switch",
                reason: "未检测到任何活跃的 Windows 显示器".to_owned(),
            });
        }
        if let Some(found) = active.get(usize::from(display_id)) {
            return Ok(found.device_name.clone());
        }
        if display_id == 0
            && let Some(primary) = active.iter().find(|item| item.primary)
        {
            return Ok(primary.device_name.clone());
        }
        Err(InfraError::invalid_input(
            "display_id",
            format!(
                "显示器编号 {display_id} 超出当前活跃显示器数量（共 {} 块）",
                active.len()
            ),
        ))
    }

    /// 读取目标显示设备当前的运行模式，供首次改分辨率前留档恢复。
    fn read_current_saved_resolution(device_name: &str) -> Result<SavedResolution, InfraError> {
        let wide_name = to_wide_null(device_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已清零并填充准确 `dmSize`。
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!("无法读取显示器 {device_name} 的当前原始分辨率"),
            });
        }
        Ok(SavedResolution {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency.max(30),
            bits_per_pel: if dm.dmBitsPerPel >= 16 {
                dm.dmBitsPerPel
            } else {
                32
            },
        })
    }

    /// 枚举指定显示器过滤去重并排序后的分辨率列表。
    pub(super) fn list_modes(display_id: u16) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        let raw_modes = enumerate_supported_modes(&device_name)?;
        Ok(filter_and_sort_display_modes(&raw_modes))
    }

    /// 切换指定显示器的分辨率与刷新率，首次修改前采集原分辨率并在 Win32 切换成功后写入恢复表。
    ///
    /// 设计约束与取舍：
    /// - 使用易失性标志 `CDS_TYPE(0)` 而非 `CDS_UPDATEREGISTRY`，避免宿主机异常掉电或崩溃后
    ///   把临时远控分辨率永久写入 Windows 注册表；
    /// - 必须先采集原始 `DEVMODEW`、再调用 Win32 生效，仅在 `DISP_CHANGE_SUCCESSFUL` 后才写入
    ///   `RESTORE_REGISTRY`，防止失败的切换污染恢复表。
    pub(super) fn set_mode(
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), InfraError> {
        if width < 640 || height < 480 {
            return Err(InfraError::invalid_input(
                "resolution",
                format!("目标分辨率 {width}x{height} 过小，拒绝应用"),
            ));
        }
        let device_name = resolve_active_device_name(display_id)?;
        let supported = enumerate_supported_modes(&device_name)?;
        let Some(chosen) = select_closest_physical_mode(&supported, width, height, refresh_hz)
        else {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!("显示器 {device_name} 未上报可用显示模式，无法切换分辨率"),
            });
        };

        // 在执行切换前读取原分辨率，但仅在 Win32 切换真正成功后才写入全局恢复表。
        let original = read_current_saved_resolution(&device_name)?;

        let wide_name = to_wide_null(&device_name);
        let dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmPelsWidth: chosen.width,
            dmPelsHeight: chosen.height,
            dmDisplayFrequency: u32::from(chosen.refresh_hz.max(30)),
            dmBitsPerPel: if chosen.bits_per_pel >= 16 {
                chosen.bits_per_pel
            } else {
                32
            },
            dmFields: DEVMODE_FIELD_FLAGS(
                DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_DISPLAYFREQUENCY.0 | DM_BITSPERPEL.0,
            ),
            ..Default::default()
        };

        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已按驱动支持模式精确构造，使用易失性 `CDS_TYPE(0)` 动态切换。
        let rc = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if rc != DISP_CHANGE_SUCCESSFUL {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!(
                    "切换显示器 {device_name} 至 {}x{}@{}Hz 失败：{}",
                    chosen.width,
                    chosen.height,
                    chosen.refresh_hz,
                    format_disp_change_error(rc.0)
                ),
            });
        }

        let registry = RESTORE_REGISTRY.get_or_init(|| Mutex::new(DisplayRestoreTracker::new()));
        let mut guard = registry.lock().map_err(|_| InfraError::SystemControl {
            action: "set_display_mode",
            reason: "显示器恢复表锁已中毒".to_owned(),
        })?;
        guard.record_resolution_if_absent(device_name, original);
        Ok(())
    }

    /// 通过 `GetDisplayConfigBufferSizes` + `QueryDisplayConfig` 查询活跃 CCD 路径，
    /// 遇到并发显示拓扑变化触发 `ERROR_INSUFFICIENT_BUFFER (122)` 时执行最多 3 次有界重试。
    fn query_active_ccd_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, InfraError> {
        const MAX_CCD_QUERY_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_CCD_QUERY_ATTEMPTS {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            // SAFETY: 只读查询活跃显示路径缓冲区大小。
            let size_err = unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            };
            if size_err != ERROR_SUCCESS {
                return Err(InfraError::SystemControl {
                    action: "set_display_scale",
                    reason: format!(
                        "GetDisplayConfigBufferSizes 失败（Win32 错误码 {}）",
                        size_err.0
                    ),
                });
            }

            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            // SAFETY: `paths` 与 `modes` 长度与刚查询到的大小严格匹配。
            let query_err = unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    None,
                )
            };
            if query_err == ERROR_SUCCESS {
                paths.truncate(path_count as usize);
                return Ok(paths);
            }
            if query_err == ERROR_INSUFFICIENT_BUFFER && attempt + 1 < MAX_CCD_QUERY_ATTEMPTS {
                continue;
            }
            return Err(InfraError::SystemControl {
                action: "set_display_scale",
                reason: format!("QueryDisplayConfig 失败（Win32 错误码 {}）", query_err.0),
            });
        }
        Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!(
                "QueryDisplayConfig 在 {MAX_CCD_QUERY_ATTEMPTS} 次重试后缓冲区仍不足（Win32 错误码 {}）",
                ERROR_INSUFFICIENT_BUFFER.0
            ),
        })
    }

    /// 通过 Windows CCD 查询目标 GDI 设备名对应的 `(adapter_id, source_id)`。
    fn find_ccd_source_for_device(device_name: &str) -> Result<(LUID, u32), InfraError> {
        let paths = query_active_ccd_paths()?;

        for path in paths {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `src_name.header` 准确指定了结构体类型与字节长度。
            let rc = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) };
            if rc != ERROR_SUCCESS.0 as i32 {
                continue;
            }
            let gdi_name = utf16_null_terminated(&src_name.viewGdiDeviceName);
            if gdi_name.eq_ignore_ascii_case(device_name) {
                return Ok((path.sourceInfo.adapterId, path.sourceInfo.id));
            }
        }

        Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!("未能在 Windows CCD 活跃路径中找到显示器 {device_name}"),
        })
    }

    /// 切换指定显示器的系统 DPI 缩放比例，首次改动前采集原相对索引并在 Win32 写入成功后记录恢复表。
    pub(super) fn set_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        let (adapter_id, source_id) = find_ccd_source_for_device(&device_name)?;

        let mut dpi_get = DisplayConfigSourceDpiScaleGet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE,
                size: size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
                adapterId: adapter_id,
                id: source_id,
            },
            min_scale_rel: 0,
            cur_scale_rel: 0,
            max_scale_rel: 0,
        };
        // SAFETY: `dpi_get` 按 `#[repr(C)]` 匹配 Windows CCD DPI 查询结构布局。
        let get_rc = unsafe { DisplayConfigGetDeviceInfo(&mut dpi_get.header) };
        if get_rc != ERROR_SUCCESS.0 as i32 {
            return Err(InfraError::SystemControl {
                action: "set_display_scale",
                reason: format!(
                    "读取显示器 {device_name} 当前 DPI 缩放配置失败（Win32 错误码 {get_rc}）"
                ),
            });
        }

        let target_rel = compute_relative_dpi_scale(
            scale_percent,
            dpi_get.min_scale_rel,
            dpi_get.max_scale_rel,
        )?;
        let original_dpi = SavedDpiScale {
            adapter_id,
            source_id,
            scale_rel: dpi_get.cur_scale_rel,
        };

        // 仅在 CCD 写入真正成功后记录首次修改前的原始 DPI 偏移。
        apply_ccd_dpi_scale(&device_name, adapter_id, source_id, target_rel)?;

        let registry = RESTORE_REGISTRY.get_or_init(|| Mutex::new(DisplayRestoreTracker::new()));
        let mut guard = registry.lock().map_err(|_| InfraError::SystemControl {
            action: "set_display_scale",
            reason: "显示器恢复表锁已中毒".to_owned(),
        })?;
        guard.record_dpi_scale_if_absent(device_name, original_dpi);
        Ok(())
    }

    /// 调用 `DisplayConfigSetDeviceInfo(-4)` 将目标源显示器的相对 DPI 偏移写入系统。
    fn apply_ccd_dpi_scale(
        device_name: &str,
        adapter_id: LUID,
        source_id: u32,
        scale_rel: i32,
    ) -> Result<(), InfraError> {
        let dpi_set = DisplayConfigSourceDpiScaleSet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE,
                size: size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
                adapterId: adapter_id,
                id: source_id,
            },
            scale_rel,
        };
        // SAFETY: `dpi_set` 按 `#[repr(C)]` 匹配 Windows CCD DPI 写入结构布局。
        let set_rc = unsafe { DisplayConfigSetDeviceInfo(&dpi_set.header) };
        if set_rc != ERROR_SUCCESS.0 as i32 {
            return Err(InfraError::SystemControl {
                action: "set_display_scale",
                reason: format!(
                    "设置显示器 {device_name} 系统 DPI 缩放失败（Win32 错误码 {set_rc}）"
                ),
            });
        }
        Ok(())
    }

    /// 恢复全部在本次会话内修改过的显示器原始分辨率与系统 DPI 缩放。
    ///
    /// 设计约束与取舍：
    /// - 绝不提前 `std::mem::take` 清空整表，而是在锁外逐项执行易失性恢复（`CDS_TYPE(0)` 与 CCD 写回），
    ///   最后仅从 `RESTORE_REGISTRY` 移除成功条目，保留失败条目以便后续重试；
    /// - 单项失败不阻断其余显示器恢复。
    pub(super) fn restore_all() -> Result<(), InfraError> {
        let Some(registry) = RESTORE_REGISTRY.get() else {
            return Ok(());
        };
        let (resolutions, dpi_scales) = {
            let guard = registry.lock().map_err(|_| InfraError::SystemControl {
                action: "restore_display_settings",
                reason: "显示器恢复表锁已中毒".to_owned(),
            })?;
            guard.snapshot_entries()
        };
        if resolutions.is_empty() && dpi_scales.is_empty() {
            return Ok(());
        }

        let mut failures = Vec::new();
        let mut succeeded_resolutions = Vec::new();
        for (device_name, saved) in resolutions {
            let wide_name = to_wide_null(&device_name);
            let dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                dmPelsWidth: saved.width,
                dmPelsHeight: saved.height,
                dmDisplayFrequency: saved.refresh_hz,
                dmBitsPerPel: saved.bits_per_pel,
                dmFields: DEVMODE_FIELD_FLAGS(
                    DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_DISPLAYFREQUENCY.0 | DM_BITSPERPEL.0,
                ),
                ..Default::default()
            };
            // SAFETY: 使用易失性 `CDS_TYPE(0)` 立即恢复原始分辨率，不改写系统注册表并可精确判定单设备成败。
            let rc = unsafe {
                ChangeDisplaySettingsExW(
                    PCWSTR(wide_name.as_ptr()),
                    Some(&dm),
                    None,
                    CDS_TYPE(0),
                    None,
                )
            };
            if rc == DISP_CHANGE_SUCCESSFUL {
                succeeded_resolutions.push(device_name);
            } else {
                failures.push(format!(
                    "恢复 {device_name} 分辨率失败：{}",
                    format_disp_change_error(rc.0)
                ));
            }
        }

        let mut succeeded_dpi = Vec::new();
        for (device_name, saved) in dpi_scales {
            match apply_ccd_dpi_scale(
                &device_name,
                saved.adapter_id,
                saved.source_id,
                saved.scale_rel,
            ) {
                Ok(()) => succeeded_dpi.push(device_name),
                Err(err) => failures.push(err.to_string()),
            }
        }

        if !succeeded_resolutions.is_empty() || !succeeded_dpi.is_empty() {
            let mut guard = registry.lock().map_err(|_| InfraError::SystemControl {
                action: "restore_display_settings",
                reason: "显示器恢复表锁已中毒".to_owned(),
            })?;
            guard.remove_restored(&succeeded_resolutions, &succeeded_dpi);
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_display_settings",
                reason: failures.join("；"),
            })
        }
    }

    /// 将定长 UTF-16 缓冲截取至首个 NUL 终止符。
    fn utf16_null_terminated(buffer: &[u16]) -> String {
        let end = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }

    /// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
    fn to_wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
