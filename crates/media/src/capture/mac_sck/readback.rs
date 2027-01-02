//! macOS ScreenCaptureKit 零拷贝 `MetalAreaDownscaler` FFI 封装与 CPU 兼容路径像素池化读回子模块（`mac_sck` 私有子模块）。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};

use crate::{
    codec::mac_vt_ffi::{
        K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
        K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444F,
        K_CV_PIXEL_FORMAT_TYPE_444V, K_CV_PIXEL_FORMAT_TYPE_P010_FULL,
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, SendCvPixelBuffer, cv_pixel_buffer_get_base_address,
        cv_pixel_buffer_get_base_address_of_plane, cv_pixel_buffer_get_bytes_per_row,
        cv_pixel_buffer_get_bytes_per_row_of_plane, cv_pixel_buffer_get_height_of_plane,
        cv_pixel_buffer_lock_base_address, cv_pixel_buffer_unlock_base_address,
    },
    frame_pool::FrameBufferPool,
};

unsafe extern "C" {
    fn nndesk_metal_scaler_create() -> *mut c_void;
    fn nndesk_metal_scaler_scale_420v(
        handle: *mut c_void,
        src_pixel_buffer: *mut c_void,
        dst_width: u32,
        dst_height: u32,
        grid_taps: i32,
    ) -> *mut c_void;
    fn nndesk_metal_scaler_destroy(handle: *mut c_void);
}

/// Metal GPU 双平面面积平均（Area-Average）缩小器 RAII 封装。
pub(super) struct MetalAreaDownscaler {
    raw: *mut c_void,
}

// SAFETY: `NNDeskMetalAreaDownscaler` 内部使用 `NSLock` 串行化命令编码与缓冲池分配，可跨线程安全持有。
unsafe impl Send for MetalAreaDownscaler {}

impl MetalAreaDownscaler {
    /// 尝试初始化 Metal 缩小器（无可用 Metal 设备时返回 `None` 优雅退回原生尺寸或 SCK 缩放）。
    pub(super) fn try_new() -> Option<Self> {
        // SAFETY: C ABI 创建函数失败返回空指针，成功返回 `+1` 桥接对象。
        let raw = unsafe { nndesk_metal_scaler_create() };
        (!raw.is_null()).then_some(Self { raw })
    }

    /// 在 GPU 上将源 `420v`/`420f` `IOSurface` 按面积平均缩小至 `(dst_w, dst_h)`，返回独立 `+1` `SendCvPixelBuffer`。
    pub(super) fn scale_420v(
        &self,
        src: &SendCvPixelBuffer,
        dst_w: u32,
        dst_h: u32,
        grid_taps: i32,
    ) -> Option<SendCvPixelBuffer> {
        // SAFETY: `self.raw` 与 `src.as_raw()` 均有效，成功返回已 `+1` 持有的 `CVPixelBufferRef`。
        let out_ptr = unsafe {
            nndesk_metal_scaler_scale_420v(self.raw, src.as_raw(), dst_w, dst_h, grid_taps)
        };
        SendCvPixelBuffer::from_owned(out_ptr)
    }
}

impl Drop for MetalAreaDownscaler {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: 与 `nndesk_metal_scaler_create` 配对释放。
            unsafe { nndesk_metal_scaler_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// 锁定 `MacZeroCopyFrame` 的 `CVPixelBuffer` 并读回至 `FrameBufferPool` 构造通用 `CapturedFrame`（仅用于非零拷贝 `ScreenCapturer` 兼容端口）。
pub(super) fn readback_pixel_buffer_to_captured_frame(
    pool: &FrameBufferPool,
    zc: super::MacZeroCopyFrame,
) -> Result<CapturedFrame, AppError> {
    let raw = zc.pixel_buffer.as_raw();
    // SAFETY: 只读锁定并在任意退出路径配对解锁。
    let lock_rc =
        unsafe { cv_pixel_buffer_lock_base_address(raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if lock_rc != 0 {
        return Err(AppError::Media(format!(
            "锁定 SCK CVPixelBuffer 失败：status={lock_rc}"
        )));
    }

    let copy_res = copy_locked_planes(pool, raw, zc.width, zc.height, zc.pixel_format_fourcc);

    // SAFETY: 与上方成功 `cv_pixel_buffer_lock_base_address` 配对解锁。
    unsafe { cv_pixel_buffer_unlock_base_address(raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };

    let (pixel_format, stride, data) = copy_res?;
    Ok(CapturedFrame {
        display_id: zc.display_id,
        width: zc.width,
        height: zc.height,
        stride,
        pixel_format,
        capture_timestamp_us: zc.capture_timestamp_us,
        dirty_rects: Vec::new(),
        data,
        cursor: zc.cursor,
    })
}

/// 按像素格式将已锁定的 `CVPixelBuffer`（`BGRA` / `420v` / `444v` / `P010`）拷贝至 `FrameBufferPool`。
fn copy_locked_planes(
    pool: &FrameBufferPool,
    image_buffer: *mut c_void,
    width: u32,
    height: u32,
    fourcc: u32,
) -> Result<(PixelFormat, u32, Vec<u8>), AppError> {
    match fourcc {
        K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
            // SAFETY: `image_buffer` 已由调用方只读锁定。
            let base = unsafe { cv_pixel_buffer_get_base_address(image_buffer) };
            // SAFETY: 同上。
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
            let mut pooled = pool.acquire_sized(total_bytes);
            // SAFETY: 源缓冲区至少含 `src_stride * height` 可读字节。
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
            let data = copy_biplanar_420_or_p010(pool, image_buffer, width, height, 1)?;
            Ok((PixelFormat::Nv12, width, data))
        }
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
            let data = copy_biplanar_420_or_p010(pool, image_buffer, width, height, 2)?;
            Ok((PixelFormat::P010, width.saturating_mul(2), data))
        }
        K_CV_PIXEL_FORMAT_TYPE_444V | K_CV_PIXEL_FORMAT_TYPE_444F => {
            let data = copy_biplanar_444_to_planar(pool, image_buffer, width, height)?;
            Ok((PixelFormat::Yuv444, width, data))
        }
        other => Err(AppError::Media(format!(
            "SCK 返回未支持的像素格式 FourCC=0x{other:08X}"
        ))),
    }
}

/// 紧凑拷贝双平面 `420v`（1B/样）或 `P010`（2B/样）数据至 `FrameBufferPool`。
fn copy_biplanar_420_or_p010(
    pool: &FrameBufferPool,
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
        let mut pooled = pool.acquire_sized(y_len + uv_len);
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

/// 将双平面 `444v`（Plane 0=`Y`，Plane 1=交错 `CbCr`）解交织拷贝为连续三平面 `Y + U + V`。
fn copy_biplanar_444_to_planar(
    pool: &FrameBufferPool,
    image_buffer: *mut c_void,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, AppError> {
    let w = width as usize;
    let h = height as usize;
    let plane_len = w.saturating_mul(h);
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
            || y_stride < w
            || uv_stride < w.saturating_mul(2)
            || y_plane_h < h
            || uv_plane_h < h
        {
            return Err(AppError::Media(
                "SCK 444v CVPixelBuffer 几何或步长异常".to_owned(),
            ));
        }
        let mut pooled = pool.acquire_sized(plane_len.saturating_mul(3));
        let dst = pooled.as_vec_mut();
        let (dst_y, rest) = dst.split_at_mut(plane_len);
        let (dst_u, dst_v) = rest.split_at_mut(plane_len);
        let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_plane_h);
        let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_plane_h);
        for row in 0..h {
            dst_y[row * w..(row + 1) * w]
                .copy_from_slice(&src_y[row * y_stride..row * y_stride + w]);
            let uv_row = &src_uv[row * uv_stride..row * uv_stride + w * 2];
            let u_out = &mut dst_u[row * w..(row + 1) * w];
            let v_out = &mut dst_v[row * w..(row + 1) * w];
            for col in 0..w {
                u_out[col] = uv_row[col * 2];
                v_out[col] = uv_row[col * 2 + 1];
            }
        }
        Ok(pooled.into_vec())
    }
}
