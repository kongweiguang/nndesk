//! Windows DXGI 物理/虚拟显示器枚举与 GDI 刷新率、系统光标可见性只读查询辅助模块。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    mem::size_of,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use windows::{
    Win32::{
        Graphics::{
            Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            },
            Gdi::{
                DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                EnumDisplayDevicesW, EnumDisplaySettingsExW, HMONITOR,
            },
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{CURSOR_SHOWING, CURSORINFO, GetCursorInfo},
        },
    },
    core::PCWSTR,
};

pub use crate::capture::{
    compute_display_scale_percent, is_virtual_display_device_string,
    normalize_display_scale_percent,
};

/// 内部输出绑定条目，将对外稳定 `display_id` 映射到 DXGI 适配器与输出索引。
#[derive(Clone, Debug)]
pub(crate) struct OutputBinding {
    pub info: DisplayInfo,
    pub adapter_index: u32,
    pub output_index: u32,
}

/// 枚举当前 Windows 主机所有活跃 DXGI 显示器（优先跳过纯软件适配器）。
pub fn enumerate_dxgi_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_output_bindings()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// GDI 显示适配器元数据（以小写 `DeviceName` 建索引，供 DXGI 输出交叉核验虚拟屏标记）。
struct GdiAdapterMeta {
    device_string: String,
    device_id: String,
}

/// 当前活跃显示模式摘要（物理像素宽度与刷新率）。
struct CurrentDisplayMode {
    physical_width: u32,
    refresh_hz: u16,
}

/// 遍历 DXGI 适配器与输出，收集稳定编号后的显示器拓扑信息（含真实虚拟屏标记与 DPI 缩放比）。
///
/// 设计取舍：一次枚举 GDI `EnumDisplayDevicesW` 建立设备名索引并与 DXGI `DeviceName` 对照，
/// 同时结合 `GetDpiForMonitor` 与 `EnumDisplaySettingsExW` 物理/逻辑宽度比值计算缩放百分比，
/// 兼容 Per-Monitor DPI 感知与 DPI 虚拟化两种宿主进程模式。
pub(crate) fn collect_output_bindings() -> Result<Vec<OutputBinding>, AppError> {
    let gdi_adapters = collect_gdi_adapter_map();
    let mut results = Vec::new();
    let mut next_id = 0u16;

    // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    return Err(AppError::Media(format!("EnumAdapters1 失败：{err}")));
                }
            };
            let adesc = adapter
                .GetDesc1()
                .map_err(|err| AppError::Media(format!("IDXGIAdapter1::GetDesc1 失败：{err}")))?;
            let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            if !is_software {
                let mut output_index = 0u32;
                loop {
                    let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                        Ok(o) => o,
                        Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(err) => {
                            return Err(AppError::Media(format!("EnumOutputs 失败：{err}")));
                        }
                    };
                    if let Ok(odesc) = output.GetDesc()
                        && odesc.AttachedToDesktop.as_bool()
                    {
                        let rect = odesc.DesktopCoordinates;
                        let width = rect.right.saturating_sub(rect.left).max(0) as u32;
                        let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
                        let is_primary = rect.left == 0 && rect.top == 0;
                        let name = utf16_null_terminated(&odesc.DeviceName);
                        let current_mode = query_current_display_mode(&odesc.DeviceName);
                        let refresh_hz = current_mode.as_ref().map_or(60, |m| m.refresh_hz);
                        let physical_width = current_mode.as_ref().map_or(0, |m| m.physical_width);
                        let is_virtual =
                            detect_virtual_display(&name, &odesc.DeviceName, &gdi_adapters);
                        let scale_percent =
                            query_display_scale_percent(odesc.Monitor, physical_width, width);
                        results.push(OutputBinding {
                            info: DisplayInfo {
                                id: next_id,
                                name,
                                width,
                                height,
                                refresh_hz,
                                x: rect.left,
                                y: rect.top,
                                is_primary,
                                is_virtual,
                                scale_percent,
                            },
                            adapter_index,
                            output_index,
                        });
                        next_id = next_id.saturating_add(1);
                    }
                    output_index += 1;
                }
            }
            adapter_index += 1;
        }
    }

    Ok(results)
}

/// 枚举本机 GDI 显示适配器并构建小写 `DeviceName` -> 适配器描述/ID 映射表。
fn collect_gdi_adapter_map() -> HashMap<String, GdiAdapterMeta> {
    const MAX_ADAPTERS: u32 = 128;
    let mut map = HashMap::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并设置准确结构体大小 `cb`，`lpdevice` 为 `None` 表示按序号只读枚举适配器。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        if device_name.is_empty() {
            continue;
        }
        map.insert(
            device_name.to_ascii_lowercase(),
            GdiAdapterMeta {
                device_string: utf16_null_terminated(&device.DeviceString),
                device_id: utf16_null_terminated(&device.DeviceID),
            },
        );
    }
    map
}

/// 综合对照 GDI 适配器描述/设备 ID 及显示器级 `DeviceString` 判断该输出是否为虚拟显示器。
fn detect_virtual_display(
    device_name: &str,
    device_name_wide: &[u16],
    gdi_adapters: &HashMap<String, GdiAdapterMeta>,
) -> bool {
    if let Some(meta) = gdi_adapters.get(&device_name.to_ascii_lowercase())
        && (is_virtual_display_device_string(&meta.device_string)
            || is_virtual_display_device_string(&meta.device_id))
    {
        return true;
    }

    let mut monitor_dev = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `device_name_wide` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的 UTF-16 缓冲区）。
    let has_monitor = unsafe {
        EnumDisplayDevicesW(PCWSTR(device_name_wide.as_ptr()), 0, &mut monitor_dev, 0).as_bool()
    };
    if has_monitor {
        let monitor_string = utf16_null_terminated(&monitor_dev.DeviceString);
        let monitor_id = utf16_null_terminated(&monitor_dev.DeviceID);
        if is_virtual_display_device_string(&monitor_string)
            || is_virtual_display_device_string(&monitor_id)
        {
            return true;
        }
    }
    false
}

/// 查询指定 GDI 显示设备的当前物理像素宽度与刷新率（失败时返回 `None`）。
fn query_current_display_mode(device_name: &[u16]) -> Option<CurrentDisplayMode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的宽字符数组）。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !ok {
        return None;
    }
    let refresh_hz =
        if mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
            mode.dmDisplayFrequency as u16
        } else {
            60
        };
    Some(CurrentDisplayMode {
        physical_width: mode.dmPelsWidth,
        refresh_hz,
    })
}

/// 查询指定显示器的实际缩放百分比（`100..=300` 并吸附至标准档位）：
/// 优先使用 `GetDpiForMonitor(MDT_EFFECTIVE_DPI)`，并在 DPI 虚拟化进程下结合物理/逻辑宽度比值兜底。
fn query_display_scale_percent(monitor: HMONITOR, physical_width: u32, logical_width: u32) -> u16 {
    let dpi_scale = if !monitor.0.is_null() {
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        // SAFETY: `monitor` 来自当前活跃 `DXGI_OUTPUT_DESC::Monitor` 句柄，输出参数为本地可变引用。
        let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        if ok.is_ok() && dpi_x >= 96 {
            let raw = ((u64::from(dpi_x) * 100 + 48) / 96) as u32;
            Some(normalize_display_scale_percent(raw))
        } else {
            None
        }
    } else {
        None
    };

    let ratio_scale = compute_display_scale_percent(physical_width, logical_width);
    if let Some(scale) = dpi_scale
        && scale > 100
    {
        return scale;
    }
    if ratio_scale > 100 {
        return ratio_scale;
    }
    dpi_scale.unwrap_or(100)
}

/// 通过 Win32 `GetCursorInfo` 核验操作系统级光标是否处于显示状态。
pub(crate) fn query_os_cursor_visible() -> bool {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` 已按结构大小精确设置。
    unsafe { GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0) != 0 }
}

/// 将以 NUL 结尾的 UTF-16 固定缓冲转换为 Rust `String`。
fn utf16_null_terminated(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 返回当前 UNIX 微秒时间戳，用于端到端帧延迟测量。
pub(crate) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
