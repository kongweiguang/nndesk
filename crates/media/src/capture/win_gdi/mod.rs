//! Windows 原生 GDI (`BitBlt` + 持久化 `CreateDIBSection`) 屏幕采集降级后端与多屏枚举器：
//! 当宿主机处于 RDP 会话、虚拟机、基础显示驱动或双显卡跨 LUID 导致 DXGI Desktop Duplication
//! 不可用（`0x887A0004`）时，透明接管桌面采集，确保远控稳定低延迟出画。
//!
//! 设计原因与约束：
//! - **持久化 DIBSection 零重复分配**：同尺寸复用内存 DC 与 32bpp 顶向下 DIBSection，消除每帧 GDI 对象抖动；
//! - **零碰撞向量化静屏去重**：通过持久化 `last_raw_frame` 直接执行 SIMD 加速 `memcmp` 精确比对，
//!   既消除串行哈希开销又 100% 检出 1px 细微变化，静止时返回 `CaptureOutcome::Unchanged` 复用保活节能；
//! - **单遍 Alpha 归一化复制**：画面变化时单遍按 32-bit 像素置 `alpha = 0xFF` 写入池化帧缓冲，避免二次全帧扫描；
//! - **动态分辨率热感知**：定期轻量刷新当前显示器的真实坐标与宽高，远端改分辨率时自动重建表面并无缝联动编码器；
//! - **不加 `CAPTUREBLT`**：避免 Windows 经典 GDI `CAPTUREBLT` 导致本机硬件鼠标闪烁（DWM 桌面已合成常规窗口）。
//!
//! @author kongweiguang

mod display;

use std::{
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use tracing::debug;
use windows::Win32::Graphics::Gdi::{BitBlt, GetDC, HDC, SRCCOPY};

pub use self::display::{enumerate_gdi_displays, enumerate_real_gdi_displays};
pub(crate) use self::display::{
    collect_real_gdi_display_entries, synthetic_primary_gdi_fallback,
};
use self::display::{
    PersistentDibSurface, ScreenDcGuard, copy_bgra_opaque_single_pass, query_gdi_device_geometry,
    resolve_available_displays,
};
use crate::{
    capture::{
        win_desktop_wake::sync_current_thread_to_input_desktop,
        win_dxgi_enum::{enumerate_real_windows_displays, now_unix_micros},
    },
    frame_pool::FrameBufferPool,
};

/// 静止帧无变化时的最小休眠让出间隔，避免 GDI 轮询空转占用 CPU。
const GDI_UNCHANGED_POLL_MIN_SLEEP: Duration = Duration::from_millis(8);
/// 静止帧轮询最大等待上限，确保指令与光标变化及时响应。
const GDI_UNCHANGED_POLL_MAX_SLEEP: Duration = Duration::from_millis(16);
/// 周期性校验目标显示器分辨率与坐标变化的时间间隔（微秒级只读查询，兼顾实时性与零开销）。
const GDI_GEOMETRY_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Windows 原生 GDI (`BitBlt`) 降级屏幕采集器。
pub struct WinGdiScreenCapturer {
    pool: FrameBufferPool,
    selected_display: DisplayInfo,
    surface: Option<PersistentDibSurface>,
    last_raw_frame: Vec<u8>,
    last_geometry_check_at: Instant,
    /// 当前绑定设备名在最近一次拓扑刷新中缺失；置位期间跳过 `BitBlt` 并返回 `AccessLost`，绝不回落按 ID 绑他屏。
    selected_device_missing: bool,
    /// 当前是否由 `display_id = None` 且真实拓扑为空的极端受限会话合成主屏兜底。
    is_synthetic_primary: bool,
}

// SAFETY: `WinGdiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，不在多线程间共享 GDI 句柄。
unsafe impl Send for WinGdiScreenCapturer {}

/// 在真实显示器集合中解析 GDI 采集目标：显式 `Some(id)` 严禁回落合成主屏，
/// 仅 `None` 默认主屏请求允许在真实集合为空时调用 `synthetic_primary`。
pub fn select_gdi_display_for_request(
    real_displays: Vec<DisplayInfo>,
    display_id: Option<u16>,
    synthetic_primary: impl FnOnce() -> Option<DisplayInfo>,
) -> Result<DisplayInfo, AppError> {
    match display_id {
        Some(id) => real_displays
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{id}"))),
        None => {
            let candidates = if real_displays.is_empty() {
                synthetic_primary().into_iter().collect()
            } else {
                real_displays
            };
            candidates
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| candidates.first())
                .cloned()
                .ok_or_else(|| AppError::Media("未检测到任何可用的 Windows 显示器".to_owned()))
        }
    }
}

/// 按显式 `(display_id, device_name)` 在真实显示器集合中解析唯一目标：
/// 空/空白设备名或设备名缺失时严格返回 `AppError::NotFound`，严禁退化为按数字 ID 或合成主屏抓取。
pub fn select_gdi_display_for_device(
    real_displays: Vec<DisplayInfo>,
    display_id: u16,
    device_name: &str,
) -> Result<DisplayInfo, AppError> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return Err(AppError::NotFound(format!(
            "GDI 显示器 #{display_id} 缺少有效设备名"
        )));
    }
    real_displays
        .iter()
        .find(|d| d.id == display_id && d.name.eq_ignore_ascii_case(trimmed))
        .or_else(|| {
            real_displays
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(trimmed))
        })
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("未找到 GDI 显示器 #{display_id} ({trimmed})")))
}

/// 仅按大小写不敏感、去空白后的 Windows `DeviceName` 解析 GDI 采集目标的实时几何与可选重编号 ID。
///
/// 约束：
/// - **严禁**按数字 ID 回落匹配，防止原显示器 B 失联后误采复用该 ID 的显示器 C；
/// - `selected_name` 为空或空白时返回 `None`；
/// - `queried` 存在时优先采用其几何，并附带真实拓扑中同设备名的 `id`（允许合法重编号）。
pub fn resolve_selected_gdi_geometry(
    selected_name: &str,
    queried: Option<(i32, i32, u32, u32)>,
    real_displays: &[DisplayInfo],
) -> Option<(Option<u16>, i32, i32, u32, u32)> {
    let selected_trimmed = selected_name.trim();
    if selected_trimmed.is_empty() {
        return None;
    }
    let matched = real_displays
        .iter()
        .find(|d| d.name.trim().eq_ignore_ascii_case(selected_trimmed));
    match queried {
        Some((x, y, width, height)) => Some((matched.map(|d| d.id), x, y, width, height)),
        None => matched.map(|d| (Some(d.id), d.x, d.y, d.width, d.height)),
    }
}

/// 解析 GDI 周期性几何刷新目标：合成主屏继续通过 `GetSystemMetrics` 刷新尺寸而不受真实拓扑为空影响，
/// 真实显示器与显式切屏则严格委托 `resolve_selected_gdi_geometry` 执行按设备名强匹配。
pub fn resolve_gdi_refresh_geometry(
    selected_name: &str,
    is_synthetic_primary: bool,
    queried: Option<(i32, i32, u32, u32)>,
    real_displays: &[DisplayInfo],
    synthetic_primary: impl FnOnce() -> Option<DisplayInfo>,
) -> Option<(Option<u16>, i32, i32, u32, u32)> {
    if is_synthetic_primary {
        return synthetic_primary().map(|d| (Some(d.id), d.x, d.y, d.width, d.height));
    }
    resolve_selected_gdi_geometry(selected_name, queried, real_displays)
}

impl WinGdiScreenCapturer {
    /// 创建并绑定指定显示器（`None` 表示主显示器）的 GDI 降级屏幕采集器。
    ///
    /// 约束：显式 `Some(id)` 严格只在 `enumerate_real_windows_displays()` 真实拓扑中解析，
    /// 绝不借用 `GetSystemMetrics` 合成主屏兜底；合成主屏仅保留给 `None`。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        let real_displays = enumerate_real_windows_displays().unwrap_or_default();
        let is_synthetic_primary = display_id.is_none() && real_displays.is_empty();
        let selected_display = select_gdi_display_for_request(
            real_displays,
            display_id,
            synthetic_primary_gdi_fallback,
        )?;
        debug!(
            display_id = selected_display.id,
            width = selected_display.width,
            height = selected_display.height,
            is_synthetic_primary,
            "已初始化 Windows GDI 降级屏幕采集器"
        );
        Ok(Self {
            pool,
            selected_display,
            surface: None,
            last_raw_frame: Vec::new(),
            last_geometry_check_at: Instant::now(),
            selected_device_missing: false,
            is_synthetic_primary,
        })
    }

    /// 按显式 `(display_id, device_name)` 精确构造 GDI 采集器（供 `GdiOnly` 目标与切屏降级使用）。
    ///
    /// 约束：仅在 `enumerate_real_windows_displays()` 真实拓扑中接受大小写不敏感 `DeviceName` 精确匹配；
    /// 空设备名、设备缺失或重编号后槽位已被他屏占据时严格报错，绝不回落按数字 ID 或合成主屏。
    pub fn new_for_device(
        display_id: u16,
        device_name: &str,
        pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::NotFound(format!(
                "GDI 显示器 #{display_id} 缺少有效设备名"
            )));
        }
        let real_displays = enumerate_real_windows_displays().unwrap_or_default();
        let selected_display = select_gdi_display_for_device(real_displays, display_id, trimmed)?;
        debug!(
            display_id = selected_display.id,
            device_name = %selected_display.name,
            width = selected_display.width,
            height = selected_display.height,
            "已按精确设备名初始化 Windows GDI 屏幕采集器"
        );
        Ok(Self {
            pool,
            selected_display,
            surface: None,
            last_raw_frame: Vec::new(),
            last_geometry_check_at: Instant::now(),
            selected_device_missing: false,
            is_synthetic_primary: false,
        })
    }

    /// 返回当前 GDI 采集器实际绑定的显示器 ID，供 VRAM 降级回退同步初始显示状态。
    pub fn selected_display_id(&self) -> u16 {
        self.selected_display.id
    }

    /// 仅按设备名身份轻量刷新当前绑定显示器的实时坐标、分辨率与重编号 ID；
    /// 目标设备缺失时置位 `selected_device_missing` 并清理旧表面返回 `false`，绝不按数字 ID 回落他屏。
    fn refresh_selected_geometry_if_due(&mut self, force: bool) -> bool {
        if !force
            && !self.selected_device_missing
            && self.last_geometry_check_at.elapsed() < GDI_GEOMETRY_REFRESH_INTERVAL
        {
            return true;
        }
        self.last_geometry_check_at = Instant::now();
        let (queried, real_displays) = if self.is_synthetic_primary {
            (None, Vec::new())
        } else {
            (
                query_gdi_device_geometry(&self.selected_display.name),
                enumerate_real_windows_displays().unwrap_or_default(),
            )
        };
        let Some((maybe_id, x, y, width, height)) = resolve_gdi_refresh_geometry(
            &self.selected_display.name,
            self.is_synthetic_primary,
            queried,
            &real_displays,
            synthetic_primary_gdi_fallback,
        ) else {
            self.selected_device_missing = true;
            self.surface = None;
            self.last_raw_frame.clear();
            return false;
        };
        self.selected_device_missing = false;
        if let Some(new_id) = maybe_id
            && self.selected_display.id != new_id
        {
            debug!(
                device_name = %self.selected_display.name,
                old_id = self.selected_display.id,
                new_id,
                "GDI 采集器按设备名同步合法重编号后的显示器 ID"
            );
            self.selected_display.id = new_id;
        }
        if self.selected_display.x != x
            || self.selected_display.y != y
            || self.selected_display.width != width
            || self.selected_display.height != height
        {
            debug!(
                display_id = self.selected_display.id,
                old_w = self.selected_display.width,
                old_h = self.selected_display.height,
                new_w = width,
                new_h = height,
                "GDI 采集器感知到显示器几何变化，自动重建 DIBSection 表面"
            );
            self.selected_display.x = x;
            self.selected_display.y = y;
            self.selected_display.width = width;
            self.selected_display.height = height;
            self.surface = None;
            self.last_raw_frame.clear();
        }
        true
    }

    /// 确保已存在匹配目标尺寸的持久化 DIBSection，尺寸变化时安全重建。
    fn ensure_surface(
        &mut self,
        screen_dc: HDC,
        width: u32,
        height: u32,
    ) -> Result<&PersistentDibSurface, AppError> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let needs_rebuild = self
            .surface
            .as_ref()
            .is_none_or(|s| s.width != w || s.height != h);
        if needs_rebuild {
            self.surface = None;
            self.surface = Some(PersistentDibSurface::create(screen_dc, w, h)?);
            self.last_raw_frame.clear();
        }
        self.surface
            .as_ref()
            .ok_or_else(|| AppError::Media("GDI DIBSection 缓存未初始化".to_owned()))
    }
}

impl ScreenCapturer for WinGdiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(resolve_available_displays())
    }

    /// 仅在真实显示器集合中切换目标 ID，严禁借用 `GetSystemMetrics` 合成主屏兜底。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let real_displays = enumerate_real_windows_displays().unwrap_or_default();
        let next = select_gdi_display_for_request(
            real_displays,
            Some(display_id),
            synthetic_primary_gdi_fallback,
        )?;
        self.selected_display = next;
        self.surface = None;
        self.last_raw_frame.clear();
        self.last_geometry_check_at = Instant::now();
        self.selected_device_missing = false;
        self.is_synthetic_primary = false;
        Ok(())
    }

    /// 按 `(display_id, device_name)` 在真实显示器集合中精确切换，拒绝空设备名或他屏占槽重编号。
    fn select_display_for_device(
        &mut self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        let real_displays = enumerate_real_windows_displays().unwrap_or_default();
        let next = select_gdi_display_for_device(real_displays, display_id, device_name)?;
        self.selected_display = next;
        self.surface = None;
        self.last_raw_frame.clear();
        self.last_geometry_check_at = Instant::now();
        self.selected_device_missing = false;
        self.is_synthetic_primary = false;
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let _ = sync_current_thread_to_input_desktop();
        if !self.refresh_selected_geometry_if_due(false) {
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }

        // SAFETY: 只读获取整个虚拟桌面设备上下文，并由 `ScreenDcGuard` 确保释放。
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }
        let _dc_guard = ScreenDcGuard(screen_dc);

        let src_x = self.selected_display.x;
        let src_y = self.selected_display.y;
        let width = (self.selected_display.width & !1).max(2);
        let height = (self.selected_display.height & !1).max(2);
        let display_id = self.selected_display.id;

        let (mem_dc, bits_ptr, total_bytes, actual_w, actual_h) = {
            let surf = self.ensure_surface(screen_dc, width, height)?;
            (
                surf.mem_dc,
                surf.bits_ptr,
                surf.byte_len(),
                surf.width,
                surf.height,
            )
        };

        // SAFETY: `screen_dc` 与 `mem_dc` 均有效且 DIBSection 尺寸与拷入尺寸完全一致。
        let blt_ok = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                actual_w as i32,
                actual_h as i32,
                Some(screen_dc),
                src_x,
                src_y,
                SRCCOPY,
            )
            .is_ok()
        };
        if !blt_ok {
            let _ = self.refresh_selected_geometry_if_due(true);
            thread::sleep(Duration::from_millis(25));
            return Ok(CaptureOutcome::AccessLost);
        }

        // SAFETY: `bits_ptr` 指向 `total_bytes` 有效 32bpp 顶向下 DIB 像素，存活至 `self.surface` 释放。
        let src_slice = unsafe { std::slice::from_raw_parts(bits_ptr, total_bytes) };
        if self.last_raw_frame.len() == total_bytes && self.last_raw_frame.as_slice() == src_slice {
            let sleep_ms = u64::from(timeout_ms).clamp(
                GDI_UNCHANGED_POLL_MIN_SLEEP.as_millis() as u64,
                GDI_UNCHANGED_POLL_MAX_SLEEP.as_millis() as u64,
            );
            thread::sleep(Duration::from_millis(sleep_ms));
            return Ok(CaptureOutcome::Unchanged);
        }

        if self.last_raw_frame.len() != total_bytes {
            self.last_raw_frame.resize(total_bytes, 0);
        }
        self.last_raw_frame.copy_from_slice(src_slice);

        let mut pooled = self.pool.acquire_sized(total_bytes);
        copy_bgra_opaque_single_pass(src_slice, &mut pooled.as_vec_mut()[..total_bytes]);

        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id,
            width: actual_w,
            height: actual_h,
            stride: actual_w.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data: pooled.into_vec(),
            cursor: None,
        }))
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("GDI")
    }

    /// 返回当前 GDI 采集器绑定的真实 Windows `DeviceName`，供切屏确认校验目标身份。
    fn active_display_device_name(&self) -> Option<&str> {
        Some(self.selected_display.name.as_str())
    }

    /// 返回当前 GDI 采集器实际选中的显示器 ID，供回滚提交重编号后的真实 ID。
    fn selected_display_id(&self) -> Option<u16> {
        Some(self.selected_display.id)
    }

    /// GDI 不提供可靠的独立光标形状与热点，始终诚实报告 `Excluded`。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// 所有请求都收敛到 GDI 实际具备的 `Excluded`，不产生虚假的 Separate 能力。
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(CursorCaptureMode::Excluded)
    }
}
