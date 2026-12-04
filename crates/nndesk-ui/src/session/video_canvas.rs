//! 高性能远程桌面渲染画布：DPI 感知 1:1 几何缩放、归一化坐标映射、滚轮协议契约对齐、
//! BGRA `RenderImage` 生命周期回收、0ms 远端硬件光标叠加渲染与拖拽传文件。
//!
//! 每次替换新视频帧或光标纹理时，仅将已上传 GPU 图集的旧图推入退休队列，并在下一帧绘制前
//! 及视图释放时通过 `window.drop_image(...)` 彻底释放显存，绝不泄漏图集纹理。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{
    AnyElement, Bounds, Context, Corners, ExternalPaths, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent, Window,
    canvas, div, point, prelude::*, px, size,
};
use nndesk_application::{
    CursorShapeUpdate, KeyState, NormalizedCoord, ReliableInputEvent,
    ports::media::{DecodedFrame, PixelFormat},
};

use crate::{
    session::{
        RemoteSessionView,
        input_bridge::{LOCAL_CAPTURE_KEY_CONTEXT, map_mouse_button},
    },
    theme::ThemeTokens,
};

/// 触控板/高精度像素滚动换算为 1 个标准滚轮刻度（120 微步）的逻辑像素基准。
pub const WHEEL_PIXELS_PER_NOTCH: f32 = 40.0;
/// 协议高精度滚轮模式（`high_resolution = true`）下每个标准刻度对应的微步数。
pub const WHEEL_MICRO_STEPS_PER_NOTCH: f32 = 120.0;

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

    /// 按窗口 `scale_factor` 计算画布内远端画面的 `(origin_x, origin_y, width, height)` 逻辑像素边界。
    ///
    /// - Fit 模式：保持宽高比并居中显示（左右或上下留黑边）；
    /// - 1:1 模式：将远端物理像素除以 `scale_factor` 换算为逻辑像素（小图居中、大图从 `(0, 0)` 起平移），
    ///   确保 150%/200% DPI 与 macOS Retina 2× 下点对点锐利显示。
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
        let cw = f64::from(container_width);
        let ch = f64::from(container_height);
        let rw = f64::from(remote_width);
        let rh = f64::from(remote_height);
        let scale = if fit {
            (cw / rw).min(ch / rh)
        } else {
            1.0 / sf
        };
        let width = rw * scale;
        let height = rh * scale;
        let origin_x = (cw - width) / 2.0;
        let origin_y = (ch - height) / 2.0;
        (
            (if fit { origin_x } else { origin_x.max(0.0) }) as f32,
            (if fit { origin_y } else { origin_y.max(0.0) }) as f32,
            width as f32,
            height as f32,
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

    /// 结合窗口 `scale_factor` 钳制 1:1 物理像素模式下的逻辑滚动偏移，非法 NaN 或无溢出时归零。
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
        let sf = sanitize_scale_factor(scale_factor);
        let logical_w = remote_width as f32 / sf;
        let logical_h = remote_height as f32 / sf;
        let clamp = |value: f32, max_overflow: f32| {
            if value.is_finite() {
                value.clamp(0.0, max_overflow.max(0.0))
            } else {
                0.0
            }
        };
        (
            clamp(scroll.0, logical_w - container_width),
            clamp(scroll.1, logical_h - container_height),
        )
    }

    /// 叠加 1:1 原始尺寸下的平移滚动偏移，保证绘制边界、鼠标命中与硬件光标边界严格一致。
    pub fn with_native_scroll(mut self, scroll: (f32, f32)) -> Self {
        let clamped = Self::clamp_native_scroll_with_scale(
            self.container_width,
            self.container_height,
            self.remote_width,
            self.remote_height,
            self.scale_factor,
            scroll,
        );
        self.image_bounds.0 -= clamped.0;
        self.image_bounds.1 -= clamped.1;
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

/// 将 GPUI `ScrollDelta` 严格按协议 v2 契约转换为 `ReliableInputEvent::MouseWheel`：
/// - `ScrollDelta::Lines`：发送离散格数配合 `high_resolution: false`（绝不提前乘 120，根治 120×120 倍率 bug）；
/// - `ScrollDelta::Pixels`：按 `120 / 40 = 3` 比例转换为 `1/120` 精细微步配合 `high_resolution: true`。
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
    let (scale_x, scale_y) = geometry.display_scale();
    if scale_x <= 0.0 || scale_y <= 0.0 {
        return None;
    }
    let draw_w = f32::from(cursor_width) * scale_x;
    let draw_h = f32::from(cursor_height) * scale_y;
    let draw_x = pointer_local.0 - f32::from(hotspot_x) * scale_x;
    let draw_y = pointer_local.1 - f32::from(hotspot_y) * scale_y;
    Some((draw_x, draw_y, draw_w, draw_h))
}

/// 远端硬件光标纹理与热点管理器：消费协议层 `CursorShapeUpdate`（RGBA32），
/// 转为 GPUI 所需 BGRA8 `RenderImage` 并严格通过退休队列回收旧图集纹理。
#[derive(Default)]
pub struct CursorOverlayStore {
    shape_id: u64,
    visible: bool,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    current: Option<(Arc<RenderImage>, Arc<AtomicBool>)>,
    retired: Vec<Arc<RenderImage>>,
}

impl CursorOverlayStore {
    /// 应用一条来自 Plane 0 的远端硬件光标增量更新，相同 `shape_id` 命中缓存免重复上传纹理。
    pub fn apply_update(&mut self, update: &CursorShapeUpdate) -> Result<(), String> {
        update.validate().map_err(|err| err.to_string())?;
        if !update.visible || update.width == 0 || update.height == 0 {
            self.visible = false;
            self.width = 0;
            self.height = 0;
            self.hotspot_x = 0;
            self.hotspot_y = 0;
            self.shape_id = update.shape_id;
            if let Some((previous, was_painted)) = self.current.take()
                && was_painted.load(Ordering::Acquire)
            {
                self.retired.push(previous);
            }
            return Ok(());
        }

        if self.visible
            && self.shape_id == update.shape_id
            && self.width == update.width
            && self.height == update.height
            && self.current.is_some()
        {
            self.hotspot_x = update.hotspot_x;
            self.hotspot_y = update.hotspot_y;
            return Ok(());
        }

        // GPUI RenderImage 内存格式为 BGRA8，而协议载荷为 RGBA32，此处显式交换 R/B 通道。
        let mut bgra = update.rgba_pixels.clone();
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let buffer =
            image::RgbaImage::from_raw(u32::from(update.width), u32::from(update.height), bgra)
                .ok_or_else(|| "无法从光标 RGBA 载荷构造图像缓冲".to_owned())?;
        let next = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let painted_flag = Arc::new(AtomicBool::new(false));
        if let Some((previous, was_painted)) = self.current.replace((next, painted_flag))
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
        self.shape_id = update.shape_id;
        self.visible = true;
        self.width = update.width;
        self.height = update.height;
        self.hotspot_x = update.hotspot_x;
        self.hotspot_y = update.hotspot_y;
        Ok(())
    }

    /// 返回当前是否持有有效可见的远端硬件光标图像。
    pub fn is_active(&self) -> bool {
        self.visible && self.width > 0 && self.height > 0 && self.current.is_some()
    }

    /// 返回当前光标的 `(width, height, hotspot_x, hotspot_y)` 元数据。
    pub const fn metrics(&self) -> (u16, u16, u16, u16) {
        (self.width, self.height, self.hotspot_x, self.hotspot_y)
    }

    /// 返回当前光标最新 `shape_id`。
    pub const fn shape_id(&self) -> u64 {
        self.shape_id
    }

    /// 返回当前待绘制光标 `RenderImage` 及其上传标记。
    pub fn current_image_with_flag(&self) -> Option<(Arc<RenderImage>, Arc<AtomicBool>)> {
        if !self.visible {
            return None;
        }
        self.current
            .as_ref()
            .map(|(img, flag)| (Arc::clone(img), Arc::clone(flag)))
    }

    /// 显式标记当前光标纹理已上传至 GPU 图集，供测试与渲染管线核验回收路径。
    pub fn mark_current_painted(&self) {
        if let Some((_, flag)) = &self.current {
            flag.store(true, Ordering::Release);
        }
    }

    /// 返回等待回收的已上传旧光标纹理数量。
    pub fn retired_count(&self) -> usize {
        self.retired.len()
    }

    /// 在窗口 `render` 前回收所有已上传过的旧光标纹理。
    pub fn flush_retired(&mut self, window: &mut Window) {
        for image in self.retired.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    /// 抽出所有已上传至 GPU 图集的光标纹理，供视图释放时统一交由窗口回收。
    pub fn drain_all(&mut self) -> Vec<Arc<RenderImage>> {
        let mut all = std::mem::take(&mut self.retired);
        if let Some((active, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            all.push(active);
        }
        self.visible = false;
        all
    }
}

/// 池化/单活帧 `RenderImage` 管理器：仅回收真正上传过 GPU 图集的旧帧，杜绝后台推帧 OOM。
#[derive(Default)]
pub struct VideoFrameStore {
    current: Option<(Arc<RenderImage>, Arc<AtomicBool>)>,
    retired: Vec<Arc<RenderImage>>,
    resolution: (u32, u32),
    last_frame_seq: u64,
}

impl VideoFrameStore {
    /// 以所有权零拷贝方式接收一帧解码后的 BGRA8 画面：
    /// 当 `stride == width * 4` 且字节长度精确匹配时直接接管 `frame.data` 构造 `RenderImage`（零整帧 memcpy），
    /// 并返回共享 `Arc<RenderImage>` 供宿主层按需截屏复用，彻底消除 4K60/144Hz 渲染热路径每帧 33~66 MiB 堆拷贝。
    pub fn push_decoded_frame_owned(
        &mut self,
        mut frame: DecodedFrame,
    ) -> Result<Arc<RenderImage>, String> {
        let (row_bytes, stride, compact_len) = validate_bgra_frame_layout(&frame)?;
        let packed = if stride == row_bytes {
            frame.data.truncate(compact_len);
            frame.data
        } else {
            let mut buf = Vec::with_capacity(compact_len);
            for row in 0..frame.height as usize {
                let start = row * stride;
                buf.extend_from_slice(&frame.data[start..start + row_bytes]);
            }
            buf
        };
        self.install_packed_bgra(frame.width, frame.height, frame.frame_seq, packed)
    }

    /// 接收一帧借用解码后的 BGRA8 画面（保留供无所有权调用方与历史测试使用）。
    ///
    /// 当窗口最小化或被遮挡、`render` 暂停时，未曾进入 `paint_image` 上传到 GPU 图集的中间帧会被
    /// 直接释放而不进入 `retired`，从而彻底杜绝高帧率后台推帧导致的内存无界堆积。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame) -> Result<(), String> {
        let (row_bytes, stride, compact_len) = validate_bgra_frame_layout(frame)?;
        let packed = if stride == row_bytes {
            frame.data[..compact_len].to_vec()
        } else {
            let mut buf = Vec::with_capacity(compact_len);
            for row in 0..frame.height as usize {
                let start = row * stride;
                buf.extend_from_slice(&frame.data[start..start + row_bytes]);
            }
            buf
        };
        let _ = self.install_packed_bgra(frame.width, frame.height, frame.frame_seq, packed)?;
        Ok(())
    }

    /// 将紧致 BGRA8 像素缓冲包装为 `Arc<RenderImage>` 并更新活帧/已绘退休队列。
    fn install_packed_bgra(
        &mut self,
        width: u32,
        height: u32,
        frame_seq: u64,
        packed: Vec<u8>,
    ) -> Result<Arc<RenderImage>, String> {
        let buffer = image::RgbaImage::from_raw(width, height, packed)
            .ok_or_else(|| "无法从 BGRA 缓冲构造图像帧".to_owned())?;
        let next = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let painted_flag = Arc::new(AtomicBool::new(false));
        if let Some((previous, was_painted)) =
            self.current.replace((Arc::clone(&next), painted_flag))
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
        self.resolution = (width, height);
        self.last_frame_seq = frame_seq;
        Ok(next)
    }

    /// 显式标记当前活帧已上传至 GPU 图集，用于测试与自定义绘制管线核验回收路径。
    pub fn mark_current_painted(&self) {
        if let Some((_, flag)) = &self.current {
            flag.store(true, Ordering::Release);
        }
    }

    /// 在窗口 `render` 前显式调用 `window.drop_image(...)` 回收所有已上传过的退休旧帧。
    pub fn flush_retired(&mut self, window: &mut Window) {
        for image in self.retired.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    /// 抽出所有已上传至 GPU 图集的退休帧与当前活帧，供实体释放时统一交由窗口回收。
    pub fn drain_all(&mut self) -> Vec<Arc<RenderImage>> {
        let mut all = std::mem::take(&mut self.retired);
        if let Some((active, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            all.push(active);
        }
        all
    }

    /// 返回当前待绘制的最新 `RenderImage` 引用及其上传标记，供 `canvas` 绘制阶段置位。
    pub fn current_image_with_flag(&self) -> Option<(Arc<RenderImage>, Arc<AtomicBool>)> {
        self.current
            .as_ref()
            .map(|(img, flag)| (Arc::clone(img), Arc::clone(flag)))
    }

    /// 返回当前待绘制的最新 `RenderImage` 克隆引用。
    pub fn current_image(&self) -> Option<Arc<RenderImage>> {
        self.current.as_ref().map(|(img, _)| Arc::clone(img))
    }

    /// 返回当前待 `window.drop_image(...)` 回收的已上传退休帧数量。
    pub fn retired_count(&self) -> usize {
        self.retired.len()
    }

    /// 返回当前帧的像素分辨率 `(width, height)`。
    pub const fn resolution(&self) -> (u32, u32) {
        self.resolution
    }

    /// 返回已接收的最新帧序号。
    pub const fn last_frame_seq(&self) -> u64 {
        self.last_frame_seq
    }
}

/// 校验解码后 BGRA8 帧的像素格式、尺寸、行步长与缓冲区边界，返回 `(row_bytes, stride, compact_len)`。
fn validate_bgra_frame_layout(frame: &DecodedFrame) -> Result<(usize, usize, usize), String> {
    if frame.pixel_format != PixelFormat::Bgra8 {
        return Err(format!(
            "Phase 1 画布仅接收 BGRA8 像素帧，收到 {:?}",
            frame.pixel_format
        ));
    }
    if frame.width == 0 || frame.height == 0 {
        return Err("解码帧分辨率不能为 0".to_owned());
    }
    let row_bytes = (frame.width as usize)
        .checked_mul(4)
        .ok_or_else(|| "视频帧行字节数计算溢出".to_owned())?;
    let stride = (frame.stride as usize).max(row_bytes);
    let required_src = stride
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "视频帧总字节数计算溢出".to_owned())?;
    if frame.data.len() < required_src {
        return Err(format!(
            "BGRA 帧数据不足：期望至少 {required_src} 字节，实际 {} 字节",
            frame.data.len()
        ));
    }
    let compact_len = row_bytes
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "紧致帧字节数计算溢出".to_owned())?;
    Ok((row_bytes, stride, compact_len))
}

/// 渲染远端桌面视频画布：包含 DPI 校正 `canvas` 图像绘制、0ms 硬件光标叠加、坐标映射、键鼠桥接与文件拖拽。
///
/// 由上层传入本帧 `current_scale_factor`，在 prepaint 阶段与 `view.window_scale_factor` 比对，
/// 确保窗口拖入不同 DPI 显示器时必定走 `update_canvas_bounds()` 触发自适应分辨率同步。
pub fn render(
    view: &mut RemoteSessionView,
    current_scale_factor: f32,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let current_frame = view.frame_store.current_image_with_flag();
    let cursor_overlay = if view.should_render_custom_cursor() {
        view.cursor_overlay
            .current_image_with_flag()
            .map(|(img, flag)| (img, flag, view.cursor_overlay.metrics()))
    } else {
        None
    };
    let pointer_local = view.local_pointer_canvas;
    let resolution = view.effective_resolution();
    let scale_mode = view.scale_mode;
    let native_scroll = view.native_scroll;
    let entity = cx.entity().clone();
    let measure_entity = entity.downgrade();

    let drawing = canvas(
        move |bounds, window, app| {
            let scale_factor = if current_scale_factor.is_finite() && current_scale_factor > 0.0 {
                current_scale_factor
            } else {
                window.scale_factor()
            };
            if let Some(entity) = measure_entity.upgrade() {
                let view_ref = entity.read(app);
                let bounds_changed = view_ref.canvas_bounds != Some(bounds);
                let scale_changed = (view_ref.window_scale_factor - scale_factor).abs() > 0.001;
                if bounds_changed || scale_changed {
                    app.defer(move |app| {
                        entity.update(app, |view, cx| {
                            view.update_canvas_bounds(bounds, scale_factor, cx);
                        });
                    });
                }
            }
        },
        move |bounds, (), window, _app| {
            let Some((image, painted_flag)) = current_frame else {
                return;
            };
            let scale_factor = if current_scale_factor.is_finite() && current_scale_factor > 0.0 {
                current_scale_factor
            } else {
                window.scale_factor()
            };
            let geometry = ViewportGeometry::new_with_scale_factor(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                resolution.0,
                resolution.1,
                scale_mode,
                scale_factor,
            );
            let geometry = if scale_mode == ScaleMode::NativeOneToOne {
                geometry.with_native_scroll(native_scroll)
            } else {
                geometry
            };
            let (x, y, width, height) = geometry.image_bounds();
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let image_bounds = Bounds::new(
                point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                size(px(width), px(height)),
            );
            if window
                .paint_image(bounds, image_bounds, Corners::default(), image, 0, false)
                .is_ok()
            {
                painted_flag.store(true, Ordering::Release);
            }

            if let Some((cursor_image, cursor_painted, (cw, ch, hx, hy))) = cursor_overlay
                && let Some(pointer) = pointer_local
                && let Some((cx_px, cy_px, draw_w, draw_h)) =
                    compute_cursor_overlay_bounds(&geometry, pointer, cw, ch, hx, hy)
            {
                let cursor_bounds = Bounds::new(
                    point(bounds.origin.x + px(cx_px), bounds.origin.y + px(cy_px)),
                    size(px(draw_w), px(draw_h)),
                );
                if window
                    .paint_image(
                        bounds,
                        cursor_bounds,
                        Corners::default(),
                        cursor_image,
                        0,
                        false,
                    )
                    .is_ok()
                {
                    cursor_painted.store(true, Ordering::Release);
                }
            }
        },
    )
    .absolute()
    .inset_0();

    let accent = theme.accent;
    let captured = view.input_bridge.is_capturing() && view.can_control_remote();

    let mut area = div()
        .id("nndesk-session-canvas")
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.hero_canvas_bg)
        .track_focus(&view.focus_handle)
        .when(captured, |el| el.key_context(LOCAL_CAPTURE_KEY_CONTEXT))
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_2().border_color(accent))
        .on_drop::<ExternalPaths>(cx.listener(|view, paths: &ExternalPaths, _, cx| {
            let raw_paths: Vec<String> = paths
                .paths()
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !raw_paths.is_empty() {
                view.handle_dropped_files(raw_paths, cx);
            }
        }))
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            view.handle_canvas_hover(*hovered, cx);
        }))
        .child(drawing)
        .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
            view.handle_mouse_move(event.position, cx);
        }))
        .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
            handle_scroll(view, event, cx);
        }))
        .on_key_down(
            cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                view.handle_key_down(event, window, cx);
            }),
        )
        .on_key_up(
            cx.listener(|view, event: &gpui_kit::KeyUpEvent, window, cx| {
                view.handle_key_up(event, window, cx);
            }),
        )
        .on_modifiers_changed(cx.listener(
            |view, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                view.handle_modifiers_changed(event, window, cx);
            },
        ));

    for mouse_button in MouseButton::all() {
        area = area
            .on_mouse_down(
                mouse_button,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    // 若存在任何打开的顶栏浮层或控制中心菜单，首次点击画布仅收起浮层并归还焦点，
                    // 绝不把点击穿透发送给远端桌面造成误点！
                    if view.control_center.open
                        || view.display_picker_open
                        || view.security_popover_open
                    {
                        view.control_center.close_menu();
                        view.fullscreen_hud.set_menu_open(false);
                        view.display_picker_open = false;
                        view.security_popover_open = false;
                        view.restore_canvas_capture_state(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    window.focus(&view.focus_handle, cx);
                    view.sync_os_input_hooks(window);
                    view.handle_mouse_button(event.button, KeyState::Pressed, event.position, cx);
                }),
            )
            .on_mouse_up(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button(event.button, KeyState::Released, event.position, cx);
                }),
            )
            .on_mouse_up_out(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| {
                    view.handle_mouse_button_out(event.button, event.position, cx);
                }),
            );
    }

    area.into_any_element()
}

/// 处理滚轮事件：1:1 溢出模式下按住 `Alt` 平移本地视口，其余情况按协议契约透传可靠滚轮事件。
fn handle_scroll(
    view: &mut RemoteSessionView,
    event: &ScrollEvent,
    cx: &mut Context<RemoteSessionView>,
) {
    let resolution = view.effective_resolution();
    if view.scale_mode == ScaleMode::NativeOneToOne
        && event.modifiers.alt
        && let Some(bounds) = view.canvas_bounds
    {
        let (mut dx, mut dy) = match event.delta {
            ScrollDelta::Lines(delta) => (
                delta.x * WHEEL_PIXELS_PER_NOTCH,
                delta.y * WHEEL_PIXELS_PER_NOTCH,
            ),
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        };
        if event.modifiers.shift && dx == 0.0 {
            dx = dy;
            dy = 0.0;
        }
        let next = ViewportGeometry::clamp_native_scroll_with_scale(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            resolution.0,
            resolution.1,
            view.window_scale_factor,
            (view.native_scroll.0 - dx, view.native_scroll.1 - dy),
        );
        if next != view.native_scroll {
            view.native_scroll = next;
            cx.notify();
        }
        cx.stop_propagation();
        return;
    }

    if !view.can_control_remote() {
        return;
    }
    if let Some(wheel_event) = map_scroll_delta_to_wheel(event.delta) {
        let _ = view.bridge.send_reliable_input(wheel_event);
        cx.stop_propagation();
    }
}

/// 将屏幕像素点结合当前画布几何（含 DPI 缩放因子）映射为协议归一化坐标，供点击与移动事件复用。
pub fn map_window_point(
    view: &RemoteSessionView,
    position: Point<Pixels>,
) -> Option<NormalizedCoord> {
    let bounds = view.canvas_bounds?;
    let resolution = view.effective_resolution();
    let geometry = ViewportGeometry::new_with_scale_factor(
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
        resolution.0,
        resolution.1,
        view.scale_mode,
        view.window_scale_factor,
    );
    let geometry = if view.scale_mode == ScaleMode::NativeOneToOne {
        geometry.with_native_scroll(view.native_scroll)
    } else {
        geometry
    };
    geometry.map_to_normalized(
        f32::from(position.x - bounds.origin.x),
        f32::from(position.y - bounds.origin.y),
    )
}

/// 包装外部鼠标按钮映射到协议按钮的辅助导出，供点击释放逻辑调用。
pub fn protocol_mouse_button(button: MouseButton) -> nndesk_application::MouseButton {
    map_mouse_button(button)
}
