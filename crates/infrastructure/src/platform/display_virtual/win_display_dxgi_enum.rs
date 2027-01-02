//! Windows DXGI+GDI 规范双遍活跃显示输出枚举与虚拟显示器判定子模块。
//!
//! 设计约束：与 `nndesk-media::capture::win_dxgi_enum` 共用领域层 `resolve_windows_display_topology`
//! 及完全一致的 GDI 准入规则（上限 128、附着桌面、非镜像驱动、正像素尺寸 `DEVMODEW`、过滤非活跃子监视器），
//! 确保 `display_id` 与抓屏端/输入端严格 1:1 对齐。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{collections::HashMap, mem::size_of};

use nndesk_domain::{
    GdiMonitorRecord, WindowsDxgiOutputCandidate, WindowsGdiDisplayCandidate,
    classify_virtual_driver, resolve_windows_display_topology, select_active_gdi_monitor,
};
use tracing::warn;
use windows::{
    Win32::Graphics::{
        Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
            IDXGIFactory1, IDXGIOutput,
        },
        Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW},
    },
    core::PCWSTR,
};

use crate::{
    error::InfraError,
    platform::{
        virtual_display::DisplayAdapterInfo,
        virtual_display_win::{
            enumerate_host_display_adapters, read_current_display_mode, to_wide_null,
            utf16_null_terminated,
        },
    },
};

/// 扫描指定显示设备名下 `0..16` 子监视器条目，并按 `DISPLAY_DEVICE_ACTIVE` 筛选真实活跃监视器判定虚拟屏。
fn inspect_active_monitor_is_virtual(device_name_wide: &[u16]) -> bool {
    let mut monitors = Vec::new();
    for mon_idx in 0..16u32 {
        let mut monitor_dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device_name_wide` 为以 NUL 结尾的固定宽字符数组或 `to_wide_null` 缓冲。
        let ok = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(device_name_wide.as_ptr()),
                mon_idx,
                &mut monitor_dev,
                0,
            )
            .as_bool()
        };
        if !ok {
            break;
        }
        monitors.push(GdiMonitorRecord {
            device_string: utf16_null_terminated(&monitor_dev.DeviceString),
            device_id: utf16_null_terminated(&monitor_dev.DeviceID),
            state_flags: monitor_dev.StateFlags.0,
        });
    }
    select_active_gdi_monitor(&monitors)
        .is_some_and(|mon| classify_virtual_driver(&mon.device_string, &mon.device_id).is_some())
}

/// 综合对照 DXGI 适配器描述、GDI 适配器表与 `0..16` 活跃子监视器条目，精确判断输出是否属于虚拟显示器。
fn inspect_dxgi_output_is_virtual(
    device_key: &str,
    device_name_wide: &[u16],
    adapter_desc: &str,
    gdi_adapters: &HashMap<String, DisplayAdapterInfo>,
) -> bool {
    if classify_virtual_driver(adapter_desc, "").is_some() {
        return true;
    }
    if let Some(meta) = gdi_adapters.get(device_key)
        && (meta.detected_virtual_driver.is_some()
            || classify_virtual_driver(&meta.device_string, &meta.device_id).is_some())
    {
        return true;
    }
    inspect_active_monitor_is_virtual(device_name_wide)
}

/// 按与 `nndesk-media` 完全一致的 GDI 准入规则收集真实活跃 GDI 候选（附着桌面、非镜像、正尺寸 `DEVMODEW`）。
pub(crate) fn collect_valid_gdi_display_candidates() -> Vec<WindowsGdiDisplayCandidate> {
    let Ok(adapters) = enumerate_host_display_adapters() else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for item in adapters {
        let trimmed = item.device_name.trim();
        if !item.active || item.mirroring_driver || trimmed.is_empty() {
            continue;
        }
        let has_positive_mode =
            read_current_display_mode(trimmed).is_some_and(|(_, _, w, h, _, _)| w > 0 && h > 0);
        if !has_positive_mode {
            continue;
        }
        let wide = to_wide_null(trimmed);
        let is_virtual = item.detected_virtual_driver.is_some()
            || classify_virtual_driver(&item.device_string, &item.device_id).is_some()
            || inspect_active_monitor_is_virtual(&wide);
        candidates.push(WindowsGdiDisplayCandidate {
            device_name: trimmed.to_owned(),
            attached_to_desktop: true,
            mirroring_driver: false,
            has_positive_mode: true,
            is_virtual,
        });
    }
    candidates
}

/// 只读枚举全部已附着桌面的原始 DXGI 输出候选（不做筛选或编号）。
fn collect_dxgi_output_candidates(
    gdi_adapters: &HashMap<String, DisplayAdapterInfo>,
) -> Result<Vec<WindowsDxgiOutputCandidate>, InfraError> {
    let mut raw_outputs = Vec::new();
    // SAFETY: 只读枚举 DXGI 适配器与已附着桌面的输出设备元数据。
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
            let is_software_adapter = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            let adapter_desc = utf16_null_terminated(&adesc.Description);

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
                    let device_name = utf16_null_terminated(&odesc.DeviceName);
                    let key = device_name.trim().to_ascii_lowercase();
                    let is_virtual_output = inspect_dxgi_output_is_virtual(
                        &key,
                        &odesc.DeviceName,
                        &adapter_desc,
                        gdi_adapters,
                    );
                    raw_outputs.push(WindowsDxgiOutputCandidate {
                        device_name,
                        vendor_id: adesc.VendorId,
                        device_id: adesc.DeviceId,
                        adapter_flags: adesc.Flags,
                        adapter_desc: adapter_desc.clone(),
                        is_software_adapter,
                        is_virtual_output,
                    });
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
    }
    Ok(raw_outputs)
}

/// 按与 `nndesk-media` 完全一致的规范归并规则返回活跃显示输出 `(DeviceName, is_virtual)` 列表。
///
/// 设计约束：即便 DXGI 枚举失败，只要存在有效附着、非镜像、正尺寸的 GDI 显示设备，
/// 仍按相同规则返回 `GdiOnly` 规范序列，彻底消除抓屏端与分辨率/DPI 控制端 `display_id` 漂移。
pub(crate) fn enumerate_dxgi_active_devices() -> Result<Vec<(String, bool)>, InfraError> {
    let gdi_adapters: HashMap<String, DisplayAdapterInfo> = enumerate_host_display_adapters()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| !item.device_name.trim().is_empty())
        .map(|item| (item.device_name.trim().to_ascii_lowercase(), item))
        .collect();
    let gdi_candidates = collect_valid_gdi_display_candidates();
    let (dxgi_candidates, dxgi_error) = match collect_dxgi_output_candidates(&gdi_adapters) {
        Ok(list) => (list, None),
        Err(err) => {
            warn!(error = %err, "DXGI 显示输出枚举失败，保留真实 GDI 显示器参与规范拓扑归并");
            (Vec::new(), Some(err))
        }
    };

    let resolved = resolve_windows_display_topology(&dxgi_candidates, &gdi_candidates);
    if resolved.is_empty() {
        return Err(dxgi_error.unwrap_or_else(|| InfraError::SystemControl {
            action: "display_mode_switch",
            reason: "DXGI/GDI 未枚举到任何附着桌面的有效显示输出".to_owned(),
        }));
    }
    Ok(resolved
        .into_iter()
        .map(|item| (item.device_name, item.is_virtual))
        .collect())
}
