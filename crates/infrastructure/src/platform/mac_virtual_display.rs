//! macOS `CGVirtualDisplay` 动态反射 HiDPI 虚拟显示器规格规划与 `VirtualDisplayDriverBackend` 实现。
//!
//! 设计说明：
//! - 跨平台公开 `MacVirtualDisplaySpec::resolve` 与 `is_macos_placeholder_display`，确保在所有平台上均可对
//!   `>= 175%` / `> 3440x1800` 的 220 PPI HiDPI 单逻辑点模式锁定与序列号去重逻辑执行确定性单测；
//! - 运行时通过 `NSClassFromString` + `respondsToSelector:` 严格校验系统支持度，不支持时如实返回 `InfraError::Unsupported`。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::{collections::HashMap, ffi::CString, os::raw::c_void, sync::Mutex};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
#[cfg(target_os = "macos")]
use nndesk_domain::VirtualDisplayDriverKind;

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot,
            VirtualDisplayDriverBackend,
        },
        win_idd_driver::{PluggedIddSlot, VirtualDisplayMountMode},
    },
};

/// NNDesk macOS 虚拟显示器的私有非 PnP 厂商标识（`'NN'`），用于精确区分真实物理显示器。
pub const MAC_VIRTUAL_DISPLAY_VENDOR_ID: u32 = 0x4E4E;

/// macOS 在无任何物理显示器连接时由 WindowServer 挂载的默认无头占位屏 Vendor ID（`'unkn'`）。
pub const MAC_PLACEHOLDER_VENDOR_ID: u32 = 0x756E_6B6E;

/// macOS 无头占位屏 Model ID（`'virt'`）。
pub const MAC_PLACEHOLDER_MODEL_ID: u32 = 0x7669_7274;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_vd_is_supported() -> bool;
    fn nndesk_mac_real_physical_display_count(our_vendor_id: u32) -> u32;
    fn nndesk_mac_vd_create(
        utf8_name: *const std::os::raw::c_char,
        pixel_w: u32,
        pixel_h: u32,
        hidpi: bool,
        requested_hz: u32,
        vendor_id: u32,
        serial_num: u32,
        make_primary_if_headless: bool,
        exclusive_mirror: bool,
        out_display_id: *mut u32,
        out_actual_hz: *mut u32,
    ) -> *mut c_void;
    fn nndesk_mac_vd_resize(
        raw_handle: *mut c_void,
        pixel_w: u32,
        pixel_h: u32,
        hidpi: bool,
        requested_hz: u32,
        out_actual_hz: *mut u32,
    ) -> bool;
    fn nndesk_mac_vd_destroy(raw_handle: *mut c_void);
}

/// 判定给定 CoreGraphics 显示器的 `(vendor_id, model_id)` 是否属于 macOS 无显示器时的系统占位屏。
pub const fn is_macos_placeholder_display(vendor_id: u32, model_id: u32) -> bool {
    vendor_id == MAC_PLACEHOLDER_VENDOR_ID && model_id == MAC_PLACEHOLDER_MODEL_ID
}

/// 经动态 HiDPI 与偶数像素归一化后的 macOS `CGVirtualDisplay` 创建规格。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacVirtualDisplaySpec {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub hidpi: bool,
    pub refresh_hz: u16,
}

impl MacVirtualDisplaySpec {
    /// 根据控制端屏幕 `(width, height, scale_percent)`、请求流尺寸与目标帧率计算最优 macOS 虚拟屏规格。
    ///
    /// 关键 HiDPI 规则：
    /// - 当控制端缩放 `>= 175%`（且半尺寸 `>= 960x540`）或超高清分辨率（`w > 3440 || h > 1800` 且 `h / 2 >= 600`）时，
    ///   自动开启 `hidpi = true`（220 PPI，单逻辑点模式为 `pixel / 2`），确保 Retina 文字锐利且不因 macOS 1x 限制丢模式。
    pub fn resolve(
        viewer_screen: Option<(u32, u32, u16)>,
        requested_stream: (u32, u32),
        target_fps: u16,
    ) -> Self {
        let (mut w, mut h, mut scale) = match viewer_screen {
            Some((sw, sh, sc)) if sw > 0 && sh > 0 => (sw, sh, sc.max(100)),
            _ if requested_stream.0 >= 640 && requested_stream.1 >= 480 => {
                (requested_stream.0, requested_stream.1, 100)
            }
            _ => (1920, 1080, 100),
        };
        if requested_stream.0 >= 640
            && requested_stream.1 >= 480
            && (w > requested_stream.0 || h > requested_stream.1)
        {
            let k = (f64::from(requested_stream.0) / f64::from(w))
                .min(f64::from(requested_stream.1) / f64::from(h))
                .min(1.0);
            w = (f64::from(w) * k).round() as u32;
            h = (f64::from(h) * k).round() as u32;
            scale = ((f64::from(scale) * k).round() as u16).max(100);
        }
        let fit = (7680.0 / f64::from(w.max(1)))
            .min(4320.0 / f64::from(h.max(1)))
            .min(1.0);
        w = ((f64::from(w) * fit) as u32).clamp(640, 7680) & !1;
        h = ((f64::from(h) * fit) as u32).clamp(480, 4320) & !1;

        let hidpi = (scale >= 175 && w / 2 >= 960 && h / 2 >= 540)
            || ((w > 3440 || h > 1800) && h / 2 >= 600);
        let refresh_hz = if target_fps > 120 {
            144
        } else if target_fps > 60 {
            120
        } else {
            60
        };
        Self {
            pixel_width: w,
            pixel_height: h,
            hidpi,
            refresh_hz,
        }
    }

    /// 返回锁定写入 `CGVirtualDisplayMode` 的逻辑点宽度。
    pub const fn logical_width(self) -> u32 {
        if self.hidpi {
            self.pixel_width / 2
        } else {
            self.pixel_width
        }
    }

    /// 返回锁定写入 `CGVirtualDisplayMode` 的逻辑点高度。
    pub const fn logical_height(self) -> u32 {
        if self.hidpi {
            self.pixel_height / 2
        } else {
            self.pixel_height
        }
    }

    /// 返回虚拟面板等效像素密度（HiDPI 为 220 PPI，标准 1x 为 110 PPI）。
    pub const fn panel_ppi(self) -> f64 {
        if self.hidpi { 220.0 } else { 110.0 }
    }

    /// 生成绑定分辨率、HiDPI 与刷新率档位的确定性序列号，防止 WindowServer 将旧分辨率偏好错配到新规格。
    pub const fn deterministic_serial(self) -> u32 {
        let hz_bits: u32 = if self.refresh_hz > 120 {
            2
        } else if self.refresh_hz > 60 {
            1
        } else {
            0
        };
        let hidpi_bit: u32 = if self.hidpi { 1 << 31 } else { 0 };
        hidpi_bit
            | (hz_bits << 29)
            | ((self.pixel_width & 0x7FFF) << 14)
            | (self.pixel_height & 0x3FFF)
    }
}

/// 探测当前宿主运行时是否真实支持 macOS `CGVirtualDisplay`。
pub fn is_mac_virtual_display_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: 纯 Objective-C 类与选择器只读反射探测，无全局状态修改。
        unsafe { nndesk_mac_vd_is_supported() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
struct OwnedCgVirtualDisplayPtr(*mut c_void);

#[cfg(target_os = "macos")]
// SAFETY: `CGVirtualDisplay` 实例内部绑定串行 GCD 队列且仅在互斥锁保护下创建和销毁。
unsafe impl Send for OwnedCgVirtualDisplayPtr {}

#[cfg(target_os = "macos")]
impl Drop for OwnedCgVirtualDisplayPtr {
    /// 释放 Objective-C `CGVirtualDisplay` 强引用，触发 WindowServer 即时拔除虚拟屏幕。
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 归还 `__bridge_retained` 引用以卸载虚拟屏。
            unsafe { nndesk_mac_vd_destroy(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

/// 基于 macOS `CGVirtualDisplay` 动态反射的虚拟显示器驱动后端。
#[derive(Default)]
pub struct MacVirtualDisplayBackend {
    #[cfg(target_os = "macos")]
    active_displays: Mutex<HashMap<u16, (u32, MacVirtualDisplaySpec, OwnedCgVirtualDisplayPtr)>>,
    #[cfg(target_os = "macos")]
    viewer_scale_hint_pct: Mutex<u16>,
}

impl MacVirtualDisplayBackend {
    /// 构造默认 macOS 虚拟显示器后端。
    pub fn new() -> Self {
        Self::default()
    }

    /// 更新当前远控客户端屏幕缩放比例提示（例如 `200` 表示 200% Retina），供下次建屏决策 HiDPI。
    pub fn set_viewer_scale_hint_percent(&self, scale_percent: u16) {
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.viewer_scale_hint_pct.lock() {
            *guard = scale_percent.max(100);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = scale_percent;
    }
}

impl VirtualDisplayDriverBackend for MacVirtualDisplayBackend {
    /// 枚举当前 macOS 在线真实物理屏幕（过滤无头占位屏）与本进程托管的 `CGVirtualDisplay`。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        #[cfg(target_os = "macos")]
        {
            let real_count =
                unsafe { nndesk_mac_real_physical_display_count(MAC_VIRTUAL_DISPLAY_VENDOR_ID) };
            let mut out = Vec::new();
            for idx in 0..real_count {
                out.push(DisplayAdapterInfo {
                    device_name: format!("cgdisplay:physical:{idx}"),
                    device_string: "macOS Physical Display".to_owned(),
                    device_id: format!("APPLE\\PHYSICAL\\{idx}"),
                    active: true,
                    primary: idx == 0,
                    mirroring_driver: false,
                    detected_virtual_driver: None,
                });
            }
            if let Ok(guard) = self.active_displays.lock() {
                for (&handle_id, &(cg_id, _, _)) in guard.iter() {
                    out.push(DisplayAdapterInfo {
                        device_name: format!("cgdisplay:virtual:{cg_id}"),
                        device_string: "NNDesk Virtual Display".to_owned(),
                        device_id: format!("APPLE\\NNDESK_IDD\\{handle_id}"),
                        active: true,
                        primary: real_count == 0,
                        mirroring_driver: false,
                        detected_virtual_driver: Some(VirtualDisplayDriverKind::NndeskIdd),
                    });
                }
            }
            Ok(out)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }

    /// 采集当前 macOS 在线物理与虚拟显示器的拓扑快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let adapters = self.enumerate_adapters()?;
        Ok(DisplayTopologySnapshot {
            entries: adapters
                .into_iter()
                .map(|a| DisplayTopologyEntry {
                    device_name: a.device_name,
                    device_string: a.device_string,
                    device_id: a.device_id,
                    active: a.active,
                    primary: a.primary,
                    position_x: 0,
                    position_y: 0,
                    width: if a.active { 1920 } else { 0 },
                    height: if a.active { 1080 } else { 0 },
                    refresh_hz: if a.active { 60 } else { 0 },
                    bits_per_pel: if a.active { 32 } else { 0 },
                    detected_virtual_driver: a.detected_virtual_driver,
                })
                .collect(),
        })
    }

    /// 按请求规格反射创建 macOS `CGVirtualDisplay` 虚拟屏幕。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mode = if spec.make_primary {
            VirtualDisplayMountMode::HeadlessPrimary
        } else {
            VirtualDisplayMountMode::Extended
        };
        let (handle, _) = self.create_virtual_display_in_slot(spec.slot, spec, mode, &[])?;
        Ok(handle)
    }

    /// 在指定槽位按动态 HiDPI 规格反射创建 macOS `CGVirtualDisplay` 并在无头时提升为主屏。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (slot, spec, mode);
            Err(InfraError::Unsupported {
                feature: "mac_virtual_display",
                reason: "当前非 macOS 平台，无法调用 CGVirtualDisplay 创建虚拟屏幕".to_owned(),
            })
        }
        #[cfg(target_os = "macos")]
        {
            if !is_mac_virtual_display_supported() {
                return Err(InfraError::Unsupported {
                    feature: "mac_virtual_display",
                    reason: "当前 macOS 系统运行时不支持 CGVirtualDisplay 动态反射接口".to_owned(),
                });
            }
            let scale_pct = self
                .viewer_scale_hint_pct
                .lock()
                .map(|g| (*g).max(100))
                .unwrap_or(100);
            let resolved = MacVirtualDisplaySpec::resolve(
                Some((spec.width, spec.height, scale_pct)),
                (spec.width, spec.height),
                spec.refresh_hz,
            );
            let c_name = CString::new(format!("nnDesk 虚拟屏幕 #{}", slot + 1))
                .unwrap_or_else(|_| CString::new("nnDesk Virtual Display").expect("valid cstr"));
            let mut cg_display_id = 0u32;
            let mut actual_hz = 0u32;
            let make_primary = mode != VirtualDisplayMountMode::Extended;
            let exclusive_mirror = mode == VirtualDisplayMountMode::SuperScreenExclusive;
            // SAFETY: 参数经边界校验且 `c_name` 以 NUL 结尾，返回指针由 `OwnedCgVirtualDisplayPtr` 托管释放。
            let raw_ptr = unsafe {
                nndesk_mac_vd_create(
                    c_name.as_ptr(),
                    resolved.pixel_width,
                    resolved.pixel_height,
                    resolved.hidpi,
                    u32::from(resolved.refresh_hz),
                    MAC_VIRTUAL_DISPLAY_VENDOR_ID,
                    resolved.deterministic_serial(),
                    make_primary,
                    exclusive_mirror,
                    &mut cg_display_id,
                    &mut actual_hz,
                )
            };
            if raw_ptr.is_null() || cg_display_id == 0 {
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "macOS CGVirtualDisplay 创建失败（{}x{} @{}Hz, HiDPI={}）",
                        resolved.pixel_width,
                        resolved.pixel_height,
                        resolved.refresh_hz,
                        resolved.hidpi
                    ),
                });
            }
            let handle_id = u16::try_from(cg_display_id & 0xFFFF)
                .unwrap_or(1)
                .max(u16::from(slot).saturating_add(1));
            let mut guard =
                self.active_displays
                    .lock()
                    .map_err(|_| InfraError::VirtualDisplay {
                        reason: "macOS 虚拟屏状态锁已中毒".to_owned(),
                    })?;
            guard.insert(
                handle_id,
                (cg_display_id, resolved, OwnedCgVirtualDisplayPtr(raw_ptr)),
            );
            let handle = VirtualDisplayHandle::with_slot_mode(
                handle_id,
                slot,
                spec.mode,
                format!("slot={slot};device=cgdisplay:{cg_display_id}"),
            );
            Ok((handle, None))
        }
    }

    /// 从托管表中移除并释放对应的 `CGVirtualDisplay` 实例。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        #[cfg(target_os = "macos")]
        {
            let mut guard =
                self.active_displays
                    .lock()
                    .map_err(|_| InfraError::VirtualDisplay {
                        reason: "macOS 虚拟屏状态锁已中毒".to_owned(),
                    })?;
            let _removed = guard.remove(&handle.display_id);
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = handle;
            Ok(())
        }
    }

    /// macOS `CGVirtualDisplay` 原地切换分辨率与刷新率（调用 `applySettings:`，不销毁虚拟屏、不中断镜像）。
    fn resize_virtual_display_in_place(
        &self,
        handle: &VirtualDisplayHandle,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, InfraError> {
        #[cfg(target_os = "macos")]
        {
            let scale_pct = self
                .viewer_scale_hint_pct
                .lock()
                .map(|g| (*g).max(100))
                .unwrap_or(100);
            let resolved = MacVirtualDisplaySpec::resolve(
                Some((width, height, scale_pct)),
                (width, height),
                refresh_hz,
            );
            let mut guard =
                self.active_displays
                    .lock()
                    .map_err(|_| InfraError::VirtualDisplay {
                        reason: "macOS 虚拟屏状态锁已中毒".to_owned(),
                    })?;
            let Some((_, current_spec, owned_ptr)) = guard.get_mut(&handle.display_id) else {
                return Ok(None);
            };
            let mut actual_hz = 0u32;
            // SAFETY: `owned_ptr.0` 为本表持有的有效 `CGVirtualDisplay` 实例指针，仍在互斥锁保护下。
            let ok = unsafe {
                nndesk_mac_vd_resize(
                    owned_ptr.0,
                    resolved.pixel_width,
                    resolved.pixel_height,
                    resolved.hidpi,
                    u32::from(resolved.refresh_hz),
                    &mut actual_hz,
                )
            };
            if ok {
                *current_spec = resolved;
                Ok(Some(handle.clone()))
            } else {
                Ok(None)
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (handle, width, height, refresh_hz);
            Ok(None)
        }
    }
}
