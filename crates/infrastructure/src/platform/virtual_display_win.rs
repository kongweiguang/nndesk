//! Windows GDI 显示适配器枚举、物理拓扑快照采集、虚拟屏分辨率匹配与原子拓扑还原实现。
//!
//! 本模块仅在真实调用激活或还原时执行 `ChangeDisplaySettingsExW`；所有只读探测与快照采集绝不改动系统显示配置。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::mem::size_of;

#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_SET_PRIMARY, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW,
    DEVMODE_FIELD_FLAGS, DEVMODEW, DISP_CHANGE, DISP_CHANGE_SUCCESSFUL,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER,
    DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW, EnumDisplaySettingsExW,
};
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
use crate::platform::virtual_display::{
    DisplayModeCandidate, DisplayTopologyEntry, TopologyRestoreOp, classify_virtual_driver,
    compute_primary_switch_shifts, format_disp_change_error, is_virtual_topology_entry,
    plan_primary_detach_promotion, plan_topology_restore, rank_usable_virtual_adapters,
    select_best_display_mode,
};
use crate::{
    error::InfraError,
    platform::virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
};

/// 枚举当前宿主操作系统的全部显示适配器；非 Windows 平台返回空切片。
#[cfg(windows)]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    const MAX_ADAPTERS: u32 = 128;
    let mut adapters = Vec::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并设置准确大小 `cb`，`lpdevice` 传入 `None` 按索引枚举本机显示适配器。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        let device_string = utf16_null_terminated(&device.DeviceString);
        let device_id = utf16_null_terminated(&device.DeviceID);
        let flags = device.StateFlags.0;
        let active = (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) != 0;
        let primary = (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let mirroring_driver = (flags & DISPLAY_DEVICE_MIRRORING_DRIVER.0) != 0;
        let detected_virtual_driver = classify_virtual_driver(&device_string, &device_id);
        adapters.push(DisplayAdapterInfo {
            device_name,
            device_string,
            device_id,
            active,
            primary,
            mirroring_driver,
            detected_virtual_driver,
        });
    }
    Ok(adapters)
}

/// 非 Windows 平台当前无本地 Windows GDI 显示适配器枚举实现，返回空列表。
#[cfg(not(windows))]
pub(crate) fn enumerate_host_display_adapters() -> Result<Vec<DisplayAdapterInfo>, InfraError> {
    Ok(Vec::new())
}

/// 采集当前主机所有显示器的只读拓扑快照（分辨率、刷新率、坐标与主屏状态），供超级屏退出或崩溃时精确回滚。
#[cfg(windows)]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    let adapters = enumerate_host_display_adapters()?;
    let mut entries = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let mode = read_current_display_mode(&adapter.device_name);
        let (x, y, width, height, refresh_hz, bits_per_pel) = mode.unwrap_or_default();
        entries.push(DisplayTopologyEntry {
            device_name: adapter.device_name,
            device_string: adapter.device_string,
            device_id: adapter.device_id,
            active: adapter.active,
            primary: adapter.primary,
            position_x: x,
            position_y: y,
            width,
            height,
            refresh_hz,
            bits_per_pel,
            detected_virtual_driver: adapter.detected_virtual_driver,
        });
    }
    Ok(DisplayTopologySnapshot { entries })
}

/// 非 Windows 平台返回空拓扑快照。
#[cfg(not(windows))]
pub(crate) fn capture_host_topology_snapshot() -> Result<DisplayTopologySnapshot, InfraError> {
    Ok(DisplayTopologySnapshot {
        entries: Vec::new(),
    })
}

/// 枚举指定 Windows 显示设备支持的候选分辨率与刷新率列表。
#[cfg(windows)]
pub(crate) fn enumerate_supported_modes(
    device_name: &str,
) -> Result<Vec<DisplayModeCandidate>, InfraError> {
    const MAX_MODES: u32 = 2048;
    let wide_name = to_wide_null(device_name);
    let mut modes = Vec::new();
    for index in 0..MAX_MODES {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已清零并填充准确 `dmSize`。
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() {
            break;
        }
        if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            continue;
        }
        let refresh_hz = u16::try_from(dm.dmDisplayFrequency).unwrap_or(60);
        let candidate = DisplayModeCandidate {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz,
            bits_per_pel: dm.dmBitsPerPel,
        };
        if !modes.contains(&candidate) {
            modes.push(candidate);
        }
    }
    Ok(modes)
}

/// 探测单个 Windows 虚拟显示适配器当前是否真正可用：
/// 必须是非镜像虚拟驱动，且 `EnumDisplaySettingsExW` 上报了至少一种显示模式，或者已通过
/// `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP` 挂载到桌面；彻底过滤掉未插屏、零模式的空壳虚拟适配器。
#[cfg(windows)]
pub(crate) fn is_windows_virtual_adapter_usable(adapter: &DisplayAdapterInfo) -> bool {
    if adapter.mirroring_driver || adapter.detected_virtual_driver.is_none() {
        return false;
    }
    if adapter.active {
        return true;
    }
    enumerate_supported_modes(&adapter.device_name)
        .map(|modes| !modes.is_empty())
        .unwrap_or(false)
}

/// 非 Windows 平台无 Windows 虚拟显示适配器可用性探测。
#[cfg(not(windows))]
pub(crate) fn is_windows_virtual_adapter_usable(_adapter: &DisplayAdapterInfo) -> bool {
    false
}

/// 判断当前 Windows 宿主机是否至少存在一个真正可用（已插屏或上报有效模式）的虚拟显示器适配器。
/// 与激活路径共用同一套筛选标准，杜绝能力声明上报假开关。
#[cfg(windows)]
pub(crate) fn has_usable_windows_virtual_display() -> bool {
    enumerate_host_display_adapters()
        .map(|adapters| {
            !rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable).is_empty()
        })
        .unwrap_or(false)
}

/// 非 Windows 平台返回 `false`。
#[cfg(not(windows))]
pub(crate) fn has_usable_windows_virtual_display() -> bool {
    false
}

/// 在已安装的 Windows 虚拟显示器上匹配并应用目标分辨率、刷新率与主屏属性。
///
/// 设计取舍：
/// - 绝不在 `enumerate_supported_modes` 为空时伪造模式强切，避免对未插屏空壳驱动触发无意义的 `DISP_CHANGE_RESTART`；
/// - 跳过在原主屏尚未平移前对 `(0, 0)` 执行 `CDS_TEST`（重叠坐标会误导 GDI 拒绝合法拓扑）；
/// - 统一使用 `CDS_UPDATEREGISTRY | CDS_NORESET` 分步暂存虚拟屏与原活跃屏坐标，再以 `CDS_TYPE(0)` 一次性提交。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) -> Result<(), InfraError> {
    let supported = enumerate_supported_modes(&adapter.device_name)?;
    let Some(chosen) = select_best_display_mode(&supported, width, height, refresh_hz) else {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "虚拟显示器 {}（{}）未上报任何可用显示模式，可能尚未插入虚拟监视器或驱动处于停用状态",
                adapter.device_name, adapter.device_string
            ),
        });
    };

    let wide_name = to_wide_null(&adapter.device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: chosen.width,
        dmPelsHeight: chosen.height,
        dmDisplayFrequency: u32::from(chosen.refresh_hz),
        dmBitsPerPel: if chosen.bits_per_pel >= 16 {
            chosen.bits_per_pel
        } else {
            32
        },
        dmFields: DEVMODE_FIELD_FLAGS(
            DM_PELSWIDTH.0
                | DM_PELSHEIGHT.0
                | DM_DISPLAYFREQUENCY.0
                | DM_BITSPERPEL.0
                | DM_POSITION.0,
        ),
        ..Default::default()
    };
    let (pos_x, pos_y) = if make_primary {
        (0, 0)
    } else {
        snapshot.right_most_active_edge_excluding(&adapter.device_name)
    };
    dm.Anonymous1.Anonymous2.dmPosition.x = pos_x;
    dm.Anonymous1.Anonymous2.dmPosition.y = pos_y;

    let mut staged_devices = Vec::new();
    let mut flags = CDS_UPDATEREGISTRY.0 | CDS_NORESET.0;
    if make_primary {
        flags |= CDS_SET_PRIMARY.0;
    }
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已按驱动枚举出的支持模式精确填充，先暂存待统一提交。
    let stage_rc = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            Some(&dm),
            None,
            CDS_TYPE(flags),
            None,
        )
    };
    if stage_rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "暂存虚拟显示器 {}（{}）配置 {}x{}@{}Hz 失败：{}",
                adapter.device_name,
                adapter.device_string,
                chosen.width,
                chosen.height,
                chosen.refresh_hz,
                format_disp_change_error(stage_rc.0)
            ),
        });
    }
    staged_devices.push(adapter.device_name.clone());

    // 切换新主屏到 (0, 0) 时，同步暂存原主屏及其他活跃屏的右移坐标，杜绝坐标重叠与 GDI 拒绝提交。
    if make_primary {
        let shifts = compute_primary_switch_shifts(snapshot, &adapter.device_name, chosen.width);
        for (other_device, shifted_x, shifted_y) in shifts {
            let wide_other = to_wide_null(&other_device);
            let mut other_dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                dmFields: DEVMODE_FIELD_FLAGS(DM_POSITION.0),
                ..Default::default()
            };
            other_dm.Anonymous1.Anonymous2.dmPosition.x = shifted_x;
            other_dm.Anonymous1.Anonymous2.dmPosition.y = shifted_y;

            // SAFETY: 仅更新已有活跃显示器的 `DM_POSITION`，配合 `CDS_NORESET` 与新主屏一并原子提交。
            let shift_rc = unsafe {
                ChangeDisplaySettingsExW(
                    PCWSTR(wide_other.as_ptr()),
                    Some(&other_dm),
                    None,
                    CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
                    None,
                )
            };
            if shift_rc != DISP_CHANGE_SUCCESSFUL {
                rollback_staged_registry_entries(snapshot, &staged_devices);
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "切换主屏前暂存已有显示器 {other_device} 坐标 ({shifted_x}, {shifted_y}) 失败：{}",
                        format_disp_change_error(shift_rc.0)
                    ),
                });
            }
            staged_devices.push(other_device);
        }
    }

    if let Err(err) = commit_display_settings_change() {
        rollback_staged_registry_entries(snapshot, &staged_devices);
        return Err(err);
    }
    Ok(())
}

/// 分离并停用指定 Windows 虚拟显示器（将其宽高置 0 脱离桌面）。
///
/// 设计约束与取舍：
/// - 若目标虚拟显示器在实时拓扑中已经脱离桌面，直接幂等返回 `Ok(())`，避免重复分离报错；
/// - 严禁分离物理显示器（若目标在实时拓扑中不属于虚拟驱动，直接拒绝），且严禁分离系统唯一存活显示器；
/// - 若目标虚拟显示器当前恰好处于主屏态，必须先在同一 `CDS_NORESET` 批次内将物理/备用活跃显示器
///   暂存晋升为 `(0, 0)` 主屏（`CDS_UPDATEREGISTRY | CDS_NORESET | CDS_SET_PRIMARY`）并同步平移其余活跃屏，
///   再暂存分离该虚拟显示器，最后仅执行一次 `commit_display_settings_change()` 原子提交；任何步骤失败均回滚已暂存注册表项。
#[cfg(windows)]
pub(crate) fn detach_windows_virtual_adapter(device_name: &str) -> Result<(), InfraError> {
    let live_snapshot = capture_host_topology_snapshot()?;
    let Some(target_entry) = live_snapshot
        .entries
        .iter()
        .find(|entry| entry.device_name.eq_ignore_ascii_case(device_name))
    else {
        return Ok(());
    };
    if !target_entry.active {
        return Ok(());
    }
    if !is_virtual_topology_entry(target_entry) {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "拒绝分离物理显示器 {}（{}）：仅允许分离虚拟显示器驱动",
                target_entry.device_name, target_entry.device_string
            ),
        });
    }
    let other_active_count = live_snapshot
        .entries
        .iter()
        .filter(|entry| entry.active && !entry.device_name.eq_ignore_ascii_case(device_name))
        .count();
    if other_active_count == 0 {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "拒绝分离当前唯一活跃显示器 {device_name}：分离后宿主机将失去所有可用显示输出"
            ),
        });
    }

    let mut staged_devices = Vec::new();
    if let Some((promote_device, other_shifts)) =
        plan_primary_detach_promotion(&live_snapshot, device_name)
    {
        let wide_promote = to_wide_null(&promote_device);
        let mut promote_dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DEVMODE_FIELD_FLAGS(DM_POSITION.0),
            ..Default::default()
        };
        promote_dm.Anonymous1.Anonymous2.dmPosition.x = 0;
        promote_dm.Anonymous1.Anonymous2.dmPosition.y = 0;

        // SAFETY: `wide_promote` 以 NUL 结尾，在分离当前主屏前先暂存物理/备用活跃屏晋升为主屏 `(0, 0)`。
        let promote_rc = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_promote.as_ptr()),
                Some(&promote_dm),
                None,
                CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0 | CDS_SET_PRIMARY.0),
                None,
            )
        };
        if promote_rc != DISP_CHANGE_SUCCESSFUL {
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "分离主虚拟显示器 {device_name} 前暂存恢复主屏 {promote_device} 失败：{}",
                    format_disp_change_error(promote_rc.0)
                ),
            });
        }
        staged_devices.push(promote_device);

        for (other_device, shifted_x, shifted_y) in other_shifts {
            let wide_other = to_wide_null(&other_device);
            let mut other_dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                dmFields: DEVMODE_FIELD_FLAGS(DM_POSITION.0),
                ..Default::default()
            };
            other_dm.Anonymous1.Anonymous2.dmPosition.x = shifted_x;
            other_dm.Anonymous1.Anonymous2.dmPosition.y = shifted_y;

            // SAFETY: 仅平移其余活跃屏相对坐标以配合新主屏 `(0, 0)` 无重叠提交。
            let shift_rc = unsafe {
                ChangeDisplaySettingsExW(
                    PCWSTR(wide_other.as_ptr()),
                    Some(&other_dm),
                    None,
                    CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
                    None,
                )
            };
            if shift_rc != DISP_CHANGE_SUCCESSFUL {
                rollback_staged_registry_entries(&live_snapshot, &staged_devices);
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "分离主虚拟显示器 {device_name} 前暂存显示器 {other_device} 坐标 ({shifted_x}, {shifted_y}) 失败：{}",
                        format_disp_change_error(shift_rc.0)
                    ),
                });
            }
            staged_devices.push(other_device);
        }
    }

    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: 0,
        dmPelsHeight: 0,
        dmFields: DEVMODE_FIELD_FLAGS(DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_POSITION.0),
        ..Default::default()
    };
    dm.Anonymous1.Anonymous2.dmPosition.x = 0;
    dm.Anonymous1.Anonymous2.dmPosition.y = 0;

    // SAFETY: `wide_name` 与 `dm` 有效，与可能的新主屏暂存项合并后由一次 `commit_display_settings_change` 统一提交。
    let rc = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            Some(&dm),
            None,
            CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
            None,
        )
    };
    if rc != DISP_CHANGE_SUCCESSFUL {
        rollback_staged_registry_entries(&live_snapshot, &staged_devices);
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "分离虚拟显示器 {device_name} 失败：{}",
                format_disp_change_error(rc.0)
            ),
        });
    }
    staged_devices.push(device_name.to_owned());

    if let Err(err) = commit_display_settings_change() {
        rollback_staged_registry_entries(&live_snapshot, &staged_devices);
        return Err(err);
    }
    Ok(())
}

/// 按之前保存的 `DisplayTopologySnapshot` 安全还原物理/虚拟显示拓扑。
///
/// 设计约束与取舍：
/// - 全部规划决策交由纯函数 `plan_topology_restore(snapshot, &live_snapshot)` 产出：
///   严禁对任何物理显示器执行 `0x0` 分离，过期第三方虚拟屏快照在物理屏已在线时直接跳过（零 Win32 调用）；
/// - 必选主屏或无重叠平移暂存失败时，立即中止并回滚本次事务已暂存的注册表项，绝不提交半成品破坏性拓扑；
/// - 非必选副屏（例如会话期间拔线的历史外接屏）失败不阻断物理主屏归位与虚拟屏分离，但若最终 `commit` 失败则全量回滚注册表。
#[cfg(windows)]
pub(crate) fn restore_host_topology_snapshot(
    snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    if snapshot.entries.is_empty() {
        return Ok(());
    }
    let live_snapshot = capture_host_topology_snapshot()?;
    let plan = plan_topology_restore(snapshot, &live_snapshot);
    if plan.ops.is_empty() {
        return Ok(());
    }

    let mut staged_devices = Vec::new();
    let mut non_critical_failures = Vec::new();

    for op in plan.ops {
        match op {
            TopologyRestoreOp::RestoreActive {
                entry,
                required_primary,
            } => {
                let wide_name = to_wide_null(&entry.device_name);
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    dmPelsWidth: entry.width,
                    dmPelsHeight: entry.height,
                    dmDisplayFrequency: u32::from(entry.refresh_hz.max(30)),
                    dmBitsPerPel: if entry.bits_per_pel >= 16 {
                        entry.bits_per_pel
                    } else {
                        32
                    },
                    dmFields: DEVMODE_FIELD_FLAGS(
                        DM_PELSWIDTH.0
                            | DM_PELSHEIGHT.0
                            | DM_DISPLAYFREQUENCY.0
                            | DM_BITSPERPEL.0
                            | DM_POSITION.0,
                    ),
                    ..Default::default()
                };
                dm.Anonymous1.Anonymous2.dmPosition.x = entry.position_x;
                dm.Anonymous1.Anonymous2.dmPosition.y = entry.position_y;

                let mut flags = CDS_UPDATEREGISTRY.0 | CDS_NORESET.0;
                if entry.primary {
                    flags |= CDS_SET_PRIMARY.0;
                }
                // SAFETY: `wide_name` 与 `dm` 有效，使用 `CDS_NORESET` 批量暂存，关键项失败立即回滚。
                let rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(wide_name.as_ptr()),
                        Some(&dm),
                        None,
                        CDS_TYPE(flags),
                        None,
                    )
                };
                if rc == DISP_CHANGE_SUCCESSFUL {
                    staged_devices.push(entry.device_name);
                } else if required_primary {
                    rollback_staged_registry_entries(&live_snapshot, &staged_devices);
                    return Err(InfraError::VirtualDisplay {
                        reason: format!(
                            "恢复原主屏 {} 失败（已中止提交并回滚注册表暂存）：{}",
                            entry.device_name,
                            format_disp_change_error(rc.0)
                        ),
                    });
                } else {
                    non_critical_failures.push(format!(
                        "{}({})",
                        entry.device_name,
                        format_disp_change_error(rc.0)
                    ));
                }
            }
            TopologyRestoreOp::ShiftLivePhysical {
                device_name,
                position_x,
                position_y,
            } => {
                let wide_name = to_wide_null(&device_name);
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    dmFields: DEVMODE_FIELD_FLAGS(DM_POSITION.0),
                    ..Default::default()
                };
                dm.Anonymous1.Anonymous2.dmPosition.x = position_x;
                dm.Anonymous1.Anonymous2.dmPosition.y = position_y;
                // SAFETY: 仅更新在线物理副屏 `DM_POSITION` 消除重叠，不改变分辨率或启用状态。
                let rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(wide_name.as_ptr()),
                        Some(&dm),
                        None,
                        CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
                        None,
                    )
                };
                if rc == DISP_CHANGE_SUCCESSFUL {
                    staged_devices.push(device_name);
                } else {
                    rollback_staged_registry_entries(&live_snapshot, &staged_devices);
                    return Err(InfraError::VirtualDisplay {
                        reason: format!(
                            "平移在线物理副屏 {device_name} 坐标 ({position_x}, {position_y}) 失败（已中止提交并回滚）：{}",
                            format_disp_change_error(rc.0)
                        ),
                    });
                }
            }
            TopologyRestoreOp::DetachVirtual { device_name } => {
                let wide_name = to_wide_null(&device_name);
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    dmPelsWidth: 0,
                    dmPelsHeight: 0,
                    dmFields: DEVMODE_FIELD_FLAGS(DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_POSITION.0),
                    ..Default::default()
                };
                dm.Anonymous1.Anonymous2.dmPosition.x = 0;
                dm.Anonymous1.Anonymous2.dmPosition.y = 0;
                // SAFETY: `plan_topology_restore` 已严格保证该设备是实时挂载的虚拟驱动而非物理显示器。
                let rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(wide_name.as_ptr()),
                        Some(&dm),
                        None,
                        CDS_TYPE(CDS_UPDATEREGISTRY.0 | CDS_NORESET.0),
                        None,
                    )
                };
                if rc == DISP_CHANGE_SUCCESSFUL {
                    staged_devices.push(device_name);
                } else {
                    non_critical_failures.push(format!(
                        "{}({})",
                        device_name,
                        format_disp_change_error(rc.0)
                    ));
                }
            }
        }
    }

    let commit_res = if !staged_devices.is_empty() {
        match commit_display_settings_change() {
            Ok(()) => Ok(()),
            Err(err) => {
                rollback_staged_registry_entries(&live_snapshot, &staged_devices);
                Err(err)
            }
        }
    } else {
        Ok(())
    };

    match (non_critical_failures.is_empty(), commit_res) {
        (true, Ok(())) => Ok(()),
        (false, Ok(())) => Err(InfraError::VirtualDisplay {
            reason: format!(
                "部分非关键显示器拓扑恢复失败：{}",
                non_critical_failures.join(", ")
            ),
        }),
        (true, Err(err)) => Err(err),
        (false, Err(err)) => Err(InfraError::VirtualDisplay {
            reason: format!(
                "恢复显示器拓扑失败（{}），提交也失败并已回滚：{err}",
                non_critical_failures.join(", ")
            ),
        }),
    }
}

/// 将本次失败事务中已通过 `CDS_UPDATEREGISTRY | CDS_NORESET` 改写注册表的设备按调用前 `pre_tx_snapshot` 原样写回，
/// 防止脏配置残留在 Windows 显示注册表中于后续任意刷新或重启时破坏用户桌面。
#[cfg(windows)]
fn rollback_staged_registry_entries(
    pre_tx_snapshot: &DisplayTopologySnapshot,
    staged_devices: &[String],
) {
    if staged_devices.is_empty() {
        return;
    }
    let mut to_revert: Vec<&DisplayTopologyEntry> = pre_tx_snapshot
        .entries
        .iter()
        .filter(|entry| {
            staged_devices
                .iter()
                .any(|dev| dev.eq_ignore_ascii_case(&entry.device_name))
        })
        .collect();
    to_revert.sort_by_key(|entry| (!entry.primary, !entry.active));

    for entry in to_revert {
        let wide_name = to_wide_null(&entry.device_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let mut flags = CDS_UPDATEREGISTRY.0 | CDS_NORESET.0;
        if entry.active && entry.width > 0 && entry.height > 0 {
            dm.dmPelsWidth = entry.width;
            dm.dmPelsHeight = entry.height;
            dm.dmDisplayFrequency = u32::from(entry.refresh_hz.max(30));
            dm.dmBitsPerPel = if entry.bits_per_pel >= 16 {
                entry.bits_per_pel
            } else {
                32
            };
            dm.dmFields = DEVMODE_FIELD_FLAGS(
                DM_PELSWIDTH.0
                    | DM_PELSHEIGHT.0
                    | DM_DISPLAYFREQUENCY.0
                    | DM_BITSPERPEL.0
                    | DM_POSITION.0,
            );
            dm.Anonymous1.Anonymous2.dmPosition.x = entry.position_x;
            dm.Anonymous1.Anonymous2.dmPosition.y = entry.position_y;
            if entry.primary {
                flags |= CDS_SET_PRIMARY.0;
            }
        } else {
            dm.dmPelsWidth = 0;
            dm.dmPelsHeight = 0;
            dm.dmFields = DEVMODE_FIELD_FLAGS(DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_POSITION.0);
        }
        // SAFETY: 仅按事务前真实状态写回注册表暂存项以撤销脏写入，不触发全局提交。
        let _ = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(flags),
                None,
            )
        };
    }
}

/// 非 Windows 平台对激活与拓扑恢复显式返回未支持错误，绝不假成功。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _adapter: &DisplayAdapterInfo,
    _snapshot: &DisplayTopologySnapshot,
    _width: u32,
    _height: u32,
    _refresh_hz: u16,
    _make_primary: bool,
) -> Result<(), InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "当前操作系统不支持 Windows GDI/IddCx 虚拟显示器激活".to_owned(),
    })
}

/// 非 Windows 平台分离虚拟显示器安全返回成功（无托管 Windows 虚拟屏）。
#[cfg(not(windows))]
pub(crate) fn detach_windows_virtual_adapter(_device_name: &str) -> Result<(), InfraError> {
    Ok(())
}

/// 非 Windows 平台拓扑快照还原安全空操作。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_snapshot(
    _snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    Ok(())
}

/// 提交所有已通过 `CDS_NORESET` 暂存的显示配置变更，原子刷新 Windows 桌面拓扑。
///
/// 约束说明：依据 Microsoft 文档，批量暂存后的提交应使用 `dwflags = 0`（`CDS_TYPE(0)`）而非 `CDS_RESET`，
/// 以免在多屏切换或虚拟屏挂载时强制触发无谓的全局模式重置。
#[cfg(windows)]
pub(crate) fn commit_display_settings_change() -> Result<(), InfraError> {
    // SAFETY: 传入空设备名与空 DEVMODE 及 `CDS_TYPE(0)` 表示提交所有已暂存的 `ChangeDisplaySettingsExW` 变更。
    let rc: DISP_CHANGE =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if rc != DISP_CHANGE_SUCCESSFUL {
        return Err(InfraError::VirtualDisplay {
            reason: format!("提交显示拓扑变更失败：{}", format_disp_change_error(rc.0)),
        });
    }
    Ok(())
}

/// 读取单个显示设备的当前运行模式（位置、分辨率、刷新率与色深）。
#[cfg(windows)]
fn read_current_display_mode(device_name: &str) -> Option<(i32, i32, u32, u32, u16, u32)> {
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充正确大小。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: `dmPosition` 属于 `DEVMODEW` 显示分支成员，调用 `EnumDisplaySettingsExW` 后该分支有效。
    let (x, y) = unsafe {
        (
            dm.Anonymous1.Anonymous2.dmPosition.x,
            dm.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    let hz = u16::try_from(dm.dmDisplayFrequency).unwrap_or(60);
    Some((x, y, dm.dmPelsWidth, dm.dmPelsHeight, hz, dm.dmBitsPerPel))
}

/// 将 Win32 定长 UTF-16 缓冲截取至首个 NUL 终止符并解码为 Rust `String`。
#[cfg(windows)]
fn utf16_null_terminated(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
