//! macOS 原生 ScreenCaptureKit（`SCStream` + `SCShareableContent`）屏幕采集器：
//! 通过 `mac_sck_bridge.m` 薄 C ABI 桥接层实现多显示器枚举（精确区分物理像素与逻辑点坐标）、
//! 防拍频 `minimumFrameInterval = 0.9 / fps`、`queueDepth = 8` 最新帧单槽防停流、
//! 唤醒 3 次退避重试，以及 `FrameBufferPool` 零每帧堆分配读回。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, CapturedFrame, DisplayInfo, PixelFormat, ScreenCapturer},
};
use tracing::{info, warn};

use crate::{
    codec::mac_vt_ffi::{
        K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
        K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_P010_FULL,
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, cv_pixel_buffer_get_base_address,
        cv_pixel_buffer_get_base_address_of_plane, cv_pixel_buffer_get_bytes_per_row,
        cv_pixel_buffer_get_bytes_per_row_of_plane, cv_pixel_buffer_get_height_of_plane,
        cv_pixel_buffer_lock_base_address, cv_pixel_buffer_unlock_base_address,
    },
    frame_pool::FrameBufferPool,
};

const MAX_MAC_DISPLAYS: usize = 32;
const DISPLAY_NAME_CAP: usize = 128;
const DEFAULT_CAPTURE_FPS: i32 = 60;

/// 与 `mac_sck_bridge.m` 中 `NNDeskMacDisplayInfo` 精确对齐的 C ABI 显示器结构体。
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeMacDisplayInfo {
    cg_display_id: u32,
    pixel_width: u32,
    pixel_height: u32,
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    refresh_hz: u16,
    scale_percent: u16,
    is_primary: u8,
    is_virtual: u8,
    name: [c_char; DISPLAY_NAME_CAP],
}

impl Default for NativeMacDisplayInfo {
    fn default() -> Self {
        Self {
            cg_display_id: 0,
            pixel_width: 0,
            pixel_height: 0,
            logical_x: 0,
            logical_y: 0,
            logical_width: 0,
            logical_height: 0,
            refresh_hz: 60,
            scale_percent: 100,
            is_primary: 0,
            is_virtual: 0,
            name: [0; DISPLAY_NAME_CAP],
        }
    }
}

/// 与 `mac_sck_bridge.m` 中 `NNDeskSckFrameResult` 精确对齐的单帧交付结果。
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeSckFrameResult {
    sample_buffer: *mut c_void,
    width: u32,
    height: u32,
    pixel_format: u32,
    capture_timestamp_us: u64,
}

impl Default for NativeSckFrameResult {
    fn default() -> Self {
        Self {
            sample_buffer: ptr::null_mut(),
            width: 0,
            height: 0,
            pixel_format: 0,
            capture_timestamp_us: 0,
        }
    }
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CMSampleBufferGetImageBuffer"]
    fn cm_sample_buffer_get_image_buffer(sbuf: *mut c_void) -> *mut c_void;
}

unsafe extern "C" {
    fn nndesk_sck_is_available() -> bool;
    fn nndesk_sck_enumerate_displays(
        out_displays: *mut NativeMacDisplayInfo,
        max_count: u32,
    ) -> u32;
    fn nndesk_sck_create(cg_display_id: u32, fps: i32, pixel_format_fourcc: u32) -> *mut c_void;
    fn nndesk_sck_start(handle: *mut c_void) -> i32;
    fn nndesk_sck_copy_latest_frame(
        handle: *mut c_void,
        timeout_ms: u32,
        out_result: *mut NativeSckFrameResult,
    ) -> i32;
    fn nndesk_sck_release_sample_buffer(sample_buffer: *mut c_void);
    fn nndesk_sck_destroy(handle: *mut c_void);
}

/// 内部显示器绑定：保存稳定对外 `DisplayInfo`（物理宽高 + 逻辑原点 + 缩放比）与 `CGDirectDisplayID`。
#[derive(Clone, Debug)]
struct MacDisplayBinding {
    info: DisplayInfo,
    cg_display_id: u32,
}

/// `CMSampleBufferRef` RAII 释放守卫，确保任意读回分支或错误路径都能立即归还 Surface 给 WindowServer。
struct SampleBufferGuard {
    raw: *mut c_void,
}

impl Drop for SampleBufferGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 由 `nndesk_sck_copy_latest_frame` `CFRetain` 移交所有权。
            unsafe { nndesk_sck_release_sample_buffer(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// 检测当前 macOS 运行环境是否支持 ScreenCaptureKit（macOS 12.3+）。
pub fn is_sck_available() -> bool {
    // SAFETY: 纯版本只读查询，无副作用。
    unsafe { nndesk_sck_is_available() }
}

/// 枚举当前 macOS 主机所有活跃显示器：
/// `width`/`height` 为物理像素分辨率（供采编高清输出），`x`/`y` 为 `CGDisplayBounds` 逻辑点原点，
/// `scale_percent` 精确记录 Retina 缩放百分比（如 200%），供输入注入侧还原精确逻辑坐标。
pub fn enumerate_macos_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_mac_display_bindings()
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// 枚举并构建 `display_id -> CGDirectDisplayID` 稳定映射表。
fn collect_mac_display_bindings() -> Vec<MacDisplayBinding> {
    let mut raw = [NativeMacDisplayInfo::default(); MAX_MAC_DISPLAYS];
    // SAFETY: `raw` 缓冲区长度与传入上限 `MAX_MAC_DISPLAYS` 精确一致。
    let count = unsafe { nndesk_sck_enumerate_displays(raw.as_mut_ptr(), MAX_MAC_DISPLAYS as u32) };
    let usable = (count as usize).min(MAX_MAC_DISPLAYS);
    let mut bindings = Vec::with_capacity(usable);

    for (idx, item) in raw.iter().take(usable).enumerate() {
        // SAFETY: `mac_sck_bridge.m` 保证 `item.name` 以 `\0` 结尾。
        let name = unsafe { CStr::from_ptr(item.name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let display_name = if name.is_empty() {
            format!("macOS Display {}", idx + 1)
        } else {
            name
        };
        let model_name = crate::capture::normalize_monitor_model_name(&display_name);
        let scale_percent = item.scale_percent.max(100);
        bindings.push(MacDisplayBinding {
            info: DisplayInfo {
                id: idx as u16,
                name: display_name,
                model_name,
                width: item.pixel_width.max(1),
                height: item.pixel_height.max(1),
                refresh_hz: item.refresh_hz.max(1),
                x: item.logical_x,
                y: item.logical_y,
                is_primary: item.is_primary != 0,
                is_virtual: item.is_virtual != 0,
                scale_percent,
                dpi_scale_percent: scale_percent,
            },
            cg_display_id: item.cg_display_id,
        });
    }
    bindings
}

/// macOS ScreenCaptureKit 屏幕采集器实现。
pub struct MacSckScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    target_fps: i32,
    handle: *mut c_void,
}

// SAFETY: `MacSckScreenCapturer` 仅由单一采集线程持有，桥接层内部通过 `@synchronized` 与 GCD 信号量线程安全交付帧。
unsafe impl Send for MacSckScreenCapturer {}

impl MacSckScreenCapturer {
    /// 创建并启动 ScreenCaptureKit 采集器；`display_id` 为 `None` 时自动选择主显示器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        if !is_sck_available() {
            return Err(AppError::Media(
                "当前 macOS 版本低于 12.3，不支持 ScreenCaptureKit 屏幕采集".to_owned(),
            ));
        }

        let bindings = collect_mac_display_bindings();
        if bindings.is_empty() {
            return Err(AppError::Media(
                "未检测到可采集的 macOS 活跃显示器".to_owned(),
            ));
        }

        let selected = match display_id {
            Some(id) => bindings
                .iter()
                .find(|entry| entry.info.id == id)
                .ok_or_else(|| AppError::Media(format!("未找到指定的 macOS 显示器 id={id}")))?,
            None => bindings
                .iter()
                .find(|entry| entry.info.is_primary)
                .unwrap_or(&bindings[0]),
        };

        let mut capturer = Self {
            pool,
            selected_display_id: selected.info.id,
            target_fps: i32::from(selected.info.refresh_hz.clamp(30, 144)).max(DEFAULT_CAPTURE_FPS),
            handle: ptr::null_mut(),
        };
        capturer.start_stream_for_cg_display(selected.cg_display_id)?;
        info!(
            display_id = selected.info.id,
            cg_display_id = selected.cg_display_id,
            width = selected.info.width,
            height = selected.info.height,
            scale_percent = selected.info.scale_percent,
            fps = capturer.target_fps,
            "macOS ScreenCaptureKit 屏幕采集流已启动"
        );
        Ok(capturer)
    }

    /// 销毁既有流并为指定 `CGDirectDisplayID` 启动新 `SCStream`。
    fn start_stream_for_cg_display(&mut self, cg_display_id: u32) -> Result<(), AppError> {
        self.stop_stream();
        // SAFETY: 创建并启动 Objective-C 采集桥接实例，失败立即释放。
        let handle = unsafe {
            nndesk_sck_create(
                cg_display_id,
                self.target_fps,
                K_CV_PIXEL_FORMAT_TYPE_32BGRA,
            )
        };
        if handle.is_null() {
            return Err(AppError::Media(format!(
                "创建 ScreenCaptureKit 采集器失败（cg_display_id={cg_display_id}）"
            )));
        }
        let start_rc = unsafe { nndesk_sck_start(handle) };
        if start_rc != 0 {
            unsafe { nndesk_sck_destroy(handle) };
            return Err(AppError::PermissionDenied(format!(
                "启动 ScreenCaptureKit 采集流失败（rc={start_rc}），请检查 macOS 屏幕录制权限"
            )));
        }
        self.handle = handle;
        Ok(())
    }

    /// 停止并销毁当前底层 `SCStream` 桥接句柄。
    fn stop_stream(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` 由 `nndesk_sck_create` 创建并归本实例独占。
            unsafe { nndesk_sck_destroy(self.handle) };
            self.handle = ptr::null_mut();
        }
    }

    /// 锁定 `CVPixelBuffer` 并将其拷贝进池化缓冲构造 `CapturedFrame`。
    fn readback_sample_buffer(
        &self,
        sample_buffer: *mut c_void,
        width: u32,
        height: u32,
        pixel_format_fourcc: u32,
    ) -> Result<CapturedFrame, AppError> {
        // SAFETY: `sample_buffer` 有效，由外层 `SampleBufferGuard` 保证释放。
        let image_buffer = unsafe { cm_sample_buffer_get_image_buffer(sample_buffer) };
        if image_buffer.is_null() {
            return Err(AppError::Media(
                "SCK CMSampleBuffer 缺少 CVImageBuffer".to_owned(),
            ));
        }
        let lock_rc = unsafe {
            cv_pixel_buffer_lock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY)
        };
        if lock_rc != 0 {
            return Err(AppError::Media(format!(
                "锁定 SCK CVPixelBuffer 失败：status={lock_rc}"
            )));
        }

        let copy_res = self.copy_locked_frame(image_buffer, width, height, pixel_format_fourcc);

        // SAFETY: 与上方成功 `cv_pixel_buffer_lock_base_address` 配对解锁。
        unsafe {
            cv_pixel_buffer_unlock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
        }

        let (pixel_format, stride, data) = copy_res?;
        Ok(CapturedFrame {
            display_id: self.selected_display_id,
            width,
            height,
            stride,
            pixel_format,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        })
    }

    /// 按像素格式拷贝已锁定的 ScreenCaptureKit `CVPixelBuffer` 到 `FrameBufferPool` 复用内存。
    fn copy_locked_frame(
        &self,
        image_buffer: *mut c_void,
        width: u32,
        height: u32,
        pixel_format_fourcc: u32,
    ) -> Result<(PixelFormat, u32, Vec<u8>), AppError> {
        match pixel_format_fourcc {
            K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
                // SAFETY: `image_buffer` 已由调用方锁定只读基址。
                let base = unsafe { cv_pixel_buffer_get_base_address(image_buffer) };
                let src_stride = unsafe { cv_pixel_buffer_get_bytes_per_row(image_buffer) };
                let dst_stride = width
                    .checked_mul(4)
                    .ok_or_else(|| AppError::Media("SCK BGRA 行宽溢出".to_owned()))?;
                let row_bytes = dst_stride as usize;
                let total_bytes = row_bytes
                    .checked_mul(height as usize)
                    .ok_or_else(|| AppError::Media("SCK BGRA 帧尺寸溢出".to_owned()))?;
                if base.is_null() || src_stride < row_bytes {
                    return Err(AppError::Media(
                        "SCK BGRA CVPixelBuffer 指针或步长异常".to_owned(),
                    ));
                }
                let mut pooled = self.pool.acquire_sized(total_bytes);
                // SAFETY: 源缓冲区至少有 `src_stride * height` 可读字节。
                let src = unsafe {
                    std::slice::from_raw_parts(
                        base.cast::<u8>(),
                        src_stride.saturating_mul(height as usize),
                    )
                };
                let dst = pooled.as_vec_mut();
                for row in 0..height as usize {
                    dst[row * row_bytes..(row + 1) * row_bytes]
                        .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
                }
                Ok((PixelFormat::Bgra8, dst_stride, pooled.into_vec()))
            }
            K_CV_PIXEL_FORMAT_TYPE_420V | K_CV_PIXEL_FORMAT_TYPE_420F => {
                let data = self.copy_biplanar(image_buffer, width, height, 1)?;
                Ok((PixelFormat::Nv12, width, data))
            }
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
                let data = self.copy_biplanar(image_buffer, width, height, 2)?;
                Ok((PixelFormat::P010, width.saturating_mul(2), data))
            }
            other => Err(AppError::Media(format!(
                "SCK 返回未支持的像素格式 FourCC=0x{other:08X}"
            ))),
        }
    }

    /// 紧凑拷贝双平面 NV12（1B/样）或 P010（2B/样）数据至 `FrameBufferPool` 复用缓冲。
    fn copy_biplanar(
        &self,
        image_buffer: *mut c_void,
        width: u32,
        height: u32,
        bytes_per_sample: usize,
    ) -> Result<Vec<u8>, AppError> {
        let row_bytes = (width as usize).saturating_mul(bytes_per_sample);
        let y_rows = height as usize;
        let uv_rows = y_rows / 2;
        let y_len = row_bytes.saturating_mul(y_rows);
        let uv_len = row_bytes.saturating_mul(uv_rows);

        // SAFETY: `image_buffer` 已由调用方锁定。
        unsafe {
            let y_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 0);
            let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 0);
            let y_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 0);
            let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 1);
            let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 1);
            let uv_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 1);

            if y_ptr.is_null()
                || uv_ptr.is_null()
                || y_stride < row_bytes
                || uv_stride < row_bytes
                || y_plane_h < y_rows
                || uv_plane_h < uv_rows
            {
                return Err(AppError::Media(
                    "SCK 双平面 CVPixelBuffer 几何或步长异常".to_owned(),
                ));
            }

            let mut pooled = self.pool.acquire_sized(y_len + uv_len);
            let dst = pooled.as_vec_mut();
            let (dst_y, dst_uv) = dst.split_at_mut(y_len);
            let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_plane_h);
            for row in 0..y_rows {
                dst_y[row * row_bytes..(row + 1) * row_bytes]
                    .copy_from_slice(&src_y[row * y_stride..row * y_stride + row_bytes]);
            }
            let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_plane_h);
            for row in 0..uv_rows {
                dst_uv[row * row_bytes..(row + 1) * row_bytes]
                    .copy_from_slice(&src_uv[row * uv_stride..row * uv_stride + row_bytes]);
            }
            Ok(pooled.into_vec())
        }
    }
}

impl Drop for MacSckScreenCapturer {
    fn drop(&mut self) {
        self.stop_stream();
    }
}

impl ScreenCapturer for MacSckScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_macos_displays()
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let bindings = collect_mac_display_bindings();
        let target = bindings
            .iter()
            .find(|entry| entry.info.id == display_id)
            .ok_or_else(|| AppError::Media(format!("未找到目标 macOS 显示器 id={display_id}")))?;
        self.selected_display_id = display_id;
        self.target_fps = i32::from(target.info.refresh_hz.clamp(30, 144)).max(DEFAULT_CAPTURE_FPS);
        self.start_stream_for_cg_display(target.cg_display_id)
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.handle.is_null() {
            return Ok(CaptureOutcome::AccessLost);
        }
        let mut res = NativeSckFrameResult::default();
        // SAFETY: `self.handle` 有效，`res` 为栈上有效输出结构体。
        let code = unsafe { nndesk_sck_copy_latest_frame(self.handle, timeout_ms, &mut res) };
        match code {
            1 => {
                let guard = SampleBufferGuard {
                    raw: res.sample_buffer,
                };
                if guard.raw.is_null() || res.width == 0 || res.height == 0 {
                    return Ok(CaptureOutcome::Unchanged);
                }
                let frame = self.readback_sample_buffer(
                    guard.raw,
                    res.width,
                    res.height,
                    res.pixel_format,
                )?;
                Ok(CaptureOutcome::Frame(frame))
            }
            0 => Ok(CaptureOutcome::Unchanged),
            -1 => {
                warn!("ScreenCaptureKit 采集流异常停止，通知管线触发重建（AccessLost）");
                Ok(CaptureOutcome::AccessLost)
            }
            _ => Ok(CaptureOutcome::AccessLost),
        }
    }
}

/// 返回当前 UNIX 微秒时间戳，与 Windows 采集管线时间基准对齐。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
