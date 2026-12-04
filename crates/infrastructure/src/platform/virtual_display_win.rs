//! Windows GDI/DXGI 显示适配器枚举、物理拓扑快照采集与 `dwFlags = 0` 内存态临时分辨率切换实现。
//!
//! 根因治本约束：
//! - 彻底废除注册表持久化标志：所有 `ChangeDisplaySettingsExW` 分辨率与高刷（60/90/120/144Hz）切换
//!   强制使用 `CDS_TYPE(0)`（`dwFlags = 0` 纯内存临时态），杜绝非提权写注册表失败与崩溃后永久污染用户注册表；
//! - 能力探测同时覆盖已挂载虚拟屏与可握手 IddCx 驱动（MttVDD / Parsec VDD / Amyuni），消除点 `+` 前误报不可用。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::mem::size_of;
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::{
    Win32::Graphics::Gdi::{
        CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER,
        DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
        DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW, EnumDisplaySettingsExW,
    },
    core::PCWSTR,
};

#[cfg(windows)]
use crate::platform::virtual_display::{
    DisplayTopologyEntry, classify_virtual_driver, format_disp_change_error,
    rank_usable_virtual_adapters, select_best_display_mode,
};
use crate::{
    error::InfraError,
    platform::virtual_display::{
        DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologySnapshot,
    },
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

/// 探测单个 Windows 虚拟显示适配器当前是否已挂载桌面或已暴露有效显示模式。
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

/// 只读探测当前 Windows 宿主机是否具备可握手激活的 IddCx 虚拟屏驱动或已就绪虚拟显示输出。
#[cfg(windows)]
pub(crate) fn has_usable_windows_virtual_display() -> bool {
    if has_connectable_idd_interface() {
        return true;
    }
    enumerate_host_display_adapters()
        .map(|adapters| {
            !rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable).is_empty()
        })
        .unwrap_or(false)
}

/// 只读检查系统是否存在 MttVDD 管道/配置目录、Parsec VDD 接口或 Amyuni `usbmmidd_v2` 在线接口。
#[cfg(windows)]
fn has_connectable_idd_interface() -> bool {
    use std::path::Path;

    use windows::core::GUID;

    use crate::platform::{
        win_idd_driver::{AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128},
        win_idd_mtt::{MTT_VDD_DEFAULT_XML_PATH, MTT_VDD_PIPE_PATH},
    };

    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Get_Device_Interface_List_SizeW(
            len: *mut u32,
            interface_class_guid: *const GUID,
            device_id: *const u16,
            flags: u32,
        ) -> u32;
    }

    if Path::new(MTT_VDD_PIPE_PATH).exists() || Path::new(MTT_VDD_DEFAULT_XML_PATH).exists() {
        return true;
    }
    for raw_guid in [PARSEC_VDD_ADAPTER_GUID_U128, AMYUNI_USBMMIDD_GUID_U128] {
        let guid = GUID::from_u128(raw_guid);
        let mut len = 0u32;
        // SAFETY: 只读查询 PnP 在线设备接口列表字符长度。
        let rc =
            unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &guid, std::ptr::null(), 0) };
        if rc == 0 && len > 1 {
            return true;
        }
    }
    false
}

/// 在已附着桌面的虚拟或物理显示器上使用强制 `dwFlags = 0`（内存临时态）切换分辨率与刷新率（支持 60/90/120/144Hz）。
///
/// 设计铁律：严禁传入注册表持久化标志，保证临时远控分辨率仅驻留内存，绝不污染 Windows 注册表。
#[cfg(windows)]
pub(crate) fn apply_in_memory_display_mode(
    device_name: &str,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    let supported = enumerate_supported_modes(device_name)?;
    let chosen = select_best_display_mode(&supported, width, height, refresh_hz).unwrap_or(
        DisplayModeCandidate {
            width,
            height,
            refresh_hz: refresh_hz.max(60),
            bits_per_pel: 32,
        },
    );

    let wide_name = to_wide_null(device_name);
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

    // SAFETY: 强制 `CDS_TYPE(0)`（`dwFlags = 0`），仅修改当前会话内存态分辨率与刷新率，零注册表写入。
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
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "内存态切换虚拟显示器 {device_name} 至 {}x{}@{}Hz 失败：{}",
                chosen.width,
                chosen.height,
                chosen.refresh_hz,
                format_disp_change_error(rc.0)
            ),
        });
    }
    Ok(())
}

/// 在 IddCx 驱动完成管道/IOCTL 插屏握手后，有界等待 Windows PnP 将新虚拟屏挂载到桌面并返回该适配器。
#[cfg(windows)]
pub(crate) fn wait_for_plugged_virtual_adapter(
    previously_claimed: &[String],
    timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Threading::{CreateEventW, WaitForSingleObject},
    };

    let deadline = Instant::now() + timeout;
    // SAFETY: 创建未命名手动重置内核事件用于有界内核等待，等待结束后立即关闭句柄。
    let wait_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() };
    let res = loop {
        let adapters = enumerate_host_display_adapters()?;
        let usable = rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable);
        if let Some((_, found)) = usable.into_iter().find(|(_, item)| {
            !previously_claimed
                .iter()
                .any(|claimed| claimed.eq_ignore_ascii_case(&item.device_name))
        }) {
            break Ok(found);
        }
        if Instant::now() >= deadline {
            break Err(InfraError::VirtualDisplay {
                reason: "IddCx 驱动已受理插屏指令，但在超时窗口内 Windows 未枚举出可用虚拟显示输出（若使用旧版 usbmmidd_v2 运行于 Windows 11 24H2+，建议改装 WHQL 签名 MttVDD 驱动）".to_owned(),
            });
        }
        if let Some(ev) = wait_event {
            // SAFETY: 内核事件永不触发，最多等待 40ms 让出时间片供 PnP 完成 `IddCxMonitorArrival`。
            let _ = unsafe { WaitForSingleObject(ev, 40) };
        }
    };
    if let Some(ev) = wait_event
        && !ev.is_invalid()
    {
        // SAFETY: 配对关闭临时内核等待事件句柄。
        let _ = unsafe { CloseHandle(HANDLE(ev.0)) };
    }
    res
}

/// 非 Windows 平台不支持等待 IddCx PnP 插屏。
#[cfg(not(windows))]
pub(crate) fn wait_for_plugged_virtual_adapter(
    _previously_claimed: &[String],
    _timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "当前操作系统不支持 Windows IddCx 虚拟显示器挂载".to_owned(),
    })
}

/// 读取单个显示设备的当前运行模式（位置、分辨率、刷新率与色深）。
#[cfg(windows)]
pub(crate) fn read_current_display_mode(
    device_name: &str,
) -> Option<(i32, i32, u32, u32, u16, u32)> {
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
pub(crate) fn utf16_null_terminated(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
