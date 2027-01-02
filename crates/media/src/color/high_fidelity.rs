//! 高色深 10-bit `P010`（SIMD `yuvutils-rs::p010_to_bgra`）与 4:4:4 `AYUV`（`[V, U, Y, A]`）
//! 到渲染端 `BGRA8` 的色彩空间转换，严格校验尺寸、步长与缓冲边界，避免偏色与越界读。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;
use yuvutils_rs::{YuvBiPlanarImage, YuvConversionMode, p010_to_bgra};

use crate::color::layout::{ColorSpace, validate_bgra_stride};

/// 10-bit 半平面 `P010` 帧布局（每采样 2 字节小端高位对齐：`Y` 平面 + 半高交错 `UV` 平面）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P010Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride_bytes: u32,
    pub uv_stride_bytes: u32,
    pub y_len: usize,
    pub uv_len: usize,
    pub total_len: usize,
}

impl P010Layout {
    /// 构造无额外行填充的紧凑 `P010` 布局（要求正偶数宽高）。
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        let row_bytes = width
            .checked_mul(2)
            .ok_or_else(|| AppError::Media("P010 行字节宽度溢出".to_owned()))?;
        Self::with_byte_strides(width, height, row_bytes, row_bytes)
    }

    /// 构造带自定义字节行步长的 `P010` 布局，严格校验偶数对齐与无乘法溢出。
    pub fn with_byte_strides(
        width: u32,
        height: u32,
        y_stride_bytes: u32,
        uv_stride_bytes: u32,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "P010 要求正偶数分辨率，实际为 {width}x{height}"
            )));
        }
        let min_row_bytes = width
            .checked_mul(2)
            .ok_or_else(|| AppError::Media("P010 行字节宽度溢出".to_owned()))?;
        if y_stride_bytes < min_row_bytes
            || uv_stride_bytes < min_row_bytes
            || !y_stride_bytes.is_multiple_of(2)
            || !uv_stride_bytes.is_multiple_of(2)
        {
            return Err(AppError::Media(format!(
                "P010 步长非法：y_stride={y_stride_bytes}, uv_stride={uv_stride_bytes}, min={min_row_bytes}"
            )));
        }
        let y_len = (y_stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| AppError::Media("P010 Y 平面字节长度溢出".to_owned()))?;
        let uv_len = (uv_stride_bytes as usize)
            .checked_mul((height / 2) as usize)
            .ok_or_else(|| AppError::Media("P010 UV 平面字节长度溢出".to_owned()))?;
        let total_len = y_len
            .checked_add(uv_len)
            .ok_or_else(|| AppError::Media("P010 总字节长度溢出".to_owned()))?;
        Ok(Self {
            width,
            height,
            y_stride_bytes,
            uv_stride_bytes,
            y_len,
            uv_len,
            total_len,
        })
    }
}

/// 打包 4:4:4 `AYUV` 帧布局（每像素 4 字节 `[V, U, Y, A]`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AyuvLayout {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub total_len: usize,
}

impl AyuvLayout {
    /// 构造带自定义字节行步长的 `AYUV` 布局并校验边界。
    pub fn with_stride(width: u32, height: u32, stride_bytes: u32) -> Result<Self, AppError> {
        if width == 0 || height == 0 {
            return Err(AppError::Media(format!(
                "AYUV 要求正分辨率，实际为 {width}x{height}"
            )));
        }
        let min_row = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("AYUV 行字节数溢出".to_owned()))?;
        if stride_bytes < min_row {
            return Err(AppError::Media(format!(
                "AYUV 步长 {stride_bytes} 小于最小行宽 {min_row}"
            )));
        }
        let total_len = (stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| AppError::Media("AYUV 总字节数溢出".to_owned()))?;
        Ok(Self {
            width,
            height,
            stride_bytes,
            total_len,
        })
    }
}

/// 将连续存储的 10-bit `P010`（小端高位对齐）通过 SIMD `p010_to_bgra` 转换为 `BGRA8`，
/// 复用 `u16_scratch` 避免每帧重复堆分配。
pub fn p010_to_bgra_into(
    p010_bytes: &[u8],
    layout: P010Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    u16_scratch: &mut Vec<u16>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if p010_bytes.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "P010 缓冲区长度不足：actual={}, expected>={}",
            p010_bytes.len(),
            layout.total_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);

    let w = layout.width as usize;
    let h = layout.height as usize;
    let uv_h = h / 2;
    let compact_y_elems = w * h;
    let compact_uv_elems = w * uv_h;
    u16_scratch.clear();
    u16_scratch.reserve(compact_y_elems + compact_uv_elems);

    let y_row_bytes = w * 2;
    let y_stride = layout.y_stride_bytes as usize;
    for row in 0..h {
        let row_slice = &p010_bytes[row * y_stride..row * y_stride + y_row_bytes];
        let (chunks, _) = row_slice.as_chunks::<2>();
        u16_scratch.extend(chunks.iter().map(|c| u16::from_le_bytes(*c)));
    }

    let uv_base = &p010_bytes[layout.y_len..];
    let uv_stride = layout.uv_stride_bytes as usize;
    for row in 0..uv_h {
        let row_slice = &uv_base[row * uv_stride..row * uv_stride + y_row_bytes];
        let (chunks, _) = row_slice.as_chunks::<2>();
        u16_scratch.extend(chunks.iter().map(|c| u16::from_le_bytes(*c)));
    }

    let (y_u16, uv_u16) = u16_scratch.split_at(compact_y_elems);
    let image = YuvBiPlanarImage {
        y_plane: y_u16,
        y_stride: layout.width,
        uv_plane: uv_u16,
        uv_stride: layout.width,
        width: layout.width,
        height: layout.height,
    };
    let (matrix, range) = color_space.to_yuvutils();
    p010_to_bgra(
        &image,
        dst_bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("P010 -> BGRA 色彩转换失败：{err}")))
}

/// 将 4:4:4 打包 `AYUV`（每像素 `[V, U, Y, A]`）按指定 `ColorSpace`（BT.709 / BT.601、Limited / Full）
/// 逆矩阵无损转换为 `BGRA8`。
pub fn ayuv_to_bgra_into(
    ayuv_bytes: &[u8],
    layout: AyuvLayout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let min_src_len = (layout.height as usize)
        .saturating_sub(1)
        .checked_mul(layout.stride_bytes as usize)
        .and_then(|v| v.checked_add((layout.width as usize) * 4))
        .ok_or_else(|| AppError::Media("AYUV 源长度计算溢出".to_owned()))?;
    if ayuv_bytes.len() < min_src_len {
        return Err(AppError::Media(format!(
            "AYUV 缓冲区长度不足：actual={}, expected>={min_src_len}",
            ayuv_bytes.len()
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);

    // 完整匹配 BT.709 / BT.601 与 Limited / Full 四种色彩空间组合的精确 ITU-R 逆矩阵系数
    let (limited, cr_to_r, cb_to_g, cr_to_g, cb_to_b) = match color_space {
        ColorSpace::Bt709Limited => (true, 1.5748f32, 0.187_324f32, 0.468_124f32, 1.8556f32),
        ColorSpace::Bt709Full => (false, 1.5748f32, 0.187_324f32, 0.468_124f32, 1.8556f32),
        ColorSpace::Bt601Limited => (true, 1.402f32, 0.344_136f32, 0.714_136f32, 1.772f32),
        ColorSpace::Bt601Full => (false, 1.402f32, 0.344_136f32, 0.714_136f32, 1.772f32),
    };
    let src_stride = layout.stride_bytes as usize;
    let dst_row_stride = bgra_stride as usize;
    let w = layout.width as usize;
    let h = layout.height as usize;

    for row in 0..h {
        let src_row = &ayuv_bytes[row * src_stride..row * src_stride + w * 4];
        let dst_row = &mut dst_bgra[row * dst_row_stride..row * dst_row_stride + w * 4];
        for col in 0..w {
            let off = col * 4;
            let v = f32::from(src_row[off]);
            let u = f32::from(src_row[off + 1]);
            let y = f32::from(src_row[off + 2]);

            let (c, d, e) = if limited {
                (
                    (y - 16.0) * (255.0 / 219.0),
                    (u - 128.0) * (255.0 / 224.0),
                    (v - 128.0) * (255.0 / 224.0),
                )
            } else {
                (y, u - 128.0, v - 128.0)
            };

            let r = (c + cr_to_r * e).clamp(0.0, 255.0).round() as u8;
            let g = (c - cb_to_g * d - cr_to_g * e).clamp(0.0, 255.0).round() as u8;
            let b = (c + cb_to_b * d).clamp(0.0, 255.0).round() as u8;

            dst_row[off] = b;
            dst_row[off + 1] = g;
            dst_row[off + 2] = r;
            dst_row[off + 3] = 255;
        }
    }
    Ok(())
}
