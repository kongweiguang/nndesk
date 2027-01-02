//! Windows GDI 持久化 DIBSection 表面、桌面 DC 守卫、显示拓扑枚举与单遍 Alpha 拷贝辅助子模块。
//!
//! 拆离自 `win_gdi.rs` 以保持采集状态机精简高内聚，所有公开与 `pub(crate)` 条目由父模块原样重导出。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, ptr};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DEVMODEW,
            DIB_RGB_COLORS, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DeleteDC, DeleteObject,
            ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayDevicesW,
            EnumDisplaySettingsExW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
            MonitorFromRect, ReleaseDC, SelectObject,
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN},
        },
    },
    core::PCWSTR,
};

use crate::capture::{
    evaluate_output_virtual_and_fallback_label, normalize_display_scale_percent,
    win_dxgi_enum::{enumerate_canonical_windows_displays_with_fallback, utf16_null_terminated},
};

/// 持久化 32bpp 顶向下 DIBSection 表面：在分辨率未变时零重复分配 GDI 句柄，退出时 RAII 精确释放。
pub(super) struct PersistentDibSurface {
    pub(super) mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    pub(super) bits_ptr: *mut u8,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl PersistentDibSurface {
    /// 创建匹配给定偶数宽高（至少 2×2）的兼容内存 DC 与 32bpp 顶向下 DIBSection。
    pub(super) fn create(screen_dc: HDC, width: u32, height: u32) -> Result<Self, AppError> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        // SAFETY: 使用已验证有效的 `screen_dc` 创建兼容内存 DC 与顶向下 32bpp DIBSection，失败路径严格成对清理。
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                return Err(AppError::Media(
                    "GDI CreateCompatibleDC 创建内存上下文失败".to_owned(),
                ));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_raw: *mut c_void = ptr::null_mut();
            let dib = match CreateDIBSection(
                Some(screen_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_raw,
                None,
                0,
            ) {
                Ok(h) if !h.is_invalid() && !bits_raw.is_null() => h,
                Ok(h) => {
                    if !h.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(h.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(
                        "GDI CreateDIBSection 返回空位图".to_owned(),
                    ));
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(AppError::Media(format!("GDI CreateDIBSection 失败：{err}")));
                }
            };
            let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
            Ok(Self {
                mem_dc,
                dib,
                old_obj,
                bits_ptr: bits_raw.cast::<u8>(),
                width,
                height,
            })
        }
    }

    /// 返回当前 DIBSection 像素缓冲区总字节数（`width * height * 4`）。
    pub(super) fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

impl Drop for PersistentDibSurface {
    fn drop(&mut self) {
        // SAFETY: 按 GDI 句柄依赖逆序先恢复旧位图对象，再销毁 DIB 与内存 DC。
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// 屏幕 DC RAII 释放守卫，保证任意分支退出均调用 `ReleaseDC(None, dc)`。
pub(super) struct ScreenDcGuard(pub(super) HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `GetDC(None)` 获取的桌面设备上下文。
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

/// 通过 `MonitorFromRect` + `GetDpiForMonitor` 读取给定显示器矩形的实际有效 DPI 缩放百分比。
fn query_gdi_rect_scale_percent(x: i32, y: i32, width: u32, height: u32) -> u16 {
    let rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width as i32),
        bottom: y.saturating_add(height as i32),
    };
    // SAFETY: 只读查询覆盖指定桌面矩形的监视器句柄与有效 DPI。
    unsafe {
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        if monitor.0.is_null() {
            return 100;
        }
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            let raw = ((u64::from(dpi_x) * 100 + 48) / 96) as u32;
            normalize_display_scale_percent(raw)
        } else {
            100
        }
    }
}

/// 按 GDI 设备名（如 `\\.\DISPLAY1`）轻量查询该显示器当前实时 `(x, y, width, height)`，失败返回 `None`。
pub(super) fn query_gdi_device_geometry(device_name: &str) -> Option<(i32, i32, u32, u32)> {
    if !device_name.starts_with(r"\\.\") {
        return None;
    }
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide` 以 NUL 结尾且 `mode.dmSize` 已初始化。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !ok || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `EnumDisplaySettingsExW` 成功后 `Anonymous2.dmPosition` 为有效坐标字段。
    let (x, y) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmPosition.x,
            mode.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    Some((x, y, mode.dmPelsWidth, mode.dmPelsHeight))
}

/// 真实 GDI 显示设备原始记录（排除镜像驱动与零尺寸设备，严禁混入 `GetSystemMetrics` 合成兜底项）。
#[derive(Clone, Debug)]
pub(crate) struct RawGdiDisplayEntry {
    pub device_name: String,
    pub model_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub scale_percent: u16,
}

impl RawGdiDisplayEntry {
    /// 转换为领域层规范拓扑归并所需的纯 GDI 候选记录。
    pub(crate) fn to_candidate(&self) -> nndesk_domain::WindowsGdiDisplayCandidate {
        nndesk_domain::WindowsGdiDisplayCandidate {
            device_name: self.device_name.clone(),
            attached_to_desktop: true,
            mirroring_driver: false,
            has_positive_mode: self.width > 0 && self.height > 0,
            is_virtual: self.is_virtual,
        }
    }

    /// 结合全局唯一分配的 `display_id` 与可选 CCD EDID 友好型号构建 `DisplayInfo`。
    pub(crate) fn to_display_info(
        &self,
        display_id: u16,
        ccd_model_name: Option<String>,
    ) -> DisplayInfo {
        DisplayInfo {
            id: display_id,
            name: self.device_name.clone(),
            model_name: ccd_model_name.or_else(|| self.model_name.clone()),
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            x: self.x,
            y: self.y,
            is_primary: self.is_primary,
            is_virtual: self.is_virtual,
            scale_percent: self.scale_percent,
            dpi_scale_percent: self.scale_percent,
        }
    }
}

/// 枚举单个 GDI 显示输出下的子监视器记录（最多 16 槽位），用于活跃虚拟屏分类与型号兜底。
fn collect_gdi_monitor_records(device_name_wide: &[u16]) -> Vec<nndesk_domain::GdiMonitorRecord> {
    const MAX_GDI_MONITORS_PER_OUTPUT: u32 = 16;
    let mut monitors = Vec::new();
    for mon_idx in 0..MAX_GDI_MONITORS_PER_OUTPUT {
        let mut monitor_dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device_name_wide` 来自 `DISPLAY_DEVICEW::DeviceName`（以 NUL 结尾的 UTF-16 缓冲区）。
        let has_monitor = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(device_name_wide.as_ptr()),
                mon_idx,
                &mut monitor_dev,
                0,
            )
            .as_bool()
        };
        if !has_monitor {
            break;
        }
        monitors.push(nndesk_domain::GdiMonitorRecord {
            device_string: utf16_null_terminated(&monitor_dev.DeviceString),
            device_id: utf16_null_terminated(&monitor_dev.DeviceID),
            state_flags: monitor_dev.StateFlags.0,
        });
    }
    monitors
}

/// 枚举本机真实有效的 GDI 桌面显示设备（上限 128，与 `nndesk-infrastructure` 严格对齐）。
///
/// 准入约束：必须同时满足 `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`、非 `DISPLAY_DEVICE_MIRRORING_DRIVER`、
/// `DeviceName` 非空且 `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 宽高均大于 0；
/// 本函数永不混入 `GetSystemMetrics` 合成兜底记录，确保规范拓扑归并可信。
pub(crate) fn collect_real_gdi_display_entries() -> Vec<RawGdiDisplayEntry> {
    const MAX_GDI_DEVICES: u32 = 128;
    let mut entries = Vec::new();

    for dev_idx in 0..MAX_GDI_DEVICES {
        let mut dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dev.cb` 已按结构体大小精确初始化，只读枚举系统显示设备。
        let ok = unsafe { EnumDisplayDevicesW(None, dev_idx, &mut dev, 0).as_bool() };
        if !ok {
            break;
        }
        let flags = dev.StateFlags.0;
        if (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) == 0
            || (flags & DISPLAY_DEVICE_MIRRORING_DRIVER.0) != 0
        {
            continue;
        }
        let name = utf16_null_terminated(&dev.DeviceName);
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `dev.DeviceName` 以 NUL 结尾，`mode.dmSize` 已初始化。
        let has_mode = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(dev.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !has_mode || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
            continue;
        }
        let device_string = utf16_null_terminated(&dev.DeviceString);
        let device_id = utf16_null_terminated(&dev.DeviceID);
        let monitors = collect_gdi_monitor_records(&dev.DeviceName);
        let (is_virtual, model_name) = evaluate_output_virtual_and_fallback_label(
            &device_string,
            Some((&device_string, &device_id)),
            &monitors,
        );
        let is_primary = (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0;
        let refresh_hz =
            if mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
                mode.dmDisplayFrequency as u16
            } else {
                60
            };
        // SAFETY: `DEVMODEW` 匿名联合体在 `EnumDisplaySettingsExW` 成功后 `Anonymous2.dmPosition` 有效。
        let (x, y) = unsafe {
            (
                mode.Anonymous1.Anonymous2.dmPosition.x,
                mode.Anonymous1.Anonymous2.dmPosition.y,
            )
        };
        let scale_percent = query_gdi_rect_scale_percent(x, y, mode.dmPelsWidth, mode.dmPelsHeight);
        entries.push(RawGdiDisplayEntry {
            device_name: trimmed_name.to_owned(),
            model_name,
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_hz,
            x,
            y,
            is_primary,
            is_virtual,
            scale_percent,
        });
    }
    entries
}

/// 仅当真实 DXGI+GDI 归并拓扑为空时，在极端受限会话下用主屏 `GetSystemMetrics` 构造合成兜底描述符。
pub(crate) fn synthetic_primary_gdi_fallback() -> Option<DisplayInfo> {
    // SAFETY: 只读查询主显示器像素宽高。
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if w <= 0 || h <= 0 {
        return None;
    }
    let scale_percent = query_gdi_rect_scale_percent(0, 0, w as u32, h as u32);
    Some(DisplayInfo {
        id: 0,
        name: "显示屏 1".to_owned(),
        model_name: None,
        width: w as u32,
        height: h as u32,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent,
        dpi_scale_percent: scale_percent,
    })
}

/// 仅枚举真实附着桌面、非镜像驱动、正像素尺寸的 GDI 显示器（不含 `GetSystemMetrics` 合成兜底项）。
pub fn enumerate_real_gdi_displays() -> Vec<DisplayInfo> {
    collect_real_gdi_display_entries()
        .into_iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            u16::try_from(idx)
                .ok()
                .map(|id| entry.to_display_info(id, None))
        })
        .collect()
}

/// 通过纯 Win32 GDI 枚举当前所有可用显示器；仅在无任何真实活跃设备时追加 `GetSystemMetrics` 合成主屏兜底。
pub fn enumerate_gdi_displays() -> Vec<DisplayInfo> {
    let real = enumerate_real_gdi_displays();
    if !real.is_empty() {
        return real;
    }
    synthetic_primary_gdi_fallback().into_iter().collect()
}

/// 通过规范 DXGI+GDI 归并拓扑（仅空拓扑时回退合成主屏）获取当前可用显示器列表。
pub(super) fn resolve_available_displays() -> Vec<DisplayInfo> {
    enumerate_canonical_windows_displays_with_fallback()
}

/// 单遍将 32bpp BGRA 源缓冲拷贝至目标缓冲并将每像素 Alpha 通道统一置为 `0xFF`，消除二次全帧内存遍历。
pub(super) fn copy_bgra_opaque_single_pass(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len());
    let (src_px, _) = src[..len].as_chunks::<4>();
    let (dst_px, _) = dst[..len].as_chunks_mut::<4>();
    for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
        *d = [s[0], s[1], s[2], 0xFF];
    }
}
