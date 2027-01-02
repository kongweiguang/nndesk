//! 色彩空间矩阵/量化范围与 NV12 / I420 / YUV444 平面布局及步长不变量校验。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;
use yuvutils_rs::{YuvRange, YuvStandardMatrix};

/// 色彩矩阵与量化范围组合，默认推荐 `Bt709Limited`（硬件编解码标准）与 `Bt709Full`（PC 全范围）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ColorSpace {
    #[default]
    Bt709Limited,
    Bt709Full,
    Bt601Limited,
    Bt601Full,
}

impl ColorSpace {
    /// 映射为 `yuvutils-rs` 的矩阵标准与取值范围。
    pub const fn to_yuvutils(self) -> (YuvStandardMatrix, YuvRange) {
        match self {
            Self::Bt709Limited => (YuvStandardMatrix::Bt709, YuvRange::Limited),
            Self::Bt709Full => (YuvStandardMatrix::Bt709, YuvRange::Full),
            Self::Bt601Limited => (YuvStandardMatrix::Bt601, YuvRange::Limited),
            Self::Bt601Full => (YuvStandardMatrix::Bt601, YuvRange::Full),
        }
    }
}

/// 紧凑或对齐 NV12 平面布局描述符（Y 平面紧跟交错 UV 平面）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nv12Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y_len: usize,
    pub uv_len: usize,
    pub total_len: usize,
}

impl Nv12Layout {
    /// 按给定宽高与行步长构造并校验 NV12 布局（4:2:0 要求宽高为正偶数）。
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
    ) -> Result<Self, AppError> {
        validate_420_dimensions(width, height)?;
        if y_stride < width {
            return Err(AppError::Media(format!(
                "NV12 y_stride ({y_stride}) 小于宽度 ({width})"
            )));
        }
        if uv_stride < width {
            return Err(AppError::Media(format!(
                "NV12 uv_stride ({uv_stride}) 小于宽度 ({width})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let uv_len = checked_plane_bytes(uv_stride, height / 2)?;
        let total_len = y_len
            .checked_add(uv_len)
            .ok_or_else(|| AppError::Media("NV12 缓冲区长度计算溢出".to_owned()))?;
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            y_len,
            uv_len,
            total_len,
        })
    }

    /// 构造无行尾填充的紧凑 NV12 布局。
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width)
    }
}

/// I420（YUV420p）三平面布局描述符，支持与 OpenH264 解码输出一致的独立步长。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I420Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    pub y_len: usize,
    pub u_len: usize,
    pub v_len: usize,
    pub total_len: usize,
}

impl I420Layout {
    /// 按指定三平面步长构造并校验 I420 布局。
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        u_stride: u32,
        v_stride: u32,
    ) -> Result<Self, AppError> {
        validate_420_dimensions(width, height)?;
        let chroma_w = width / 2;
        let chroma_h = height / 2;
        if y_stride < width || u_stride < chroma_w || v_stride < chroma_w {
            return Err(AppError::Media(format!(
                "I420 步长非法：width={width}, strides=({y_stride}, {u_stride}, {v_stride})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let u_len = checked_plane_bytes(u_stride, chroma_h)?;
        let v_len = checked_plane_bytes(v_stride, chroma_h)?;
        let total_len = y_len
            .checked_add(u_len)
            .and_then(|v| v.checked_add(v_len))
            .ok_or_else(|| AppError::Media("I420 缓冲区长度计算溢出".to_owned()))?;
        Ok(Self {
            width,
            height,
            y_stride,
            u_stride,
            v_stride,
            y_len,
            u_len,
            v_len,
            total_len,
        })
    }

    /// 构造无填充的紧凑 I420 布局。
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width / 2, width / 2)
    }
}

/// YUV444（全色度三平面）布局描述符，用于办公真彩模式保留红蓝细字锐度。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Yuv444Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    pub y_len: usize,
    pub u_len: usize,
    pub v_len: usize,
    pub total_len: usize,
}

impl Yuv444Layout {
    /// 按指定步长构造并校验 YUV444 三平面布局。
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        u_stride: u32,
        v_stride: u32,
    ) -> Result<Self, AppError> {
        validate_nonzero_dimensions(width, height)?;
        if y_stride < width || u_stride < width || v_stride < width {
            return Err(AppError::Media(format!(
                "YUV444 步长非法：width={width}, strides=({y_stride}, {u_stride}, {v_stride})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let u_len = checked_plane_bytes(u_stride, height)?;
        let v_len = checked_plane_bytes(v_stride, height)?;
        let total_len = y_len
            .checked_add(u_len)
            .and_then(|v| v.checked_add(v_len))
            .ok_or_else(|| AppError::Media("YUV444 缓冲区长度计算溢出".to_owned()))?;
        Ok(Self {
            width,
            height,
            y_stride,
            u_stride,
            v_stride,
            y_len,
            u_len,
            v_len,
            total_len,
        })
    }

    /// 构造无填充的紧凑 YUV444 布局。
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width, width)
    }
}

/// 校验基础非零宽高。
pub(crate) fn validate_nonzero_dimensions(width: u32, height: u32) -> Result<(), AppError> {
    if width == 0 || height == 0 {
        return Err(AppError::Media(format!(
            "图像尺寸不能为零：{width}x{height}"
        )));
    }
    Ok(())
}

/// 校验 4:2:0 色度抽样要求的偶数正尺寸。
pub(crate) fn validate_420_dimensions(width: u32, height: u32) -> Result<(), AppError> {
    validate_nonzero_dimensions(width, height)?;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "YUV420/NV12 要求宽高为偶数，实际为 {width}x{height}"
        )));
    }
    Ok(())
}

/// 安全计算单平面字节数，避免超大步长触发算术溢出。
pub(crate) fn checked_plane_bytes(stride: u32, rows: u32) -> Result<usize, AppError> {
    (stride as usize)
        .checked_mul(rows as usize)
        .ok_or_else(|| AppError::Media(format!("平面字节数计算溢出：{stride} * {rows}")))
}

/// 校验 BGRA 行步长并返回目标缓冲区所需总字节数。
pub(crate) fn validate_bgra_stride(
    width: u32,
    height: u32,
    bgra_stride: u32,
) -> Result<usize, AppError> {
    validate_nonzero_dimensions(width, height)?;
    let min_stride = width
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("BGRA 宽度步长溢出".to_owned()))?;
    if bgra_stride < min_stride {
        return Err(AppError::Media(format!(
            "BGRA stride ({bgra_stride}) 小于最小行宽 ({min_stride})"
        )));
    }
    checked_plane_bytes(bgra_stride, height)
}

/// 校验源 BGRA 切片满足步长与高度边界。
pub(crate) fn validate_bgra_slice(
    bgra: &[u8],
    width: u32,
    height: u32,
    bgra_stride: u32,
) -> Result<(), AppError> {
    let required = validate_bgra_stride(width, height, bgra_stride)?;
    if bgra.len() < required {
        return Err(AppError::Media(format!(
            "BGRA 源缓冲区长度不足：实际 {}，期望至少 {required}",
            bgra.len()
        )));
    }
    Ok(())
}
