//! Windows CCD 内存态显示拓扑编排（主屏切换、超级屏独占旁路、单虚拟屏分离与物理基线还原）。
//!
//! 根因治本说明：
//! - 严禁写入显示配置注册表数据库，全部多屏坐标/主屏/附着状态调整通过
//!   `SetDisplayConfig(..., SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES)` 在内存态生效，
//!   分辨率与高刷通过 `apply_in_memory_display_mode`（`ChangeDisplaySettingsExW` `dwFlags = 0`）生效；
//! - 即使宿主机在远控期间突然断电或蓝屏，Windows 显示配置数据库也完好无损。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::mem::size_of;

#[cfg(windows)]
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
        SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, POINTL},
};

#[cfg(windows)]
use crate::platform::{
    virtual_display::{TopologyRestoreOp, is_virtual_topology_entry, plan_topology_restore},
    virtual_display_win::{
        apply_in_memory_display_mode, capture_host_topology_snapshot, utf16_null_terminated,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
        win_idd_driver::VirtualDisplayMountMode,
    },
};

#[cfg(windows)]
const PATH_ACTIVE_BIT: u32 = 0x0000_0001;

/// 在已就绪的 Windows 虚拟显示器上应用内存态分辨率/高刷，并按挂载模式（扩展 / 无头主屏 / 超级屏独占）编排 CCD 拓扑。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mount_mode: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    // 若虚拟输出已通过 IddCx 插屏附着桌面，先用 `dwFlags = 0` 切换至精确分辨率与高刷；
    // 若尚未附着则先通过内存态 CCD 激活该源路径后再切换 `dwFlags = 0` 分辨率。
    if !adapter.active {
        let _ = attach_path_in_memory_ccd(&adapter.device_name);
    }

    apply_in_memory_display_mode(&adapter.device_name, width, height, refresh_hz)?;

    match mount_mode {
        VirtualDisplayMountMode::Extended => Ok(()),
        VirtualDisplayMountMode::HeadlessPrimary => {
            promote_virtual_to_primary_ccd(&adapter.device_name, width, snapshot, false)
        }
        VirtualDisplayMountMode::SuperScreenExclusive => {
            promote_virtual_to_primary_ccd(&adapter.device_name, width, snapshot, true)
        }
    }
}

/// 分离并停用指定 Windows 虚拟显示器（内存态 CCD 清除 `DISPLAYCONFIG_PATH_ACTIVE`，零注册表写入）。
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

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let mut detached_any = false;
    for path in &mut paths {
        if let Some(gdi) = source_gdi_name(path)
            && gdi.eq_ignore_ascii_case(device_name)
        {
            path.flags &= !PATH_ACTIVE_BIT;
            detached_any = true;
        }
    }
    if !detached_any {
        return Ok(());
    }

    // 若分离的恰好是原 `(0, 0)` 主屏，将剩余首个活跃屏幕源模式平移至 `(0, 0)` 担任主屏。
    if target_entry.primary
        && let Some(promote_path) = paths.iter().find(|p| (p.flags & PATH_ACTIVE_BIT) != 0)
    {
        set_source_mode_position(&mut modes, promote_path, 0, 0);
    }

    apply_ccd_in_memory(&paths, &modes, "分离虚拟显示器路径")
}

/// 按之前保存的 `DisplayTopologySnapshot` 在内存态安全还原物理/虚拟显示拓扑与分辨率。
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

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ALL_PATHS)?;
    let mut mode_targets = Vec::new();
    let mut touched_ccd = false;

    for op in &plan.ops {
        match op {
            TopologyRestoreOp::RestoreActive { entry, .. } => {
                for path in &mut paths {
                    if let Some(gdi) = source_gdi_name(path)
                        && gdi.eq_ignore_ascii_case(&entry.device_name)
                    {
                        path.flags |= PATH_ACTIVE_BIT;
                        set_source_mode_position(
                            &mut modes,
                            path,
                            entry.position_x,
                            entry.position_y,
                        );
                        touched_ccd = true;
                        break;
                    }
                }
                if entry.width > 0 && entry.height > 0 {
                    mode_targets.push((
                        entry.device_name.clone(),
                        entry.width,
                        entry.height,
                        entry.refresh_hz.max(60),
                    ));
                }
            }
            TopologyRestoreOp::ShiftLivePhysical {
                device_name,
                position_x,
                position_y,
            } => {
                for path in &paths {
                    if (path.flags & PATH_ACTIVE_BIT) != 0
                        && let Some(gdi) = source_gdi_name(path)
                        && gdi.eq_ignore_ascii_case(device_name)
                    {
                        set_source_mode_position(&mut modes, path, *position_x, *position_y);
                        touched_ccd = true;
                    }
                }
            }
            TopologyRestoreOp::DetachVirtual { device_name } => {
                for path in &mut paths {
                    if (path.flags & PATH_ACTIVE_BIT) != 0
                        && let Some(gdi) = source_gdi_name(path)
                        && gdi.eq_ignore_ascii_case(device_name)
                    {
                        path.flags &= !PATH_ACTIVE_BIT;
                        touched_ccd = true;
                    }
                }
            }
        }
    }

    if touched_ccd {
        apply_ccd_in_memory(&paths, &modes, "还原物理显示器拓扑基线")?;
    }

    let mut mode_errors = Vec::new();
    for (dev_name, w, h, hz) in mode_targets {
        if let Err(err) = apply_in_memory_display_mode(&dev_name, w, h, hz) {
            mode_errors.push(format!("{dev_name}: {err}"));
        }
    }
    if mode_errors.is_empty() {
        Ok(())
    } else {
        Err(InfraError::VirtualDisplay {
            reason: format!(
                "还原物理显示器内存态分辨率部分异常：{}",
                mode_errors.join("；")
            ),
        })
    }
}

/// 查询 Windows CCD 路径与模式表（内置 `ERROR_INSUFFICIENT_BUFFER` 重试以容忍虚拟屏热插拔瞬态并发）。
#[cfg(windows)]
fn query_ccd_buffers(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), InfraError> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: 只读查询 CCD 缓冲区尺寸。
        let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if rc != ERROR_SUCCESS {
            return Err(InfraError::VirtualDisplay {
                reason: format!("GetDisplayConfigBufferSizes 失败（Win32 错误码 {}）", rc.0),
            });
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: 缓冲区长度与 `GetDisplayConfigBufferSizes` 返回值严格一致。
        let qrc = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qrc == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            return Ok((paths, modes));
        }
        if qrc == ERROR_INSUFFICIENT_BUFFER && attempt + 1 < MAX_ATTEMPTS {
            continue;
        }
        return Err(InfraError::VirtualDisplay {
            reason: format!("QueryDisplayConfig 失败（Win32 错误码 {}）", qrc.0),
        });
    }
    Err(InfraError::VirtualDisplay {
        reason: "QueryDisplayConfig 多次重试后缓冲区仍不足".to_owned(),
    })
}

/// 纯内存态提交 CCD 显示配置（不含 `SDC_SAVE_TO_DATABASE`，绝不持久化污染系统库）。
#[cfg(windows)]
fn apply_ccd_in_memory(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    context: &str,
) -> Result<(), InfraError> {
    let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    // SAFETY: `paths` 与 `modes` 来自 `QueryDisplayConfig` 合法结构且不含 `SDC_SAVE_TO_DATABASE`。
    let rc = unsafe { SetDisplayConfig(Some(paths), Some(modes), flags) };
    if rc != ERROR_SUCCESS.0 as i32 {
        return Err(InfraError::VirtualDisplay {
            reason: format!("{context}：SetDisplayConfig 失败（Win32 错误码 {rc}）"),
        });
    }
    Ok(())
}

/// 尝试在内存态激活尚未附着桌面的指定 GDI 设备路径。
#[cfg(windows)]
fn attach_path_in_memory_ccd(device_name: &str) -> Result<(), InfraError> {
    let (mut paths, modes) = query_ccd_buffers(QDC_ALL_PATHS)?;
    let mut found = false;
    for path in &mut paths {
        if let Some(gdi) = source_gdi_name(path)
            && gdi.eq_ignore_ascii_case(device_name)
        {
            path.flags |= PATH_ACTIVE_BIT;
            found = true;
            break;
        }
    }
    if !found {
        return Ok(());
    }
    apply_ccd_in_memory(&paths, &modes, "内存态激活虚拟显示输出路径")
}

/// 将目标虚拟屏提升为 `(0, 0)` 主屏；若 `exclusive_superscreen == true`，同步在内存态旁路其余物理扩展路径。
#[cfg(windows)]
fn promote_virtual_to_primary_ccd(
    virtual_device: &str,
    virtual_width: u32,
    snapshot: &DisplayTopologySnapshot,
    exclusive_superscreen: bool,
) -> Result<(), InfraError> {
    use crate::platform::virtual_display::compute_primary_switch_shifts;

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let shifts = compute_primary_switch_shifts(snapshot, virtual_device, virtual_width);

    for path in &mut paths {
        let Some(gdi) = source_gdi_name(path) else {
            continue;
        };
        if gdi.eq_ignore_ascii_case(virtual_device) {
            path.flags |= PATH_ACTIVE_BIT;
            set_source_mode_position(&mut modes, path, 0, 0);
        } else if exclusive_superscreen {
            let is_physical = snapshot
                .entries
                .iter()
                .find(|e| e.device_name.eq_ignore_ascii_case(&gdi))
                .is_none_or(|e| !is_virtual_topology_entry(e));
            if is_physical {
                path.flags &= !PATH_ACTIVE_BIT;
            }
        } else if let Some((_, sx, sy)) = shifts
            .iter()
            .find(|(dev, _, _)| dev.eq_ignore_ascii_case(&gdi))
        {
            set_source_mode_position(&mut modes, path, *sx, *sy);
        }
    }

    apply_ccd_in_memory(&paths, &modes, "切换虚拟主屏/超级屏独占拓扑")
}

/// 查询单条 CCD 路径源端对应的 GDI 设备名（如 `\\.\DISPLAY1`）。
#[cfg(windows)]
fn source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `src_name.header` 已填写精确类型与结构体字节数。
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) };
    if rc != ERROR_SUCCESS.0 as i32 {
        return None;
    }
    Some(utf16_null_terminated(&src_name.viewGdiDeviceName))
}

/// 修改 CCD `modes` 表中对应源路径的桌面坐标 `(x, y)`。
#[cfg(windows)]
fn set_source_mode_position(
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
    path: &DISPLAYCONFIG_PATH_INFO,
    x: i32,
    y: i32,
) {
    // SAFETY: `modeInfoIdx` 在 `QDC_ONLY_ACTIVE_PATHS` / 有效源路径下指向 `modes` 数组下标。
    let idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
    if let Some(mode) = modes.get_mut(idx)
        && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
    {
        mode.Anonymous.sourceMode.position = POINTL { x, y };
    } else {
        for mode in modes.iter_mut() {
            if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && mode.adapterId == path.sourceInfo.adapterId
                && mode.id == path.sourceInfo.id
            {
                mode.Anonymous.sourceMode.position = POINTL { x, y };
                break;
            }
        }
    }
}

/// 非 Windows 平台对激活显式返回不支持错误，绝不假成功。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _adapter: &DisplayAdapterInfo,
    _snapshot: &DisplayTopologySnapshot,
    _width: u32,
    _height: u32,
    _refresh_hz: u16,
    _mount_mode: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "当前操作系统不支持 Windows CCD/IddCx 虚拟显示器激活".to_owned(),
    })
}

/// 非 Windows 平台分离虚拟显示器幂等返回成功。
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
