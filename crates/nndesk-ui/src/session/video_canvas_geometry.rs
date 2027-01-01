//! 远程桌面画布的 DPI 感知 1:1 几何缩放、归一化坐标映射、高精度滚轮换算与 0ms 光标绘制边界纯函数。
//!
//! 拆离自 `session/video_canvas.rs` 以保持单文件 `< 500` 行高内聚，作为绘制、鼠标命中与硬件光标叠加的单一几何真值。
//!
//! @author kongweiguang

use gpui_kit::ScrollDelta;
use nndesk_application::{NormalizedCoord, ReliableInputEvent};

pub use crate::wheel::{WHEEL_MICRO_STEPS_PER_NOTCH, WHEEL_PIXELS_PER_NOTCH};

/// 画布缩放模式：自适应窗口等比缩放或 DPI 校正后的 1:1 物理像素尺寸。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScaleMode {
    #[default]
    Fit,
    NativeOneToOne,
}

/// 远程画布与远端分辨率的单一几何真值，绘制、鼠标命中与 0ms 光标叠加共享同一份快照。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportGeometry {
    container_width: f32,
    container_height: f32,
    remote_width: u32,
    remote_height: u32,
    scale_factor: f32,
    image_bounds: (f32, f32, f32, f32),
}

impl ViewportGeometry {
    /// 按 1.0 缩放倍率计算画布图像边界（保持既有调用向后兼容）。
    pub fn new(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        mode: ScaleMode,
    ) -> Self {
        Self::new_with_scale_factor(
            container_width,
            container_height,
            remote_width,
            remote_height,
            mode,
            1.0,
        )
    }

    /// 结合窗口 `scale_factor` 计算画布图像边界；1:1 模式按物理像素 1:1 换算为逻辑尺寸，杜绝 HiDPI/Retina 放大发糊。
    pub fn new_with_scale_factor(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        mode: ScaleMode,
        scale_factor: f32,
    ) -> Self {
        let sf = sanitize_scale_factor(scale_factor);
        let fit = mode == ScaleMode::Fit;
        Self {
            container_width,
            container_height,
            remote_width,
            remote_height,
            scale_factor: sf,
            image_bounds: Self::compute_image_bounds_with_scale(
                container_width,
                container_height,
                remote_width,
                remote_height,
                fit,
                sf,
            ),
        }
    }

    /// 按 1.0 缩放倍率计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界。
    pub fn compute_image_bounds(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        fit: bool,
    ) -> (f32, f32, f32, f32) {
        Self::compute_image_bounds_with_scale(
            container_width,
            container_height,
            remote_width,
            remote_height,
            fit,
            1.0,
        )
    }

    /// 按窗口 `scale_factor` 计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界，
    /// 并全部对齐到真实物理像素整数格点。
    ///
    /// 设计原因（Issue #85 Wave A）：
    /// - GPUI `0.3.0` 的 `paint_image` 固定使用双线性过滤且 `snap_bounds` 对 `left/right` 独立取整，
    ///   亚像素浮点宽高/起点会导致 ±1px 拉伸与半纹素偏移，使整屏文字边缘发灰；
    /// - Fit 模式：先在物理像素空间计算等比尺寸，若双轴与源分辨率的 `1×/2×` 整数倍误差均 `<= 1px`
    ///   则精确吸附整数倍，否则 `round_ties_even` 取整并对称居中（超宽 <=1px 时起点钳制 >=0 锁死像素原点）；
    /// - 1:1 模式：严格使用远端物理像素宽高 `(remote_width, remote_height)` 并居中对齐到整数物理像素格点。
    pub fn compute_image_bounds_with_scale(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        fit: bool,
        scale_factor: f32,
    ) -> (f32, f32, f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
            || remote_width == 0
            || remote_height == 0
        {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let sf = f64::from(sanitize_scale_factor(scale_factor));
        let cw_px = f64::from(container_width) * sf;
        let ch_px = f64::from(container_height) * sf;
        let rw = f64::from(remote_width);
        let rh = f64::from(remote_height);
        let (width_px, height_px) = if fit {
            let scale = (cw_px / rw).min(ch_px / rh);
            snap_fit_physical_size(rw * scale, rh * scale, remote_width, remote_height)
        } else {
            (rw, rh)
        };
        let origin_x_px = ((cw_px - width_px).max(0.0) / 2.0).round();
        let origin_y_px = ((ch_px - height_px).max(0.0) / 2.0).round();
        (
            (origin_x_px / sf) as f32,
            (origin_y_px / sf) as f32,
            (width_px / sf) as f32,
            (height_px / sf) as f32,
        )
    }

    /// 按 1.0 缩放倍率钳制 1:1 原始像素模式下的滚动偏移。
    pub fn clamp_native_scroll(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        Self::clamp_native_scroll_with_scale(
            container_width,
            container_height,
            remote_width,
            remote_height,
            1.0,
            scroll,
        )
    }

    /// 结合窗口 `scale_factor` 钳制并对齐 1:1 物理像素模式下的逻辑滚动偏移，非法 NaN 或无溢出时归零。
    pub fn clamp_native_scroll_with_scale(
        container_width: f32,
        container_height: f32,
        remote_width: u32,
        remote_height: u32,
        scale_factor: f32,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
        {
            return (0.0, 0.0);
        }
        let sf = f64::from(sanitize_scale_factor(scale_factor));
        let max_overflow_x_px = (f64::from(remote_width) - f64::from(container_width) * sf)
            .max(0.0)
            .round();
        let max_overflow_y_px = (f64::from(remote_height) - f64::from(container_height) * sf)
            .max(0.0)
            .round();
        let clamp_px = |value: f32, max_px: f64| -> f32 {
            if value.is_finite() {
                let snapped_px = (f64::from(value) * sf).round().clamp(0.0, max_px);
                (snapped_px / sf) as f32
            } else {
                0.0
            }
        };
        (
            clamp_px(scroll.0, max_overflow_x_px),
            clamp_px(scroll.1, max_overflow_y_px),
        )
    }

    /// 叠加 1:1 原始尺寸下的物理像素对齐平移滚动偏移，保证绘制边界、鼠标命中与硬件光标边界严格一致。
    pub fn with_native_scroll(mut self, scroll: (f32, f32)) -> Self {
        let clamped = Self::clamp_native_scroll_with_scale(
            self.container_width,
            self.container_height,
            self.remote_width,
            self.remote_height,
            self.scale_factor,
            scroll,
        );
        let sf = f64::from(sanitize_scale_factor(self.scale_factor));
        self.image_bounds.0 = snap_logical_to_physical_pixel(
            f64::from(self.image_bounds.0) - f64::from(clamped.0),
            sf,
        ) as f32;
        self.image_bounds.1 = snap_logical_to_physical_pixel(
            f64::from(self.image_bounds.1) - f64::from(clamped.1),
            sf,
        ) as f32;
        self
    }

    /// 返回当前几何快照的绘制边界 `(origin_x, origin_y, width, height)`。
    pub const fn image_bounds(&self) -> (f32, f32, f32, f32) {
        self.image_bounds
    }

    /// 返回当前几何快照关联的远端画面分辨率 `(width, height)`。
    pub const fn remote_resolution(&self) -> (u32, u32) {
        (self.remote_width, self.remote_height)
    }

    /// 返回当前几何快照采用的窗口 DPI 缩放倍率。
    pub const fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// 返回每个远端像素在画布上的逻辑渲染比例 `(scale_x, scale_y)`，供硬件光标按同比例缩放。
    pub fn display_scale(&self) -> (f32, f32) {
        if self.remote_width == 0 || self.remote_height == 0 {
            return (0.0, 0.0);
        }
        (
            self.image_bounds.2 / self.remote_width as f32,
            self.image_bounds.3 / self.remote_height as f32,
        )
    }

    /// 将画布局部坐标映射为远端显示器整数像素坐标；先在 `f64` 中乘后除避免 1:1 坐标舍入偏一像素。
    pub fn map_to_remote_pixel(&self, local_x: f32, local_y: f32) -> Option<(u32, u32)> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        let max_x = self.remote_width.saturating_sub(1);
        let max_y = self.remote_height.saturating_sub(1);
        let px_x = ((rel_x * f64::from(self.remote_width) / w).floor() as u32).min(max_x);
        let px_y = ((rel_y * f64::from(self.remote_height) / h).floor() as u32).min(max_y);
        Some((px_x, px_y))
    }

    /// 将画布局部坐标映射为协议层归一化坐标 `NormalizedCoord`（`0..=65535`）；黑边外返回 `None`。
    pub fn map_to_normalized(&self, local_x: f32, local_y: f32) -> Option<NormalizedCoord> {
        let (rel_x, rel_y, w, h) = self.map_relative(local_x, local_y)?;
        Some(NormalizedCoord::from_unit_f32(
            (rel_x / w) as f32,
            (rel_y / h) as f32,
        ))
    }

    /// 计算画布局部坐标在有效视频绘制矩形内的相对位置与宽高，落在黑边或画布外返回 `None`。
    fn map_relative(&self, local_x: f32, local_y: f32) -> Option<(f64, f64, f64, f64)> {
        let (origin_x, origin_y, width, height) = self.image_bounds;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || width <= 0.0
            || height <= 0.0
            || local_x < 0.0
            || local_y < 0.0
            || local_x >= self.container_width
            || local_y >= self.container_height
        {
            return None;
        }
        let rel_x = f64::from(local_x) - f64::from(origin_x);
        let rel_y = f64::from(local_y) - f64::from(origin_y);
        let w = f64::from(width);
        let h = f64::from(height);
        if rel_x < 0.0 || rel_y < 0.0 || rel_x >= w || rel_y >= h {
            return None;
        }
        Some((rel_x, rel_y, w, h))
    }
}

/// 校验并清理非法 DPI 缩放倍率，确保 `0`、负数或 `NaN` 不会导致除零或布局崩溃。
fn sanitize_scale_factor(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

/// 将单个逻辑坐标对齐到真实 `scale_factor` 对应的物理像素整数格点。
fn snap_logical_to_physical_pixel(value: f64, scale_factor: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * scale_factor).round() / scale_factor
}

/// 将画布起点逻辑坐标对齐到物理像素整数格点，保证绘制、光标叠加与鼠标命中反算使用完全同一原点。
pub fn snap_origin_to_physical_pixel(
    origin_x: f32,
    origin_y: f32,
    scale_factor: f32,
) -> (f32, f32) {
    let sf = f64::from(sanitize_scale_factor(scale_factor));
    (
        snap_logical_to_physical_pixel(f64::from(origin_x), sf) as f32,
        snap_logical_to_physical_pixel(f64::from(origin_y), sf) as f32,
    )
}

/// 对 Fit 模式物理像素尺寸执行整数对齐：双轴与源分辨率 `1×` 或 `2×` 整数倍差距均 `<= 1px` 时精确吸附，
/// 避免仅因窗口边框/布局取整差 1px 而诱发整屏双线性插值模糊；其余情形使用 `round_ties_even` 保持居中对称。
fn snap_fit_physical_size(
    raw_width_px: f64,
    raw_height_px: f64,
    remote_width: u32,
    remote_height: u32,
) -> (f64, f64) {
    let rw = f64::from(remote_width);
    let rh = f64::from(remote_height);
    for factor in [1.0_f64, 2.0_f64] {
        let target_w = rw * factor;
        let target_h = rh * factor;
        if (raw_width_px - target_w).abs() <= 1.0 && (raw_height_px - target_h).abs() <= 1.0 {
            return (target_w, target_h);
        }
    }
    (
        raw_width_px.round_ties_even().max(1.0),
        raw_height_px.round_ties_even().max(1.0),
    )
}

/// 无状态兼容包装：按单位倍率将 GPUI `ScrollDelta` 转换为 `ReliableInputEvent::MouseWheel`。
///
/// 生产画布统一改用 `WheelDeltaAccumulator`（含跨平台系统倍率反归一化与按轴余量累积）；
/// 本函数仅保留给无状态旧调用方与兼容测试，保留“极小非零滑动保底 `±1`”语义。
pub fn map_scroll_delta_to_wheel(delta: ScrollDelta) -> Option<ReliableInputEvent> {
    let (delta_x, delta_y, high_resolution) = match delta {
        ScrollDelta::Lines(lines) => (
            round_nonzero_scroll(lines.x),
            round_nonzero_scroll(lines.y),
            false,
        ),
        ScrollDelta::Pixels(pixels) => {
            let ratio = WHEEL_MICRO_STEPS_PER_NOTCH / WHEEL_PIXELS_PER_NOTCH;
            (
                round_nonzero_scroll(f32::from(pixels.x) * ratio),
                round_nonzero_scroll(f32::from(pixels.y) * ratio),
                true,
            )
        }
    };
    if delta_x == 0 && delta_y == 0 {
        return None;
    }
    Some(ReliableInputEvent::MouseWheel {
        delta_x,
        delta_y,
        high_resolution,
    })
}

/// 将非零有限滚动增量舍入为 `i16`：微小非零移动保底 `±1` 不被截断吞掉，`NaN`/零值归零。
fn round_nonzero_scroll(value: f32) -> i16 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    let clamped = value
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    if clamped == 0 {
        if value.is_sign_positive() { 1 } else { -1 }
    } else {
        clamped
    }
}

/// 计算 0ms 远端硬件光标在画布局部坐标系中的绘制矩形 `(x, y, width, height)`。
///
/// 当指针落在黑边或画布外、或光标尺寸为空时返回 `None`，避免在非画面区域渲染悬浮伪光标。
pub fn compute_cursor_overlay_bounds(
    geometry: &ViewportGeometry,
    pointer_local: (f32, f32),
    cursor_width: u16,
    cursor_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Option<(f32, f32, f32, f32)> {
    if cursor_width == 0 || cursor_height == 0 {
        return None;
    }
    // 复用同一份几何真值验证指针落在有效远端桌面画面内
    geometry.map_to_normalized(pointer_local.0, pointer_local.1)?;
    compute_cursor_overlay_bounds_at(
        geometry,
        pointer_local,
        cursor_width,
        cursor_height,
        hotspot_x,
        hotspot_y,
    )
}

/// 在指定画布局部坐标处计算光标绘制矩形，不强制要求该坐标通过归一化映射校验。
///
/// 供 `RemoteOverlay` 路径使用：宿主权威归一化坐标经视口变换映射到画布后，
/// 可能因舍入落在图像边缘外 1px，仍应允许绘制以避免远端光标在边界闪烁消失。
pub fn compute_cursor_overlay_bounds_at(
    geometry: &ViewportGeometry,
    pointer_local: (f32, f32),
    cursor_width: u16,
    cursor_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Option<(f32, f32, f32, f32)> {
    if cursor_width == 0 || cursor_height == 0 {
        return None;
    }
    let (scale_x, scale_y) = geometry.display_scale();
    if scale_x <= 0.0 || scale_y <= 0.0 {
        return None;
    }
    let sf = f64::from(sanitize_scale_factor(geometry.scale_factor()));
    let draw_w = ((f64::from(cursor_width) * f64::from(scale_x) * sf)
        .round()
        .max(1.0)
        / sf) as f32;
    let draw_h = ((f64::from(cursor_height) * f64::from(scale_y) * sf)
        .round()
        .max(1.0)
        / sf) as f32;
    let draw_x = snap_logical_to_physical_pixel(
        f64::from(pointer_local.0) - f64::from(hotspot_x) * f64::from(scale_x),
        sf,
    ) as f32;
    let draw_y = snap_logical_to_physical_pixel(
        f64::from(pointer_local.1) - f64::from(hotspot_y) * f64::from(scale_y),
        sf,
    ) as f32;
    Some((draw_x, draw_y, draw_w, draw_h))
}
