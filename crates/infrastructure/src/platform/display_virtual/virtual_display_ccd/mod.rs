//! Windows CCD 内存态显示拓扑编排（主屏切换、超级屏/防窥真熄屏旁路、单虚拟屏分离与三级保底物理基线还原）。
//! 零注册表写入（不含 `SDC_SAVE_TO_DATABASE`）；存在已关闭物理屏时一律走 `virtual_display_ccd_restore` 三级保底点亮。
//!
//! @author kongweiguang

#[cfg(windows)]
mod attach_ops;

#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
pub(crate) use attach_ops::source_gdi_name;
#[cfg(windows)]
use attach_ops::{attach_windows_virtual_adapter_in_memory, move_gdi_paths};
#[cfg(windows)]
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes,
        QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
};

#[cfg(windows)]
use crate::platform::{
    virtual_display::{
        TopologyRestoreOp, is_virtual_topology_entry, plan_topology_restore_preserving_virtuals,
    },
    virtual_display_ccd_restore::*,
    virtual_display_win::{
        apply_in_memory_display_mode, capture_host_topology_snapshot, read_current_display_mode,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::VirtualDisplayMountMode,
    },
};

/// 构造统一的 Windows CCD 虚拟显示器错误对象。
fn ccd_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 判断刚附着的虚拟屏当前活跃模式是否已满足目标几何与刷新率（允许 59/60Hz ±1Hz 取整误差及驱动默认 0/1）。
#[cfg(windows)]
fn active_mode_matches_target(
    cur_width: u32,
    cur_height: u32,
    cur_hz: u16,
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> bool {
    cur_width == target_width
        && cur_height == target_height
        && (cur_hz <= 1 || (i32::from(cur_hz) - i32::from(target_hz)).abs() <= 1)
}

/// 在已就绪的 Windows 虚拟显示器上应用内存态分辨率/高刷，并按挂载模式编排 CCD 拓扑。
///
/// 性能与诊断设计：刚附着的适配器若已处于目标模式（兼容 `59/60Hz` ±1Hz 取整误差），
/// 直接跳过重复的第二次 `apply_in_memory_display_mode`（省去 500ms–2s 切模与枚举耗时），
/// 并在失败时输出 `attach` / `mode_apply` / `promote` 各阶段耗时定位线上慢点。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mount_mode: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    let mut attach_ms = 0u128;
    let mut mode_apply_ms = 0u128;
    let mut promote_ms = 0u128;
    let just_attached = !adapter.active;
    if just_attached {
        let t0 = Instant::now();
        let res = attach_windows_virtual_adapter_in_memory(
            &adapter.device_name,
            snapshot,
            width,
            height,
            refresh_hz,
        );
        attach_ms = t0.elapsed().as_millis();
        if let Err(err) = res {
            tracing::warn!(
                device = %adapter.device_name,
                attach_ms,
                mode_apply_ms,
                promote_ms,
                error = %err,
                "Windows 虚拟屏激活失败（attach 阶段）"
            );
            return Err(err);
        }
    }

    let skipped_mode_apply = if just_attached {
        read_current_display_mode(&adapter.device_name).and_then(|(_, _, w, h, hz, _)| {
            active_mode_matches_target(w, h, hz, width, height, refresh_hz).then_some(w)
        })
    } else {
        None
    };

    let actual_width = if let Some(w) = skipped_mode_apply {
        w
    } else {
        let t1 = Instant::now();
        let res = apply_in_memory_display_mode(&adapter.device_name, width, height, refresh_hz);
        mode_apply_ms = t1.elapsed().as_millis();
        match res {
            Ok((w, _)) => w,
            Err(err) => {
                tracing::warn!(
                    device = %adapter.device_name,
                    attach_ms,
                    mode_apply_ms,
                    promote_ms,
                    error = %err,
                    "Windows 虚拟屏激活失败（mode_apply 阶段）"
                );
                return Err(err);
            }
        }
    };

    let promote_res = match mount_mode {
        VirtualDisplayMountMode::Extended => Ok(()),
        VirtualDisplayMountMode::HeadlessPrimary => {
            let t2 = Instant::now();
            let res = promote_virtual_to_primary_ccd(
                &adapter.device_name,
                actual_width,
                snapshot,
                false,
                &[],
            );
            promote_ms = t2.elapsed().as_millis();
            res
        }
        VirtualDisplayMountMode::SuperScreenExclusive => {
            let t2 = Instant::now();
            let res = promote_virtual_to_primary_ccd(
                &adapter.device_name,
                actual_width,
                snapshot,
                true,
                &[],
            );
            promote_ms = t2.elapsed().as_millis();
            res
        }
    };
    if let Err(err) = promote_res {
        tracing::warn!(
            device = %adapter.device_name,
            attach_ms,
            mode_apply_ms,
            promote_ms,
            error = %err,
            "Windows 虚拟屏激活失败（promote 阶段）"
        );
        return Err(err);
    }
    Ok(())
}

/// 专供 `MonitorPowerOff` 真断信号熄屏：将防窥虚拟屏置为 `(0, 0)` 主桌面，用 CCD 关断所有物理屏信号，同时保留用户自建扩展虚拟屏在线。
#[cfg(windows)]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    primary_virtual_device: &str,
    virtual_width: u32,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    let snapshot = capture_host_topology_snapshot()?;
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    promote_virtual_to_primary_ccd(
        primary_virtual_device,
        virtual_width,
        &snapshot,
        true,
        preserved_virtual_devices,
    )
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
        return Err(ccd_err(format!(
            "拒绝分离物理显示器 {}",
            target_entry.device_name
        )));
    }
    let has_other_active = live_snapshot
        .entries
        .iter()
        .any(|entry| entry.active && !entry.device_name.eq_ignore_ascii_case(device_name));
    if !has_other_active {
        return Err(InfraError::WouldBlackout {
            reason: format!("拒绝分离唯一活跃显示器 {device_name}"),
        });
    }

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let mut detached_any = false;
    for path in &mut paths {
        if let Some(gdi) = source_gdi_name(path)
            && gdi.eq_ignore_ascii_case(device_name)
        {
            deactivate_ccd_path_entry(path);
            detached_any = true;
        }
    }
    if !detached_any {
        return Ok(());
    }

    if target_entry.primary
        && let Some(promote_path) = paths.iter().find(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
    {
        set_source_mode_position(&mut modes, promote_path, 0, 0);
    }
    apply_ccd_with_active_only_fallback(&mut paths, &modes, "分离虚拟显示器路径")
}

/// 按之前保存的 `DisplayTopologySnapshot` 在内存态安全还原物理/虚拟显示拓扑与分辨率。
#[cfg(windows)]
pub(crate) fn restore_host_topology_snapshot(
    snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    restore_host_topology_with_ccd(snapshot, None, &[])
}

/// 结合会前原始 `CcdActiveTopologySnapshot` 执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的用户扩展虚拟屏。
#[cfg(windows)]
pub(crate) fn restore_host_topology_with_ccd(
    snapshot: &DisplayTopologySnapshot,
    ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    if snapshot.entries.is_empty() && ccd_snapshot.is_none() {
        return Ok(());
    }
    let live_snapshot = capture_host_topology_snapshot()?;
    let plan = plan_topology_restore_preserving_virtuals(
        snapshot,
        &live_snapshot,
        preserved_virtual_devices,
    );
    if plan.ops.is_empty() {
        return Ok(());
    }

    let mut need_relight_inactive_physical = false;
    let mut mode_targets = Vec::new();
    for op in &plan.ops {
        if let TopologyRestoreOp::RestoreActive { entry, .. } = op {
            if !live_snapshot
                .entries
                .iter()
                .any(|l| l.active && l.device_name.eq_ignore_ascii_case(&entry.device_name))
            {
                need_relight_inactive_physical = true;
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
    }

    if need_relight_inactive_physical || ccd_snapshot.is_some() {
        restore_windows_ccd_with_three_tier_fallback(ccd_snapshot, preserved_virtual_devices)?;
    } else {
        let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
        let mut touched = false;
        for op in &plan.ops {
            match op {
                TopologyRestoreOp::RestoreActive { entry, .. } => {
                    touched |= move_gdi_paths(
                        &paths,
                        &mut modes,
                        &entry.device_name,
                        entry.position_x,
                        entry.position_y,
                    );
                }
                TopologyRestoreOp::ShiftLivePhysical {
                    device_name,
                    position_x,
                    position_y,
                } => {
                    touched |=
                        move_gdi_paths(&paths, &mut modes, device_name, *position_x, *position_y);
                }
                TopologyRestoreOp::DetachVirtual { device_name } => {
                    for path in &mut paths {
                        if source_gdi_name(path)
                            .is_some_and(|g| g.eq_ignore_ascii_case(device_name))
                        {
                            deactivate_ccd_path_entry(path);
                            touched = true;
                        }
                    }
                }
            }
        }
        if touched {
            apply_ccd_with_active_only_fallback(&mut paths, &modes, "还原在线显示器布局")?;
        }
    }

    let mut mode_errors = Vec::new();
    for (dev_name, w, h, hz) in mode_targets {
        if let Err(err) = apply_in_memory_display_mode(&dev_name, w, h, hz) {
            mode_errors.push(format!("{dev_name}: {err}"));
        }
    }
    mode_errors
        .is_empty()
        .then_some(())
        .ok_or_else(|| ccd_err(format!("还原分辨率部分异常：{}", mode_errors.join("；"))))
}

/// 查询 Windows CCD 路径与模式表（内置 `ERROR_INSUFFICIENT_BUFFER` 重试）。
#[cfg(windows)]
pub(crate) fn query_ccd_buffers(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), InfraError> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if rc != ERROR_SUCCESS {
            return Err(ccd_err(format!(
                "GetDisplayConfigBufferSizes 失败（{}）",
                rc.0
            )));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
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
        return Err(ccd_err(format!("QueryDisplayConfig 失败（{}）", qrc.0)));
    }
    Err(ccd_err("QueryDisplayConfig 多次重试后缓冲区仍不足"))
}

/// 非 Windows 平台占位：拒绝调用 Windows CCD/IddCx 虚拟屏激活。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _: &DisplayAdapterInfo,
    _: &DisplayTopologySnapshot,
    _: u32,
    _: u32,
    _: u16,
    _: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    Err(ccd_err("非 Windows 不支持 CCD/IddCx 激活"))
}
/// 非 Windows 平台占位：拒绝调用 Windows CCD 物理屏信号关断。
#[cfg(not(windows))]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    _: &str,
    _: u32,
    _: &[String],
) -> Result<(), InfraError> {
    Err(ccd_err("非 Windows 不支持 CCD 熄屏"))
}
/// 非 Windows 平台空操作：虚拟屏分离在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn detach_windows_virtual_adapter(_: &str) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：拓扑快照恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_snapshot(
    _: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：三级保底拓扑恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_with_ccd(
    _: &DisplayTopologySnapshot,
    _: Option<&CcdActiveTopologySnapshot>,
    _: &[String],
) -> Result<(), InfraError> {
    Ok(())
}
