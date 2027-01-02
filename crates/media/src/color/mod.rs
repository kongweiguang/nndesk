//! 基于 `yuvutils-rs` 的高性能 SIMD 色彩空间转换（BGRA ↔ NV12 / I420 / YUV444），
//! 严格校验步长（stride）与 BT.709 矩阵/范围，避免远控桌面偏色与小字发虚。
//!
//! @author kongweiguang

pub mod high_fidelity;
pub mod layout;

use nndesk_session_core::AppError;
use yuvutils_rs::{
    BufferStoreMut, YuvBiPlanarImage, YuvBiPlanarImageMut, YuvConversionMode, YuvPlanarImage,
    YuvPlanarImageMut, bgra_to_yuv_nv12, bgra_to_yuv420, bgra_to_yuv444, yuv_nv12_to_bgra,
    yuv420_to_bgra, yuv444_to_bgra,
};

pub use high_fidelity::{AyuvLayout, P010Layout, ayuv_to_bgra_into, p010_to_bgra_into};
pub use layout::{ColorSpace, I420Layout, Nv12Layout, Yuv444Layout};
use layout::{validate_bgra_slice, validate_bgra_stride};

/// 将 BGRA8 画面通过 SIMD 转换为连续存储的 NV12（Y + 交错 UV）缓冲区，复用目标 `dst_nv12` 零额外分配。
/// 兼容任意对齐行步长（当 `uv_stride > width` 时自动规避 `yuvutils-rs 0.8.3` 的交错色度长度强校验限制）。
pub fn bgra_to_nv12_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: Nv12Layout,
    color_space: ColorSpace,
    dst_nv12: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_nv12.resize(layout.total_len, 0);
    let (y_plane, uv_plane) = dst_nv12.split_at_mut(layout.y_len);
    let (matrix, range) = color_space.to_yuvutils();

    if layout.uv_stride == layout.width {
        let mut target = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y_plane),
            y_stride: layout.y_stride,
            uv_plane: BufferStoreMut::Borrowed(&mut uv_plane[..layout.uv_len]),
            uv_stride: layout.uv_stride,
            width: layout.width,
            height: layout.height,
        };
        bgra_to_yuv_nv12(
            &mut target,
            bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("BGRA -> NV12 色彩转换失败：{err}")))
    } else {
        let chroma_h = (layout.height / 2) as usize;
        let width_usize = layout.width as usize;
        let mut uv_compact = vec![0u8; width_usize * chroma_h];
        let mut target = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y_plane),
            y_stride: layout.y_stride,
            uv_plane: BufferStoreMut::Borrowed(&mut uv_compact),
            uv_stride: layout.width,
            width: layout.width,
            height: layout.height,
        };
        bgra_to_yuv_nv12(
            &mut target,
            bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("BGRA -> NV12 色彩转换失败：{err}")))?;
        let dst_stride = layout.uv_stride as usize;
        for row in 0..chroma_h {
            uv_plane[row * dst_stride..row * dst_stride + width_usize]
                .copy_from_slice(&uv_compact[row * width_usize..(row + 1) * width_usize]);
        }
        Ok(())
    }
}

/// 将 NV12（独立或连续 Y / UV 平面）通过 SIMD 转换为 BGRA8 缓冲区，支持任意对齐行步长，
/// 并复用调用方传入的 `uv_scratch` 与 `dst_bgra` 容量消除每帧对齐 UV 重排堆分配与重复清零开销。
///
/// 设计说明与权衡：
/// - 当 `layout.uv_stride != layout.width`（如 macOS IOSurface 64B 对齐或 D3D11 256B 对齐步长）时，
///   使用调用方复用的 `uv_scratch` 暂存紧凑 UV 平面，稳态下实现零堆分配；
/// - 若 `dst_bgra.len() == dst_len`（如缓冲池保留已初始化长度复用），跳过整帧 `resize` 填零写穿，零 `unsafe` 实现最高吞吐。
pub fn nv12_planes_to_bgra_into_with_scratch(
    y_plane: &[u8],
    uv_plane: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    uv_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if y_plane.len() < layout.y_len || uv_plane.len() < layout.uv_len {
        return Err(AppError::Media(format!(
            "NV12 平面长度不足：y={} (期望>={}), uv={} (期望>={})",
            y_plane.len(),
            layout.y_len,
            uv_plane.len(),
            layout.uv_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    if dst_bgra.len() != dst_len {
        dst_bgra.resize(dst_len, 0);
    }
    let (matrix, range) = color_space.to_yuvutils();

    if layout.uv_stride == layout.width {
        let image = YuvBiPlanarImage {
            y_plane: &y_plane[..layout.y_len],
            y_stride: layout.y_stride,
            uv_plane: &uv_plane[..layout.uv_len],
            uv_stride: layout.uv_stride,
            width: layout.width,
            height: layout.height,
        };
        yuv_nv12_to_bgra(
            &image,
            dst_bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("NV12 -> BGRA 色彩转换失败：{err}")))
    } else {
        let chroma_h = (layout.height / 2) as usize;
        let width_usize = layout.width as usize;
        let src_stride = layout.uv_stride as usize;
        let compact_len = width_usize.saturating_mul(chroma_h);
        if uv_scratch.len() != compact_len {
            uv_scratch.resize(compact_len, 0);
        }
        for row in 0..chroma_h {
            uv_scratch[row * width_usize..(row + 1) * width_usize]
                .copy_from_slice(&uv_plane[row * src_stride..row * src_stride + width_usize]);
        }
        let image = YuvBiPlanarImage {
            y_plane: &y_plane[..layout.y_len],
            y_stride: layout.y_stride,
            uv_plane: &uv_scratch[..compact_len],
            uv_stride: layout.width,
            width: layout.width,
            height: layout.height,
        };
        yuv_nv12_to_bgra(
            &image,
            dst_bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("NV12 -> BGRA 色彩转换失败：{err}")))
    }
}

/// 将 NV12（独立或连续 Y / UV 平面）通过 SIMD 转换为 BGRA8 缓冲区，支持任意对齐行步长。
pub fn nv12_planes_to_bgra_into(
    y_plane: &[u8],
    uv_plane: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let mut uv_scratch = Vec::new();
    nv12_planes_to_bgra_into_with_scratch(
        y_plane,
        uv_plane,
        layout,
        color_space,
        bgra_stride,
        &mut uv_scratch,
        dst_bgra,
    )
}

/// 将连续存储的 NV12 缓冲区转换为 BGRA8。
pub fn nv12_to_bgra_into(
    nv12: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if nv12.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "NV12 缓冲区长度不足：实际 {}，期望至少 {}",
            nv12.len(),
            layout.total_len
        )));
    }
    let (y_plane, uv_plane) = nv12.split_at(layout.y_len);
    nv12_planes_to_bgra_into(
        y_plane,
        &uv_plane[..layout.uv_len],
        layout,
        color_space,
        bgra_stride,
        dst_bgra,
    )
}

/// 将 BGRA8 通过 SIMD 转换为连续存储的 I420（Y + U + V），供 OpenH264 软编码直接消费。
pub fn bgra_to_i420_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: I420Layout,
    color_space: ColorSpace,
    dst_i420: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_i420.resize(layout.total_len, 0);
    let (y_plane, rest) = dst_i420.split_at_mut(layout.y_len);
    let (u_plane, v_plane) = rest.split_at_mut(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let mut target = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: layout.y_stride,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: layout.u_stride,
        v_plane: BufferStoreMut::Borrowed(&mut v_plane[..layout.v_len]),
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    bgra_to_yuv420(
        &mut target,
        bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("BGRA -> I420 色彩转换失败：{err}")))
}

/// 将三平面 I420（允许任意独立步长，如 OpenH264 解码输出）通过 SIMD 转换为 BGRA8。
pub fn i420_planes_to_bgra_into(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    layout: I420Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if y_plane.len() < layout.y_len || u_plane.len() < layout.u_len || v_plane.len() < layout.v_len
    {
        return Err(AppError::Media(format!(
            "I420 平面长度不足：y={}/{}, u={}/{}, v={}/{}",
            y_plane.len(),
            layout.y_len,
            u_plane.len(),
            layout.u_len,
            v_plane.len(),
            layout.v_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);
    let (matrix, range) = color_space.to_yuvutils();
    let image = YuvPlanarImage {
        y_plane: &y_plane[..layout.y_len],
        y_stride: layout.y_stride,
        u_plane: &u_plane[..layout.u_len],
        u_stride: layout.u_stride,
        v_plane: &v_plane[..layout.v_len],
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    yuv420_to_bgra(&image, dst_bgra, bgra_stride, range, matrix)
        .map_err(|err| AppError::Media(format!("I420 -> BGRA 色彩转换失败：{err}")))
}

/// 将连续存储的 I420 缓冲区转换为 BGRA8。
pub fn i420_to_bgra_into(
    i420: &[u8],
    layout: I420Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if i420.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "I420 缓冲区长度不足：实际 {}，期望至少 {}",
            i420.len(),
            layout.total_len
        )));
    }
    let (y_plane, rest) = i420.split_at(layout.y_len);
    let (u_plane, v_plane) = rest.split_at(layout.u_len);
    i420_planes_to_bgra_into(
        y_plane,
        u_plane,
        &v_plane[..layout.v_len],
        layout,
        color_space,
        bgra_stride,
        dst_bgra,
    )
}

/// 将 BGRA8 通过 SIMD 转换为全色度 YUV444（Y + U + V），杜绝代码与文档红蓝文字发糊。
pub fn bgra_to_yuv444_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: Yuv444Layout,
    color_space: ColorSpace,
    dst_yuv444: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_yuv444.resize(layout.total_len, 0);
    let (y_plane, rest) = dst_yuv444.split_at_mut(layout.y_len);
    let (u_plane, v_plane) = rest.split_at_mut(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let mut target = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: layout.y_stride,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: layout.u_stride,
        v_plane: BufferStoreMut::Borrowed(&mut v_plane[..layout.v_len]),
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    bgra_to_yuv444(
        &mut target,
        bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("BGRA -> YUV444 色彩转换失败：{err}")))
}

/// 将连续存储的 YUV444 三平面通过 SIMD 转换为 BGRA8。
pub fn yuv444_to_bgra_into(
    yuv444: &[u8],
    layout: Yuv444Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if yuv444.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "YUV444 缓冲区长度不足：实际 {}，期望至少 {}",
            yuv444.len(),
            layout.total_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);
    let (y_plane, rest) = yuv444.split_at(layout.y_len);
    let (u_plane, v_plane) = rest.split_at(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let image = YuvPlanarImage {
        y_plane,
        y_stride: layout.y_stride,
        u_plane,
        u_stride: layout.u_stride,
        v_plane: &v_plane[..layout.v_len],
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    yuv444_to_bgra(&image, dst_bgra, bgra_stride, range, matrix)
        .map_err(|err| AppError::Media(format!("YUV444 -> BGRA 色彩转换失败：{err}")))
}

/// 将连续存储的 NV12 拆分为连续存储的 I420（无色度重采样损失），用于 NV12 采集源送入 OpenH264。
pub fn nv12_to_i420_into(
    nv12: &[u8],
    src_layout: Nv12Layout,
    dst_layout: I420Layout,
    dst_i420: &mut Vec<u8>,
) -> Result<(), AppError> {
    if src_layout.width != dst_layout.width || src_layout.height != dst_layout.height {
        return Err(AppError::Media("NV12 与 I420 尺寸不一致".to_owned()));
    }
    if nv12.len() < src_layout.total_len {
        return Err(AppError::Media("NV12 源缓冲长度不足".to_owned()));
    }
    dst_i420.resize(dst_layout.total_len, 0);
    let (src_y, src_uv) = nv12.split_at(src_layout.y_len);
    let (dst_y, dst_rest) = dst_i420.split_at_mut(dst_layout.y_len);
    let (dst_u, dst_v) = dst_rest.split_at_mut(dst_layout.u_len);

    let width = src_layout.width as usize;
    let height = src_layout.height as usize;
    for row in 0..height {
        let s_off = row * src_layout.y_stride as usize;
        let d_off = row * dst_layout.y_stride as usize;
        dst_y[d_off..d_off + width].copy_from_slice(&src_y[s_off..s_off + width]);
    }
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    for row in 0..chroma_h {
        let s_row = &src_uv[row * src_layout.uv_stride as usize..];
        let u_row = &mut dst_u[row * dst_layout.u_stride as usize..];
        let v_row = &mut dst_v[row * dst_layout.v_stride as usize..];
        for col in 0..chroma_w {
            u_row[col] = s_row[col * 2];
            v_row[col] = s_row[col * 2 + 1];
        }
    }
    Ok(())
}

/// 将连续存储的 I420 交错打包为 NV12，用于将 I420 帧零色偏送入 Windows MF 硬件编码器。
pub fn i420_to_nv12_into(
    i420: &[u8],
    src_layout: I420Layout,
    dst_layout: Nv12Layout,
    dst_nv12: &mut Vec<u8>,
) -> Result<(), AppError> {
    if src_layout.width != dst_layout.width || src_layout.height != dst_layout.height {
        return Err(AppError::Media("I420 与 NV12 尺寸不一致".to_owned()));
    }
    if i420.len() < src_layout.total_len {
        return Err(AppError::Media("I420 源缓冲长度不足".to_owned()));
    }
    dst_nv12.resize(dst_layout.total_len, 0);
    let (src_y, src_rest) = i420.split_at(src_layout.y_len);
    let (src_u, src_v) = src_rest.split_at(src_layout.u_len);
    let (dst_y, dst_uv) = dst_nv12.split_at_mut(dst_layout.y_len);

    let width = src_layout.width as usize;
    let height = src_layout.height as usize;
    for row in 0..height {
        let s_off = row * src_layout.y_stride as usize;
        let d_off = row * dst_layout.y_stride as usize;
        dst_y[d_off..d_off + width].copy_from_slice(&src_y[s_off..s_off + width]);
    }
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    for row in 0..chroma_h {
        let u_row = &src_u[row * src_layout.u_stride as usize..];
        let v_row = &src_v[row * src_layout.v_stride as usize..];
        let d_row = &mut dst_uv[row * dst_layout.uv_stride as usize..];
        for col in 0..chroma_w {
            d_row[col * 2] = u_row[col];
            d_row[col * 2 + 1] = v_row[col];
        }
    }
    Ok(())
}
