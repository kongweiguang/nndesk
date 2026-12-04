//! Windows DXGI/GDI 内存态分辨率切换、拒止物理屏“假成功”与分辨率-DPI 记忆联动实现。
//!
//! 设计约束：
//! - `ChangeDisplaySettingsExW` 一律使用 `CDS_TYPE(0)`（`dwFlags = 0` 内存临时态），绝不触碰注册表；
//! - 物理屏模式不匹配或回弹至旧分辨率时拒绝返回假成功，显式抛出 `PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE`；
//! - 分辨率切换成功后自动应用并联动该分辨率记忆的 DPI 档位，用户手动调 DPI 时自动持久化记忆到 `display_dpi_memory.json`。
//!
//! @author kongweiguang

use nndesk_application::ports::system::DisplayModeDescriptor;

use crate::error::InfraError;

/// 枚举指定显示器过滤去重后的分辨率列表入口。
pub(crate) fn list_modes_entry(display_id: u16) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
    #[cfg(windows)]
    {
        win_impl::list_modes(display_id)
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

/// 切换指定显示器分辨率并联动最适 DPI 入口。
pub(crate) fn set_mode_entry(
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_impl::set_mode(display_id, width, height, refresh_hz)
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

/// 查询指定显示器实时系统 DPI 缩放百分比入口。
pub(crate) fn get_scale_entry(display_id: u16) -> Result<u16, InfraError> {
    #[cfg(windows)]
    {
        win_impl::get_scale(display_id)
    }
    #[cfg(not(windows))]
    {
        let _ = display_id;
        Err(InfraError::Unsupported {
            feature: "display_scale_switch",
            reason: "当前非 Windows 平台，不支持读取 Windows 系统 DPI 缩放比例".to_owned(),
        })
    }
}

/// 实时设置指定显示器系统 DPI 缩放并按当前分辨率持久化记忆入口。
pub(crate) fn set_scale_entry(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_impl::set_scale(display_id, scale_percent)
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

/// 恢复会话期间全部已修改显示器的原始分辨率与原始系统 DPI 入口。
pub(crate) fn restore_all_entry() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_impl::restore_all()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use std::{
        mem::size_of,
        sync::{Mutex, OnceLock},
    };

    use nndesk_application::ports::system::DisplayModeDescriptor;
    use windows::{
        Win32::Graphics::{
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
        core::PCWSTR,
    };

    use crate::{
        error::InfraError,
        platform::{
            virtual_display::format_disp_change_error,
            virtual_display_win::{
                enumerate_host_display_adapters, enumerate_supported_modes, to_wide_null,
                utf16_null_terminated,
            },
            win_display_ccd_scale::{
                SavedDpiScale, apply_ccd_scale_percent_for_device,
                get_ccd_scale_percent_for_device, persist_dpi_memory_snapshot, with_dpi_memory,
                write_ccd_dpi_scale_raw,
            },
            win_display_mode::{
                DisplayRestoreTracker, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                filter_and_sort_display_modes, select_closest_physical_mode,
            },
        },
    };

    #[derive(Clone, Copy)]
    struct SavedResolution {
        width: u32,
        height: u32,
        refresh_hz: u32,
        bits_per_pel: u32,
    }

    static RESTORE_REGISTRY: OnceLock<
        Mutex<DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
    > = OnceLock::new();

    /// 按与 DXGI 抓屏端一致的顺序枚举活跃硬件显示输出名称。
    fn enumerate_dxgi_active_device_names() -> Result<Vec<String>, InfraError> {
        let mut names = Vec::new();
        // SAFETY: 只读枚举 DXGI 硬件适配器与已附着桌面的输出设备名。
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
                if (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0 {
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
                reason: "DXGI 未枚举到任何附着桌面的显示输出".to_owned(),
            });
        }
        Ok(names)
    }

    /// 将 0-based `display_id` 解析为活跃 GDI 设备名（如 `\\.\DISPLAY1`）。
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

        let active: Vec<_> = enumerate_host_display_adapters()?
            .into_iter()
            .filter(|item| item.active && !item.mirroring_driver && !item.device_name.is_empty())
            .collect();
        if let Some(found) = active.get(usize::from(display_id)) {
            return Ok(found.device_name.clone());
        }
        Err(InfraError::invalid_input(
            "display_id",
            format!(
                "显示器编号 {display_id} 超出当前活跃显示器数量（共 {} 块）",
                active.len()
            ),
        ))
    }

    fn read_current_saved_resolution(device_name: &str) -> Result<SavedResolution, InfraError> {
        let wide_name = to_wide_null(device_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充准确 `dmSize`。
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

    pub(super) fn list_modes(display_id: u16) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        let raw_modes = enumerate_supported_modes(&device_name)?;
        Ok(filter_and_sort_display_modes(&raw_modes))
    }

    /// 切换指定显示器分辨率与刷新率（`dwFlags = 0`），并在成功后自动联动该分辨率对应的记忆/推荐 DPI。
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
        let original = read_current_saved_resolution(&device_name)?;
        let supported = enumerate_supported_modes(&device_name)?;

        let Some(chosen) = select_closest_physical_mode(&supported, width, height, refresh_hz)
        else {
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "物理显示器 {device_name} 的 EDID 不支持目标分辨率 {width}x{height}@{}Hz，请切换至虚拟屏或超级屏模式适配",
                    refresh_hz
                ),
            });
        };

        // 若请求尺寸与原尺寸不同，但候选模式却静默回弹到原尺寸且未请求变更刷新率，拒绝返回“假成功”！
        if (width != original.width || height != original.height)
            && chosen.width == original.width
            && chosen.height == original.height
            && (refresh_hz == 0 || u32::from(refresh_hz) == original.refresh_hz)
        {
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "物理显示器 {device_name} 仅支持保持当前 {}x{} 而无法贴合目标 {width}x{height}，需启用虚拟屏/超级屏适配",
                    original.width, original.height
                ),
            });
        }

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

        // SAFETY: 强制使用 `CDS_TYPE(0)`（`dwFlags = 0` 内存临时态），绝不写入注册表。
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
        {
            let mut guard = registry.lock().map_err(|_| InfraError::SystemControl {
                action: "set_display_mode",
                reason: "显示器恢复表锁已中毒".to_owned(),
            })?;
            guard.record_resolution_if_absent(device_name.clone(), original);
        }

        // 联动应用该分辨率档位记忆（或智能默认）的最适系统 DPI 缩放比例。
        let preferred_dpi =
            with_dpi_memory(|mem| mem.resolve_scale_for(chosen.width, chosen.height));
        let _ = apply_scale_for_device(&device_name, preferred_dpi, true, false);
        Ok(())
    }

    pub(super) fn get_scale(display_id: u16) -> Result<u16, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        get_ccd_scale_percent_for_device(&device_name)
    }

    pub(super) fn set_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        apply_scale_for_device(&device_name, scale_percent, false, true)
    }

    fn apply_scale_for_device(
        device_name: &str,
        scale_percent: u16,
        clamp_to_monitor_bounds: bool,
        persist_for_current_res: bool,
    ) -> Result<(), InfraError> {
        let (original_dpi, effective_pct) = apply_ccd_scale_percent_for_device(
            device_name,
            scale_percent,
            clamp_to_monitor_bounds,
        )?;

        let registry = RESTORE_REGISTRY.get_or_init(|| Mutex::new(DisplayRestoreTracker::new()));
        if let Ok(mut guard) = registry.lock() {
            guard.record_dpi_scale_if_absent(device_name.to_owned(), original_dpi);
        }

        if persist_for_current_res && let Ok(cur_res) = read_current_saved_resolution(device_name) {
            let snapshot = with_dpi_memory(|mem| {
                let _ = mem.remember(cur_res.width, cur_res.height, effective_pct);
                mem.clone()
            });
            persist_dpi_memory_snapshot(&snapshot);
        }
        Ok(())
    }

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
            // SAFETY: 使用易失性 `CDS_TYPE(0)`（`dwFlags = 0`）恢复会话前原始分辨率。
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
            match write_ccd_dpi_scale_raw(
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
}
