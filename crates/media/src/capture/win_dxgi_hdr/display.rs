//! Windows DXGI HDR / WCG 显示输出查询辅助子模块：
//! 负责按 GDI `DeviceName` 枚举最新 `IDXGIOutput6` 色彩空间及通过 Win32 CCD
//! （`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`）读取 `DISPLAYCONFIG_SDR_WHITE_LEVEL`。
//!
//! 拆离自 `win_dxgi_hdr.rs` 以保持单文件 `<500` 行高内聚，并对空 `DeviceName` 显式设防，
//! 避免 `output.GetDesc()` 瞬态失败产出全零数组时发生空串误匹配。
//!
//! @author kongweiguang

use std::mem::size_of;

use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            IDXGIOutput6,
        },
    },
    core::Interface,
};

use crate::capture::hdr_policy::{is_hdr10_dxgi_color_space, wide_device_name_eq};

/// 通过 `IDXGIOutput6::GetDesc1()` 判定输出当前是否处于 HDR10（`G2084_NONE_P2020`）色彩空间。
pub(super) fn output_is_hdr(output6: &IDXGIOutput6) -> Option<bool> {
    // SAFETY: 只读查询 DXGI 1.6 输出描述符。
    let desc = unsafe { output6.GetDesc1().ok()? };
    Some(is_hdr10_dxgi_color_space(desc.ColorSpace.0))
}

/// 创建全新 `IDXGIFactory1` 并按非空 GDI `DeviceName` 重新枚举对应 `IDXGIOutput6`（避开陈旧工厂快照）。
pub(super) fn enumerate_output6(device_name: &[u16; 32]) -> Option<(IDXGIFactory1, IDXGIOutput6)> {
    if !wide_device_name_eq(device_name, device_name) {
        return None;
    }
    // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            adapter_index += 1;

            let mut output_index = 0u32;
            loop {
                let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                    Ok(o) => o,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                output_index += 1;

                if let Ok(desc) = output.GetDesc()
                    && wide_device_name_eq(&desc.DeviceName, device_name)
                {
                    let output6 = output.cast::<IDXGIOutput6>().ok()?;
                    return Some((factory, output6));
                }
            }
        }
    }
    None
}

/// 通过 Win32 CCD（`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`）读取指定非空 GDI 设备的
/// `DISPLAYCONFIG_SDR_WHITE_LEVEL`（`1000 == 80 nits`）；查询失败或为 `0` 时返回 `None`。
pub(super) fn query_sdr_white_level(device_name: &[u16; 32]) -> Option<u32> {
    if !wide_device_name_eq(device_name, device_name) {
        return None;
    }
    for attempt in 0..3 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: 标准 Win32 CCD 活跃路径缓冲区尺寸只读查询。
        let size_rc = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_rc != ERROR_SUCCESS || path_count == 0 {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: `paths` 与 `modes` 容量严格匹配 `path_count` / `mode_count`。
        let query_rc = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_rc == ERROR_INSUFFICIENT_BUFFER && attempt < 2 {
            continue;
        }
        if query_rc != ERROR_SUCCESS {
            return None;
        }

        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `source.header` 类型与尺寸均已精确初始化。
            let src_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == ERROR_SUCCESS.0 as i32;
            if !src_ok || !wide_device_name_eq(&source.viewGdiDeviceName, device_name) {
                continue;
            }

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            // SAFETY: `white.header` 类型与尺寸均已精确初始化，指向当前匹配路径的显示目标。
            let white_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == ERROR_SUCCESS.0 as i32;
            if white_ok && white.SDRWhiteLevel != 0 {
                return Some(white.SDRWhiteLevel);
            }
        }
        return None;
    }
    None
}
