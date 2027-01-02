//! macOS CoreVideo `CVPixelBuffer` 像素缓冲封装与解码输出色彩转换模块（从 `mac_vt_ffi.rs` 独立拆分）：
//! 同时覆盖编码输入（`420v` / `P010` / `444v` 双平面 4:4:4）与解码输出（`420v` / `444v` / `P010` / `BGRA` -> `BGRA8`），
//! 全部复用外部暂存缓冲以保持稳态零堆分配。
//!
//! @author kongweiguang

use std::ptr;

use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};

use super::{
    CfDictBuilder, CfRef, CfTypeRef, CvPixelBufferRef, K_CF_ALLOCATOR_DEFAULT,
    K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
    K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444F,
    K_CV_PIXEL_FORMAT_TYPE_444V, K_CV_PIXEL_FORMAT_TYPE_P010_FULL,
    K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, cv_pixel_buffer_create, cv_pixel_buffer_get_base_address,
    cv_pixel_buffer_get_base_address_of_plane, cv_pixel_buffer_get_bytes_per_row,
    cv_pixel_buffer_get_bytes_per_row_of_plane, cv_pixel_buffer_get_height,
    cv_pixel_buffer_get_height_of_plane, cv_pixel_buffer_get_pixel_format_type,
    cv_pixel_buffer_get_width, cv_pixel_buffer_lock_base_address,
    cv_pixel_buffer_unlock_base_address,
};
use crate::color::{
    ColorSpace, I420Layout, Nv12Layout, P010Layout, Yuv444Layout, bgra_to_nv12_into,
    bgra_to_yuv444_into, i420_to_nv12_into, nv12_planes_to_bgra_into_with_scratch,
    p010_to_bgra_into, yuv444_to_bgra_into,
};

/// 解码输出像素转换可复用暂存缓冲集合（由 `MacVtDecoder` 堆稳定持有，跨帧零重分配）。
#[derive(Default)]
pub struct VtDecodeScratchBuffers {
    pub uv_scratch: Vec<u8>,
    pub yuv444_scratch: Vec<u8>,
    pub p010_scratch: Vec<u8>,
    pub p010_u16_scratch: Vec<u16>,
}

/// 将 CPU 采集帧（BGRA / NV12 / I420 / YUV444 / P010）封装到 `IOSurface` 支撑的 `CVPixelBuffer` 供 VideoToolbox 编码：
/// - `expect_444 = true` 时封装为双平面 `444v`（Plane 0 为 `Y`，Plane 1 为全分辨率交错 `CbCr`）；
/// - `expect_10bit = true` 且输入为 `P010` 时封装为 `x420`；其余封装为 `420v`。
pub fn create_pixel_buffer_from_frame(
    frame: &CapturedFrame,
    expect_10bit: bool,
    expect_444: bool,
    yuv_scratch: &mut Vec<u8>,
) -> Result<CfRef, AppError> {
    let width = frame.width;
    let height = frame.height;
    if width == 0
        || height == 0
        || (!expect_444 && (!width.is_multiple_of(2) || !height.is_multiple_of(2)))
    {
        return Err(AppError::Media(format!(
            "VideoToolbox 输入帧分辨率非法（expect_444={expect_444}）：{width}x{height}"
        )));
    }

    let use_p010 = expect_10bit && frame.pixel_format == PixelFormat::P010;
    let cv_format = if use_p010 {
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
    } else if expect_444 {
        K_CV_PIXEL_FORMAT_TYPE_444V
    } else {
        K_CV_PIXEL_FORMAT_TYPE_420V
    };

    let pb = allocate_iosurface_pixel_buffer(width, height, cv_format)?;
    // SAFETY: 锁定 `CVPixelBuffer` 写入平面并在任意退出分支配对解锁。
    let lock_st = unsafe { cv_pixel_buffer_lock_base_address(pb.as_mut_ptr(), 0) };
    if lock_st != 0 {
        return Err(AppError::Media(format!(
            "CVPixelBufferLockBaseAddress 失败：status={lock_st}"
        )));
    }

    let fill_res = if expect_444 && !use_p010 {
        fill_locked_444v_planes(pb.as_mut_ptr(), frame, yuv_scratch)
    } else {
        fill_locked_420_or_p010_planes(pb.as_mut_ptr(), frame, use_p010, yuv_scratch)
    };

    // SAFETY: 与上方成功 `cv_pixel_buffer_lock_base_address` 配对解锁。
    unsafe { cv_pixel_buffer_unlock_base_address(pb.as_mut_ptr(), 0) };
    fill_res?;
    Ok(pb)
}

/// 创建带 `kCVPixelBufferIOSurfacePropertiesKey` 字典的硬件兼容 `CVPixelBuffer`。
fn allocate_iosurface_pixel_buffer(
    width: u32,
    height: u32,
    cv_format: u32,
) -> Result<CfRef, AppError> {
    let io_surface = CfDictBuilder::new(0)?;
    let mut attrs = CfDictBuilder::new(1)?;
    // SAFETY: 系统静态键常量只读访问。
    let io_key = unsafe { K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY };
    attrs.set_raw(io_key, io_surface.as_dict());
    drop(io_surface);

    let mut pb_raw: CvPixelBufferRef = ptr::null_mut();
    // SAFETY: 输出指针有效，返回对象由 `CfRef` 接管释放。
    let status = unsafe {
        cv_pixel_buffer_create(
            K_CF_ALLOCATOR_DEFAULT,
            width as usize,
            height as usize,
            cv_format,
            attrs.as_dict(),
            &mut pb_raw,
        )
    };
    if status != 0 || pb_raw.is_null() {
        return Err(AppError::Media(format!(
            "CVPixelBufferCreate 失败：status={status}, fmt=0x{cv_format:08X}, {width}x{height}"
        )));
    }
    CfRef::from_owned(pb_raw as CfTypeRef)
        .ok_or_else(|| AppError::Media("CVPixelBufferCreate 返回空句柄".to_owned()))
}

/// 将 `Yuv444` 或 `Bgra8` 帧写入已锁定的 `444v` 双平面（Plane 0: `Y`，Plane 1: 交错 `CbCr` `width*2` 字节/行）。
fn fill_locked_444v_planes(
    pb: CvPixelBufferRef,
    frame: &CapturedFrame,
    yuv_scratch: &mut Vec<u8>,
) -> Result<(), AppError> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let layout = Yuv444Layout::packed(frame.width, frame.height)?;
    let planar: &[u8] = match frame.pixel_format {
        PixelFormat::Yuv444 => {
            if frame.data.len() < layout.total_len {
                return Err(AppError::Media("YUV444 输入缓冲长度不足".to_owned()));
            }
            &frame.data
        }
        PixelFormat::Bgra8 => {
            bgra_to_yuv444_into(
                &frame.data,
                frame.stride,
                layout,
                ColorSpace::Bt709Limited,
                yuv_scratch,
            )?;
            yuv_scratch.as_slice()
        }
        other => {
            return Err(AppError::Media(format!(
                "VideoToolbox 4:4:4 编码暂不支持从 {other:?} 直接转换"
            )));
        }
    };

    let (src_y, rest) = planar.split_at(layout.y_len);
    let (src_u, src_v) = rest.split_at(layout.u_len);
    // SAFETY: `pb` 已锁定可写，严格校验两平面指针与行步长边界。
    unsafe {
        let dst_y_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 0);
        let dst_y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0);
        let dst_uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 1);
        let dst_uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1);
        if dst_y_ptr.is_null() || dst_uv_ptr.is_null() || dst_y_stride < w || dst_uv_stride < w * 2
        {
            return Err(AppError::Media(
                "444v CVPixelBuffer 平面步长异常".to_owned(),
            ));
        }
        let dst_y = std::slice::from_raw_parts_mut(dst_y_ptr.cast::<u8>(), dst_y_stride * h);
        let dst_uv = std::slice::from_raw_parts_mut(dst_uv_ptr.cast::<u8>(), dst_uv_stride * h);
        for row in 0..h {
            dst_y[row * dst_y_stride..row * dst_y_stride + w]
                .copy_from_slice(&src_y[row * w..(row + 1) * w]);
            let u_row = &src_u[row * w..(row + 1) * w];
            let v_row = &src_v[row * w..(row + 1) * w];
            let uv_out = &mut dst_uv[row * dst_uv_stride..row * dst_uv_stride + w * 2];
            for col in 0..w {
                uv_out[col * 2] = u_row[col];
                uv_out[col * 2 + 1] = v_row[col];
            }
        }
    }
    Ok(())
}

/// 将 `Nv12` / `P010` / `Bgra8` / `I420` 帧填充至已锁定的 `420v` 或 `x420` 双平面缓冲。
fn fill_locked_420_or_p010_planes(
    pb: CvPixelBufferRef,
    frame: &CapturedFrame,
    use_p010: bool,
    nv12_scratch: &mut Vec<u8>,
) -> Result<(), AppError> {
    let width = frame.width;
    let height = frame.height;
    let src_bytes: &[u8] = if use_p010 {
        &frame.data
    } else {
        match frame.pixel_format {
            PixelFormat::Nv12 => &frame.data,
            PixelFormat::Bgra8 => {
                let layout = Nv12Layout::packed(width, height)?;
                bgra_to_nv12_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    ColorSpace::Bt709Limited,
                    nv12_scratch,
                )?;
                nv12_scratch.as_slice()
            }
            PixelFormat::I420 => {
                let src_layout = I420Layout::packed(width, height)?;
                let dst_layout = Nv12Layout::packed(width, height)?;
                i420_to_nv12_into(&frame.data, src_layout, dst_layout, nv12_scratch)?;
                nv12_scratch.as_slice()
            }
            other => {
                return Err(AppError::Media(format!(
                    "VideoToolbox 4:2:0 编码器暂不支持输入 {other:?}"
                )));
            }
        }
    };

    let row_bytes = if use_p010 {
        (width as usize) * 2
    } else {
        width as usize
    };
    let src_stride = match frame.pixel_format {
        PixelFormat::Nv12 | PixelFormat::P010 => (frame.stride as usize).max(row_bytes),
        _ => row_bytes,
    };
    let y_rows = height as usize;
    let uv_rows = y_rows / 2;
    let src_y_len = src_stride
        .checked_mul(y_rows)
        .ok_or_else(|| AppError::Media("源帧 Y 平面尺寸溢出".to_owned()))?;
    let src_uv_len = src_stride
        .checked_mul(uv_rows)
        .ok_or_else(|| AppError::Media("源帧 UV 平面尺寸溢出".to_owned()))?;
    if src_bytes.len() < src_y_len.saturating_add(src_uv_len) {
        return Err(AppError::Media("源帧双平面数据不足".to_owned()));
    }

    // SAFETY: `pb` 已锁定可写，源切片边界已在上方完成校验。
    unsafe {
        let dst_y_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 0);
        let dst_y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0);
        let dst_uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 1);
        let dst_uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1);
        if dst_y_ptr.is_null()
            || dst_uv_ptr.is_null()
            || dst_y_stride < row_bytes
            || dst_uv_stride < row_bytes
        {
            return Err(AppError::Media(
                "CVPixelBuffer 双平面指针或步长异常".to_owned(),
            ));
        }
        let (src_y, src_uv) = src_bytes.split_at(src_y_len);
        let dst_y = std::slice::from_raw_parts_mut(dst_y_ptr.cast::<u8>(), dst_y_stride * y_rows);
        for row in 0..y_rows {
            dst_y[row * dst_y_stride..row * dst_y_stride + row_bytes]
                .copy_from_slice(&src_y[row * src_stride..row * src_stride + row_bytes]);
        }
        let dst_uv =
            std::slice::from_raw_parts_mut(dst_uv_ptr.cast::<u8>(), dst_uv_stride * uv_rows);
        for row in 0..uv_rows {
            dst_uv[row * dst_uv_stride..row * dst_uv_stride + row_bytes]
                .copy_from_slice(&src_uv[row * src_stride..row * src_stride + row_bytes]);
        }
    }
    Ok(())
}

/// 将已锁定的解码输出 `CVPixelBuffer`（`420v`/`420f`、`444v`/`444f`、`x420`/`xf20` 或 `32BGRA`）
/// 转换为紧凑 `BGRA8` 缓冲并返回 `(width, height)`。
///
/// # Safety
/// 调用方须保证 `pixel_buffer` 为有效且已通过 `CVPixelBufferLockBaseAddress(..., ReadOnly)` 锁定的对象。
pub unsafe fn convert_decoded_pixel_buffer_to_bgra(
    pixel_buffer: CvPixelBufferRef,
    scratch: &mut VtDecodeScratchBuffers,
    dst_bgra: &mut Vec<u8>,
) -> Result<(u32, u32), AppError> {
    // SAFETY: 调用方已以只读模式成功锁定 `pixel_buffer`。
    unsafe {
        let width = cv_pixel_buffer_get_width(pixel_buffer) as u32;
        let height = cv_pixel_buffer_get_height(pixel_buffer) as u32;
        let format = cv_pixel_buffer_get_pixel_format_type(pixel_buffer);
        let bgra_stride = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("BGRA 步长溢出".to_owned()))?;

        match format {
            K_CV_PIXEL_FORMAT_TYPE_420V | K_CV_PIXEL_FORMAT_TYPE_420F => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "NV12 CVPixelBuffer 平面指针为空".to_owned(),
                    ));
                }
                let layout = Nv12Layout::with_strides(width, height, y_stride, uv_stride)?;
                let y_slice = std::slice::from_raw_parts(
                    y_ptr.cast::<u8>(),
                    (y_stride as usize).saturating_mul(y_rows),
                );
                let uv_slice = std::slice::from_raw_parts(
                    uv_ptr.cast::<u8>(),
                    (uv_stride as usize).saturating_mul(uv_rows),
                );
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_420F {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                nv12_planes_to_bgra_into_with_scratch(
                    y_slice,
                    uv_slice,
                    layout,
                    cs,
                    bgra_stride,
                    &mut scratch.uv_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_444V | K_CV_PIXEL_FORMAT_TYPE_444F => {
                convert_444_biplanar_to_bgra(
                    pixel_buffer,
                    width,
                    height,
                    bgra_stride,
                    format == K_CV_PIXEL_FORMAT_TYPE_444F,
                    &mut scratch.yuv444_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "P010 CVPixelBuffer 平面指针为空".to_owned(),
                    ));
                }
                let layout = P010Layout::with_byte_strides(width, height, y_stride, uv_stride)?;
                if (y_stride as usize).saturating_mul(y_rows) < layout.y_len
                    || (uv_stride as usize).saturating_mul(uv_rows) < layout.uv_len
                {
                    return Err(AppError::Media(
                        "P010 CVPixelBuffer 平面长度不足".to_owned(),
                    ));
                }
                scratch.p010_scratch.clear();
                scratch.p010_scratch.reserve(layout.total_len);
                scratch
                    .p010_scratch
                    .extend_from_slice(std::slice::from_raw_parts(
                        y_ptr.cast::<u8>(),
                        layout.y_len,
                    ));
                scratch
                    .p010_scratch
                    .extend_from_slice(std::slice::from_raw_parts(
                        uv_ptr.cast::<u8>(),
                        layout.uv_len,
                    ));
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_P010_FULL {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                p010_to_bgra_into(
                    &scratch.p010_scratch,
                    layout,
                    cs,
                    bgra_stride,
                    &mut scratch.p010_u16_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
                let base = cv_pixel_buffer_get_base_address(pixel_buffer);
                let src_stride = cv_pixel_buffer_get_bytes_per_row(pixel_buffer);
                let row_bytes = bgra_stride as usize;
                if base.is_null() || src_stride < row_bytes {
                    return Err(AppError::Media(
                        "BGRA CVPixelBuffer 指针或步长异常".to_owned(),
                    ));
                }
                let src = std::slice::from_raw_parts(
                    base.cast::<u8>(),
                    src_stride.saturating_mul(height as usize),
                );
                let dst_len = row_bytes.saturating_mul(height as usize);
                if dst_bgra.len() != dst_len {
                    dst_bgra.resize(dst_len, 0);
                }
                for row in 0..height as usize {
                    dst_bgra[row * row_bytes..(row + 1) * row_bytes]
                        .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
                }
                Ok((width, height))
            }
            other => Err(AppError::Media(format!(
                "VideoToolbox 解码输出了未支持的像素格式 FourCC=0x{other:08X}"
            ))),
        }
    }
}

/// 将双平面 4:4:4（`444v` / `444f`）解交织至复用暂存区并通过 SIMD `yuv444_to_bgra_into` 转换为 `BGRA8`。
unsafe fn convert_444_biplanar_to_bgra(
    pixel_buffer: CvPixelBufferRef,
    width: u32,
    height: u32,
    bgra_stride: u32,
    is_full_range: bool,
    yuv444_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let w = width as usize;
    let h = height as usize;
    // SAFETY: 调用方已只读锁定 `pixel_buffer`。
    unsafe {
        let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
        let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
        let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0);
        let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1);
        let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
        let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
        if y_ptr.is_null()
            || uv_ptr.is_null()
            || y_stride < w
            || uv_stride < w.saturating_mul(2)
            || y_rows < h
            || uv_rows < h
        {
            return Err(AppError::Media(
                "444v/444f CVPixelBuffer 几何或步长异常".to_owned(),
            ));
        }
        let layout = Yuv444Layout::packed(width, height)?;
        if yuv444_scratch.len() != layout.total_len {
            yuv444_scratch.resize(layout.total_len, 0);
        }
        let (dst_y, rest) = yuv444_scratch.split_at_mut(layout.y_len);
        let (dst_u, dst_v) = rest.split_at_mut(layout.u_len);
        let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_rows);
        let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_rows);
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
        let cs = if is_full_range {
            ColorSpace::Bt709Full
        } else {
            ColorSpace::Bt709Limited
        };
        yuv444_to_bgra_into(yuv444_scratch, layout, cs, bgra_stride, dst_bgra)
    }
}
