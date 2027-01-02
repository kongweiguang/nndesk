//! Windows 虚拟显示器内存态附着、临时分辨率切换与 PnP 到达等待实现。
//!
//! @author kongweiguang

use std::time::Duration;
#[cfg(windows)]
use std::{mem::size_of, time::Instant};

#[cfg(windows)]
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, POINTL},
        Graphics::Gdi::{
            CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW,
            DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
            DM_PELSWIDTH, DM_POSITION,
        },
        System::Threading::{CreateEventW, WaitForSingleObject},
    },
    core::PCWSTR,
};

#[cfg(windows)]
use super::{
    enumerate_host_display_adapters, enumerate_supported_modes, is_windows_virtual_adapter_usable,
    read_current_display_mode, to_wide_null,
};
#[cfg(windows)]
use crate::platform::virtual_display::{
    DisplayModeCandidate, format_disp_change_error, pick_plugged_virtual_adapter,
    select_best_display_mode,
};
use crate::{error::InfraError, platform::virtual_display::DisplayAdapterInfo};

/// 临时未命名手动重置内核等待事件的 RAII 守卫，确保任意早期 `?` 返回都配对释放 `HANDLE`。
#[cfg(windows)]
pub(crate) struct WaitEventGuard(Option<HANDLE>);

#[cfg(windows)]
impl WaitEventGuard {
    /// 创建用于有界等待的内核事件句柄；创建失败时优雅退化为 `std::thread::sleep`。
    pub(crate) fn new() -> Self {
        // SAFETY: 创建未命名手动重置且初始未置位的内核事件，句柄生命周期完全归本守卫所有。
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() }
            .filter(|ev| !ev.is_invalid());
        Self(handle)
    }

    /// 等待指定时长，让出时间片供 Windows PnP 或驱动模式表完成异步状态收敛。
    pub(crate) fn wait(&self, duration: Duration) {
        if let Some(ev) = self.0 {
            let ms = u32::try_from(duration.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: 事件句柄在 `Drop` 前始终有效且永不置位，仅作有界内核等待。
            let _ = unsafe { WaitForSingleObject(ev, ms) };
        } else {
            std::thread::sleep(duration);
        }
    }
}

#[cfg(windows)]
impl Drop for WaitEventGuard {
    /// 配对关闭持有的临时内核等待事件句柄，避免句柄泄漏。
    fn drop(&mut self) {
        if let Some(ev) = self.0.take()
            && !ev.is_invalid()
        {
            // SAFETY: 本守卫独占该句柄，仅在析构时关闭一次。
            let _ = unsafe { CloseHandle(ev) };
        }
    }
}

/// 在 500ms 有界窗口内等待目标显示设备暴露匹配分辨率并选取最佳候选显示模式。
///
/// 供 `apply_in_memory_display_mode` 与零注册表 CCD/GDI 分级附着共享，消除重复的模式表等待逻辑。
#[cfg(windows)]
pub(crate) fn resolve_best_in_memory_mode(
    device_name: &str,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<DisplayModeCandidate, InfraError> {
    let wait_event = WaitEventGuard::new();
    let mode_deadline = Instant::now() + Duration::from_millis(500);
    let mut supported = enumerate_supported_modes(device_name)?;
    while !supported
        .iter()
        .any(|m| m.width == width && m.height == height)
        && Instant::now() < mode_deadline
    {
        wait_event.wait(Duration::from_millis(50));
        supported = enumerate_supported_modes(device_name)?;
    }

    Ok(
        select_best_display_mode(&supported, width, height, refresh_hz).unwrap_or(
            DisplayModeCandidate {
                width,
                height,
                refresh_hz: refresh_hz.max(60),
                bits_per_pel: 32,
            },
        ),
    )
}

/// 判断目标 GDI 显示适配器当前是否已处于桌面活跃拓扑（含 `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`）。
#[cfg(windows)]
pub(crate) fn is_host_display_adapter_active(device_name: &str) -> Result<bool, InfraError> {
    Ok(enumerate_host_display_adapters()?
        .iter()
        .any(|adapter| adapter.active && adapter.device_name.eq_ignore_ascii_case(device_name)))
}

/// 使用带显式 `DM_POSITION` 的零注册表 GDI 调用（`CDS_TYPE(0)`）将未附着虚拟显示器定位附着至桌面。
///
/// 根因修复：当 CCD Tier 1/Tier 2 因多 IddCx 拓扑限制无法附着时，不带 `DM_POSITION` 的
/// `ChangeDisplaySettingsExW` 必报 `DISP_CHANGE_FAILED (-1)`；本函数显式携带计算好的桌面坐标并强制 `dwFlags = 0`。
#[cfg(windows)]
pub(crate) fn attach_in_memory_display_positioned(
    device_name: &str,
    position_x: i32,
    position_y: i32,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(), InfraError> {
    let chosen = resolve_best_in_memory_mode(device_name, width, height, refresh_hz)?;
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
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
            DM_POSITION.0
                | DM_PELSWIDTH.0
                | DM_PELSHEIGHT.0
                | DM_DISPLAYFREQUENCY.0
                | DM_BITSPERPEL.0,
        ),
        ..Default::default()
    };
    dm.Anonymous1.Anonymous2.dmPosition = POINTL {
        x: position_x,
        y: position_y,
    };

    // SAFETY: 强制 `CDS_TYPE(0)`（`dwFlags = 0`），仅在当前会话内存态附着桌面，严禁持久化写入注册表。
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
                "内存态定位附着虚拟显示器 {device_name} 至 ({position_x},{position_y}) {}x{}@{}Hz 失败：{}",
                chosen.width,
                chosen.height,
                chosen.refresh_hz,
                format_disp_change_error(rc.0)
            ),
        });
    }
    Ok(())
}

/// 在已附着桌面的虚拟或物理显示器上使用强制 `dwFlags = 0`（内存临时态）切换分辨率与刷新率（支持 60/90/120/144Hz），
/// 并回读 `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 返回 Windows 实际生效的 `(width, height)`。
///
/// 设计铁律：严禁传入注册表持久化标志，保证临时远控分辨率仅驻留内存，绝不污染 Windows 注册表；
/// MttVDD 的配置热重载已统一改为 PnP 启停事务并在调用前等待新适配器就绪，因此这里不再需要
/// 猜测驱动异步重载窗口的延时重试，仅做一次有界模式表等待后切换并回读校准。
#[cfg(windows)]
pub(crate) fn apply_in_memory_display_mode(
    device_name: &str,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<(u32, u32), InfraError> {
    let chosen = resolve_best_in_memory_mode(device_name, width, height, refresh_hz)?;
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

    let applied = read_current_display_mode(device_name)
        .filter(|&(_, _, w, h, _, _)| w > 0 && h > 0)
        .map(|(_, _, w, h, _, _)| (w, h))
        .unwrap_or((chosen.width, chosen.height));
    Ok(applied)
}

/// 在 IddCx 驱动完成管道/IOCTL 插屏握手后，有界等待 Windows PnP 将新虚拟屏挂载到桌面并返回该适配器。
///
/// 根因修复：接收刚完成插屏握手的协议标识 `preferred_selector`，优先匹配对应协议族的新适配器，
/// 避免多套虚拟屏驱动并存时把其他驱动的既有空闲适配器错配到本次插屏槽位。
#[cfg(windows)]
pub(crate) fn wait_for_plugged_virtual_adapter(
    previously_claimed: &[String],
    preferred_selector: Option<&str>,
    timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    let deadline = Instant::now() + timeout;
    // SAFETY: 创建未命名手动重置内核事件用于有界内核等待，等待结束后立即关闭句柄。
    let wait_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok() };
    let res = loop {
        let adapters = enumerate_host_display_adapters()?;
        if let Some(found) = pick_plugged_virtual_adapter(
            &adapters,
            is_windows_virtual_adapter_usable,
            previously_claimed,
            preferred_selector,
            false,
        ) {
            break Ok(found);
        }
        if Instant::now() >= deadline {
            if let Some(found) = pick_plugged_virtual_adapter(
                &adapters,
                is_windows_virtual_adapter_usable,
                previously_claimed,
                preferred_selector,
                true,
            ) {
                break Ok(found);
            }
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
    _preferred_selector: Option<&str>,
    _timeout: Duration,
) -> Result<DisplayAdapterInfo, InfraError> {
    Err(InfraError::VirtualDisplay {
        reason: "当前操作系统不支持 Windows IddCx 虚拟显示器挂载".to_owned(),
    })
}
