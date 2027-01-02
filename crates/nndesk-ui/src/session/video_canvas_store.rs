//! 远端桌面 BGRA 视频帧与 0ms 硬件光标 `RenderImage` 生命周期回收池。
//!
//! 拆离自 `session/video_canvas.rs` 以保持单文件 `< 500` 行高内聚：
//! 每次替换新视频帧或光标纹理时，仅将真实上传过 GPU 图集的旧纹理推入退休队列，
//! 在下一帧绘制前及视图释放时通过 `window.drop_image(...)` 回收显存，彻底杜绝后台推帧 OOM 与图集泄漏。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{RenderImage, Window};
use nndesk_session_core::{
    CursorBitmap, CursorShapeUpdate,
    ports::media::{DecodedFrame, PixelFormat},
};

/// 远端硬件光标纹理与热点管理器：消费协议层 `CursorShapeUpdate`（RGBA32），
/// 转为 GPUI 所需 BGRA8 `RenderImage` 并严格通过退休队列回收旧图集纹理。
#[derive(Default)]
pub struct CursorOverlayStore {
    shape_id: u64,
    /// 位图所属的流绑定代次，与 `shape_id` 共同构成纹理缓存键。
    binding_generation: u64,
    visible: bool,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    current: Option<(Arc<RenderImage>, Arc<AtomicBool>)>,
    /// 当前位图的原始协议引用（直接持有调用方的 `Arc`，不克隆），
    /// 供快照同步时按 `Arc::ptr_eq` 零拷贝去重，避免每帧重建 `RenderImage`。
    current_bitmap: Option<Arc<CursorBitmap>>,
    /// 累计重建 `RenderImage` 的次数，供回归测试验证同一位图不会重复上传。
    rebuild_count: u64,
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
            self.current_bitmap = None;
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

        // GPUI RenderImage 内存格式为 BGRA8，而协议载荷为 RGBA32，此处复用统一安装辅助交换 R/B 并管理退休队列。
        let next = build_cursor_render_image(update.width, update.height, &update.rgba_pixels)?;
        self.replace_current_image(next);
        self.shape_id = update.shape_id;
        self.visible = true;
        self.width = update.width;
        self.height = update.height;
        self.hotspot_x = update.hotspot_x;
        self.hotspot_y = update.hotspot_y;
        // 旧版 `apply_update` 路径不维护位图副本，避免与 `apply_bitmap` 的内容去重语义冲突。
        self.current_bitmap = None;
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

    /// 返回当前位图的协议副本引用，供快照同步按内容去重。
    pub fn current_bitmap(&self) -> Option<Arc<CursorBitmap>> {
        self.current_bitmap.clone()
    }

    /// 返回累计重建 `RenderImage` 的次数，供回归测试验证纹理复用。
    pub const fn rebuild_count(&self) -> u64 {
        self.rebuild_count
    }

    /// 应用协调器下发的光标位图，直接持有调用方的 `Arc<CursorBitmap>`（零拷贝）。
    ///
    /// 去重规则（任一命中即跳过 `RenderImage` 重建）：
    /// - `Arc::ptr_eq` 指向同一位图对象（协调器缓存未变化）；
    /// - `(binding_generation, shape_id)` 相同且宽高/热点/像素内容完全一致。
    ///
    /// 只有真正变化的位图才会触发纹理重建并递增 `rebuild_count`，
    /// 彻底杜绝静态桌面下每帧重复上传相同光标纹理到 GPU 图集。
    pub fn apply_bitmap(
        &mut self,
        binding_generation: u64,
        shape_id: u64,
        bitmap: Arc<CursorBitmap>,
    ) -> Result<(), String> {
        bitmap.validate()?;
        // 第一道去重：Arc 指针身份相同，直接复用现有纹理。
        if let Some(existing) = &self.current_bitmap
            && Arc::ptr_eq(existing, &bitmap)
            && self.current.is_some()
        {
            return Ok(());
        }
        // 第二道去重：缓存键与内容完全一致，同样跳过重建。
        if self.binding_generation == binding_generation
            && self.shape_id == shape_id
            && self.visible
            && self.width == bitmap.width
            && self.height == bitmap.height
            && self.hotspot_x == bitmap.hotspot_x
            && self.hotspot_y == bitmap.hotspot_y
            && self.current.is_some()
            && self
                .current_bitmap
                .as_ref()
                .is_some_and(|existing| existing.as_ref() == bitmap.as_ref())
        {
            // 内容一致但 Arc 不同：更新为新的 Arc 引用以保持身份新鲜度。
            self.current_bitmap = Some(bitmap);
            return Ok(());
        }

        let next = build_cursor_render_image(bitmap.width, bitmap.height, &bitmap.rgba_pixels)?;
        self.replace_current_image(next);
        self.rebuild_count = self.rebuild_count.wrapping_add(1);
        self.binding_generation = binding_generation;
        self.shape_id = shape_id;
        self.visible = true;
        self.width = bitmap.width;
        self.height = bitmap.height;
        self.hotspot_x = bitmap.hotspot_x;
        self.hotspot_y = bitmap.hotspot_y;
        self.current_bitmap = Some(bitmap);
        Ok(())
    }

    /// 替换当前活光标纹理并将真实上传过的旧纹理推入退休队列。
    fn replace_current_image(&mut self, next: Arc<RenderImage>) {
        let painted_flag = Arc::new(AtomicBool::new(false));
        if let Some((previous, was_painted)) = self.current.replace((next, painted_flag))
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
    }

    /// 清空当前光标叠加状态：已上传纹理进入退休队列等待回收，未上传纹理直接释放。
    ///
    /// 连接代次切换、显示器退订或远端明确隐藏光标时调用，防止旧代次位图残留。
    pub fn clear(&mut self) {
        self.visible = false;
        self.width = 0;
        self.height = 0;
        self.hotspot_x = 0;
        self.hotspot_y = 0;
        self.binding_generation = 0;
        self.current_bitmap = None;
        if let Some((previous, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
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
        self.current_bitmap = None;
        all
    }
}

/// 池化/单活帧 `RenderImage` 与零拷贝 GPU 表面状态管理器：
/// - macOS 硬解直出 `CFRetained<CVPixelBuffer>`，交由 GPUI `0.3.0` 原生 `window.paint_surface` 经 Metal 零拷贝合成；
/// - Windows DirectComposition 硬件视频层激活时置位 `native_surface_active`，画布自动透明镂空并跳过 BGRA 上传；
/// - 软解（OpenH264）、无头测试、截屏与 `LOSSLESS_STILL` 无缝回退至下方池化 `RenderImage` 路径。
#[derive(Default)]
pub struct VideoFrameStore {
    current: Option<(Arc<RenderImage>, Arc<AtomicBool>)>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    current_mac_surface: Option<(
        objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
        Arc<AtomicBool>,
    )>,
    /// Windows DirectComposition 独立翻转交换链是否正在呈现最新帧（为 `true` 时画布执行透明镂空）。
    native_surface_active: bool,
    retired: Vec<Arc<RenderImage>>,
    resolution: (u32, u32),
    last_frame_seq: u64,
}

impl VideoFrameStore {
    /// 以所有权零拷贝方式接收一帧解码后的 BGRA8 画面：
    /// 当 `stride == width * 4` 且字节长度精确匹配时直接接管 `frame.data` 构造 `RenderImage`（零整帧 memcpy），
    /// 并返回共享 `Arc<RenderImage>` 供宿主层按需截屏复用，彻底消除 4K60/144Hz 渲染热路径每帧 33~66 MiB 堆拷贝。
    ///
    /// 内存归属约束：`gpui::RenderImage` 将内部 `SmallVec<[image::Frame; 1]>` 保持为私有且不提供取回 `Vec<u8>` 的公共方法，
    /// 因此已进入渲染层的稳态帧内存由 `RenderImage` 持有并在 `window.drop_image(...)` 后直接释放；
    /// `FrameBufferPool` 的回收主要服务于 `AtomicLatestFrameSlot` 在帧突发或窗口后台期间被覆写/冲刷的未消费帧。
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
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame) -> Result<(), String> {
        let (row_bytes, stride, compact_len) = validate_bgra_frame_layout(frame)?;
        let packed = if stride == row_bytes {
            frame.data[..compact_len].to_vec()
        } else {
            (0..frame.height as usize).fold(Vec::with_capacity(compact_len), |mut buf, row| {
                let start = row * stride;
                buf.extend_from_slice(&frame.data[start..start + row_bytes]);
                buf
            })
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
            .ok_or_else(|| crate::i18n::t("session.video.bgra_frame_buffer_error").to_owned())?;
        let next = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let painted_flag = Arc::new(AtomicBool::new(false));
        if let Some((previous, was_painted)) =
            self.current.replace((Arc::clone(&next), painted_flag))
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
        self.native_surface_active = false;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            self.current_mac_surface = None;
        }
        self.resolution = (width, height);
        self.last_frame_seq = frame_seq;
        Ok(next)
    }

    /// macOS 零拷贝硬件解码帧入口：直接替换当前 `CFRetained<CVPixelBuffer>` 并退休旧 BGRA 图集纹理。
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub fn push_mac_pixel_buffer(
        &mut self,
        pixel_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
        width: u32,
        height: u32,
        frame_seq: u64,
    ) {
        if let Some((previous, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
        self.current_mac_surface = Some((pixel_buffer, Arc::new(AtomicBool::new(false))));
        self.native_surface_active = false;
        self.resolution = (width, height);
        self.last_frame_seq = frame_seq;
    }

    /// 退回或清空当前活帧并按上传标记进入退休队列。
    fn retire_active_image(&mut self) {
        if let Some((previous, was_painted)) = self.current.take()
            && was_painted.load(Ordering::Acquire)
        {
            self.retired.push(previous);
        }
    }

    /// 切换 Windows DirectComposition 硬件翻转层透明镂空态，并同步远端权威分辨率与帧序号。
    pub fn set_native_surface_active(
        &mut self,
        active: bool,
        resolution: (u32, u32),
        frame_seq: u64,
    ) {
        self.native_surface_active = active;
        if active {
            self.retire_active_image();
            self.resolution = resolution;
            self.last_frame_seq = frame_seq;
        }
    }

    /// 查询当前是否处于原生 DirectComposition 硬件视频透明镂空态。
    pub const fn is_native_surface_active(&self) -> bool {
        self.native_surface_active
    }

    /// 返回 macOS 当前零拷贝 `CVPixelBuffer` 引用及其绘制完成标记。
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub fn current_mac_surface_with_flag(
        &self,
    ) -> Option<(
        objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
        Arc<AtomicBool>,
    )> {
        self.current_mac_surface
            .as_ref()
            .map(|(buf, flag)| (buf.clone(), Arc::clone(flag)))
    }

    /// 流代次切换时清空上一代画面：已上传纹理进入退休队列等待回收，防止残留旧帧。
    pub fn clear(&mut self) {
        self.retire_active_image();
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            self.current_mac_surface = None;
        }
        self.native_surface_active = false;
        self.resolution = (0, 0);
        self.last_frame_seq = 0;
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

/// 将协议层 RGBA32 光标像素交换为 BGRA8 并构造 GPUI `RenderImage`。
fn build_cursor_render_image(
    width: u16,
    height: u16,
    rgba_pixels: &[u8],
) -> Result<Arc<RenderImage>, String> {
    let mut bgra = rgba_pixels.to_vec();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(u32::from(width), u32::from(height), bgra)
        .ok_or_else(|| crate::i18n::t("session.video.cursor_rgba_buffer_error").to_owned())?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// 校验解码后 BGRA8 帧的像素格式、尺寸、行步长与缓冲区边界，返回 `(row_bytes, stride, compact_len)`。
fn validate_bgra_frame_layout(frame: &DecodedFrame) -> Result<(usize, usize, usize), String> {
    if frame.pixel_format != PixelFormat::Bgra8 {
        return Err(crate::i18n::tf(
            "session.video.unsupported_pixel_format",
            &[("format", &format!("{:?}", frame.pixel_format))],
        ));
    }
    if frame.width == 0 || frame.height == 0 {
        return Err(crate::i18n::t("session.video.zero_resolution").to_owned());
    }
    let row_bytes = (frame.width as usize)
        .checked_mul(4)
        .ok_or_else(|| crate::i18n::t("session.video.row_bytes_overflow").to_owned())?;
    let stride = (frame.stride as usize).max(row_bytes);
    let required_src = stride
        .checked_mul(frame.height as usize)
        .ok_or_else(|| crate::i18n::t("session.video.total_bytes_overflow").to_owned())?;
    if frame.data.len() < required_src {
        return Err(crate::i18n::tf(
            "session.video.bgra_buffer_too_small",
            &[
                ("expected", &required_src.to_string()),
                ("actual", &frame.data.len().to_string()),
            ],
        ));
    }
    let compact_len = row_bytes
        .checked_mul(frame.height as usize)
        .ok_or_else(|| crate::i18n::t("session.video.compact_bytes_overflow").to_owned())?;
    Ok((row_bytes, stride, compact_len))
}
