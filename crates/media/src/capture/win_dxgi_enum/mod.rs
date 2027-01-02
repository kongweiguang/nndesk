//! Windows DXGI 物理/IddCx 虚拟显示器枚举与规范拓扑归并入口。
//!
//! @author kongweiguang

mod win32_query;

use std::collections::HashMap;

use nndesk_application::{AppError, ports::media::DisplayInfo};
use nndesk_domain::{
    WindowsDisplayCaptureSource, WindowsDxgiOutputCandidate, WindowsGdiDisplayCandidate,
    resolve_windows_display_topology,
};
use tracing::warn;
use windows::Win32::Graphics::{
    Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
        IDXGIFactory1, IDXGIOutput,
    },
    Gdi::HMONITOR,
};

pub(crate) use self::win32_query::{
    now_unix_micros, query_os_cursor_snapshot, utf16_null_terminated,
};
use self::win32_query::{
    GdiAdapterMeta, collect_ccd_monitor_model_map, collect_gdi_adapter_map,
    inspect_output_virtual_and_label, query_current_display_mode, query_display_scale_percent,
};

pub use crate::capture::{
    compute_display_scale_percent, is_microsoft_basic_render_adapter,
    is_virtual_display_device_string, normalize_display_scale_percent,
    normalize_monitor_model_name, resolve_dxgi_output_geometry, should_include_dxgi_adapter_output,
};

/// 内部输出绑定条目，将对外稳定 `display_id` 映射到 DXGI 适配器与输出索引。
#[derive(Clone, Debug)]
pub(crate) struct OutputBinding {
    pub info: DisplayInfo,
    pub adapter_index: u32,
    pub output_index: u32,
}

/// 规范化 Windows 显示拓扑条目：统一携带 `display_id`、采集源类别及可选 DXGI 绑定。
#[derive(Clone, Debug)]
pub(crate) struct CanonicalWindowsDisplayEntry {
    pub info: DisplayInfo,
    pub capture_source: WindowsDisplayCaptureSource,
    pub dxgi_binding: Option<OutputBinding>,
}

/// 原始 DXGI 已附着输出元数据（供领域层规范归并与最终 `DisplayInfo` 构建消费）。
struct RawDxgiOutputEntry {
    candidate: WindowsDxgiOutputCandidate,
    adapter_index: u32,
    output_index: u32,
    dxgi_rect: (i32, i32, u32, u32),
    monitor: HMONITOR,
    device_name_wide: [u16; 32],
    fallback_model_name: Option<String>,
}


/// 枚举当前 Windows 主机拥有真实 DXGI 绑定的活跃显示器（编号已与规范合并拓扑严格对齐）。
pub fn enumerate_dxgi_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_output_bindings()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// 枚举真实 DXGI+GDI 归并后的规范 Windows 显示器拓扑（绝不含 `GetSystemMetrics` 合成兜底项）。
///
/// 供 `WinSendInputInjector::checked_pointer` 与 `CaptureFactory` 共享，确保输入核验识别 `GdiOnly` 显示器。
pub(crate) fn enumerate_real_windows_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_canonical_windows_displays()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// 按规范 Windows 显示拓扑中的 `display_id` 解析真实设备名（如 `\\.\DISPLAY1`）。
///
/// 供切屏命令在调用 `select_display` 之前锁存目标物理身份，防止枚举滞后或重编号导致 GDI 回退串屏。
pub(crate) fn resolve_canonical_device_name_for_id(display_id: u16) -> Option<String> {
    enumerate_real_windows_displays()
        .ok()?
        .into_iter()
        .find(|d| d.id == display_id)
        .map(|d| d.name)
        .filter(|name| !name.trim().is_empty())
}

/// 枚举规范 Windows 显示器拓扑；仅当真实 DXGI+GDI 归并结果完全为空时追加 `GetSystemMetrics` 合成主屏兜底。
pub(crate) fn enumerate_canonical_windows_displays_with_fallback() -> Vec<DisplayInfo> {
    match enumerate_real_windows_displays() {
        Ok(displays) if !displays.is_empty() => displays,
        _ => crate::capture::win_gdi::synthetic_primary_gdi_fallback()
            .into_iter()
            .collect(),
    }
}

/// 只读收集全部已附着桌面的原始 DXGI 输出条目，不做编号或过滤，交由领域层统一归并。
fn collect_raw_dxgi_outputs(
    gdi_adapters: &HashMap<String, GdiAdapterMeta>,
) -> Result<Vec<RawDxgiOutputEntry>, AppError> {
    let mut raw_outputs = Vec::new();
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
            let is_software_adapter = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            let adapter_desc = utf16_null_terminated(&adesc.Description);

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
                    let name = utf16_null_terminated(&odesc.DeviceName);
                    let (is_virtual_output, fallback_model_name) = inspect_output_virtual_and_label(
                        &name,
                        &odesc.DeviceName,
                        &adapter_desc,
                        gdi_adapters,
                    );
                    let rect = odesc.DesktopCoordinates;
                    let dxgi_w = rect.right.saturating_sub(rect.left).max(0) as u32;
                    let dxgi_h = rect.bottom.saturating_sub(rect.top).max(0) as u32;
                    raw_outputs.push(RawDxgiOutputEntry {
                        candidate: WindowsDxgiOutputCandidate {
                            device_name: name,
                            vendor_id: adesc.VendorId,
                            device_id: adesc.DeviceId,
                            adapter_flags: adesc.Flags,
                            adapter_desc: adapter_desc.clone(),
                            is_software_adapter,
                            is_virtual_output,
                        },
                        adapter_index,
                        output_index,
                        dxgi_rect: (rect.left, rect.top, dxgi_w, dxgi_h),
                        monitor: odesc.Monitor,
                        device_name_wide: odesc.DeviceName,
                        fallback_model_name,
                    });
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
    }
    Ok(raw_outputs)
}

/// 收集真实 DXGI+GDI 归并后的规范 Windows 显示器条目列表（每项携带规范 `display_id` 与可选 DXGI 绑定）。
///
/// 设计原因：
/// 1. 统一委托 `nndesk_domain::resolve_windows_display_topology`，确保与 `nndesk-infrastructure` 分配完全一致的 ID；
/// 2. 若 DXGI 枚举失败但存在真实活跃 GDI 设备，仍返回这些 `GdiOnly` 显示器而非整表置空；
/// 3. 永不混入 `GetSystemMetrics` 合成兜底记录。
pub(crate) fn collect_canonical_windows_displays()
-> Result<Vec<CanonicalWindowsDisplayEntry>, AppError> {
    let gdi_entries = crate::capture::win_gdi::collect_real_gdi_display_entries();
    let gdi_candidates: Vec<WindowsGdiDisplayCandidate> = gdi_entries
        .iter()
        .map(|entry| entry.to_candidate())
        .collect();
    let gdi_adapters = collect_gdi_adapter_map();
    let (raw_dxgi, dxgi_error) = match collect_raw_dxgi_outputs(&gdi_adapters) {
        Ok(list) => (list, None),
        Err(err) => {
            warn!(error = %err, "DXGI 输出枚举失败，保留真实 GDI 显示器参与规范拓扑归并");
            (Vec::new(), Some(err))
        }
    };
    let dxgi_candidates: Vec<WindowsDxgiOutputCandidate> = raw_dxgi
        .iter()
        .map(|entry| entry.candidate.clone())
        .collect();
    let resolved = resolve_windows_display_topology(&dxgi_candidates, &gdi_candidates);
    if resolved.is_empty()
        && let Some(err) = dxgi_error
    {
        return Err(err);
    }

    let ccd_models = collect_ccd_monitor_model_map();
    let mut entries = Vec::with_capacity(resolved.len());
    for item in resolved {
        let key = item.device_name.to_ascii_lowercase();
        let ccd_model = ccd_models.get(&key).cloned();
        match item.capture_source {
            WindowsDisplayCaptureSource::Dxgi => {
                let Some(dxgi_idx) = item.dxgi_candidate_index else {
                    continue;
                };
                let raw = &raw_dxgi[dxgi_idx];
                let current_mode = query_current_display_mode(&raw.device_name_wide);
                let devmode_rect = current_mode
                    .as_ref()
                    .map(|m| (m.pos_x, m.pos_y, m.physical_width, m.physical_height));
                let (x, y, width, height) =
                    resolve_dxgi_output_geometry(raw.dxgi_rect, devmode_rect);
                let is_primary = x == 0 && y == 0;
                let refresh_hz = current_mode.as_ref().map_or(60, |m| m.refresh_hz);
                let physical_width = current_mode.as_ref().map_or(0, |m| m.physical_width);
                let scale_percent = query_display_scale_percent(raw.monitor, physical_width, width);
                let model_name = ccd_model.or_else(|| raw.fallback_model_name.clone());
                let info = DisplayInfo {
                    id: item.display_id,
                    name: item.device_name,
                    model_name,
                    width,
                    height,
                    refresh_hz,
                    x,
                    y,
                    is_primary,
                    is_virtual: item.is_virtual,
                    scale_percent,
                    dpi_scale_percent: scale_percent,
                };
                entries.push(CanonicalWindowsDisplayEntry {
                    dxgi_binding: Some(OutputBinding {
                        info: info.clone(),
                        adapter_index: raw.adapter_index,
                        output_index: raw.output_index,
                    }),
                    info,
                    capture_source: WindowsDisplayCaptureSource::Dxgi,
                });
            }
            WindowsDisplayCaptureSource::GdiOnly => {
                let Some(gdi_idx) = item.gdi_candidate_index else {
                    continue;
                };
                let info = gdi_entries[gdi_idx].to_display_info(item.display_id, ccd_model);
                entries.push(CanonicalWindowsDisplayEntry {
                    info,
                    capture_source: WindowsDisplayCaptureSource::GdiOnly,
                    dxgi_binding: None,
                });
            }
        }
    }
    Ok(entries)
}

/// 返回真实拥有 DXGI 输出绑定的条目列表，且每个条目的 `info.id` 均与规范合并拓扑 1:1 对齐。
pub(crate) fn collect_output_bindings() -> Result<Vec<OutputBinding>, AppError> {
    let canonical = collect_canonical_windows_displays()?;
    Ok(canonical
        .into_iter()
        .filter_map(|entry| entry.dxgi_binding)
        .collect())
}
