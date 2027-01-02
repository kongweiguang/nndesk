//! `IMFDXGIBuffer` 表面回读与带步长半平面/打包/I420 平面紧凑拷贝辅助模块（拆离自 `win_mf_d3d.rs`）。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_session_core::AppError;
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::{
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, ID3D11Resource,
                ID3D11Texture2D,
            },
            Dxgi::Common::{DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010},
        },
        Media::MediaFoundation::IMFDXGIBuffer,
    },
    core::Interface,
};

use super::{DecodedSurfaceLayout, MfD3d11Context, StagingTextureCache, ensure_staging_texture};

/// 尝试零拷贝提取 `IMFDXGIBuffer` 背后的 `ID3D11Texture2D`、子资源切片索引与 `DXGI_FORMAT`。
pub(crate) fn try_extract_dxgi_texture(
    buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
) -> Option<(
    ID3D11Texture2D,
    u32,
    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
)> {
    let dxgi_buf = buffer.cast::<IMFDXGIBuffer>().ok()?;
    let mut raw_tex: *mut c_void = ptr::null_mut();
    // SAFETY: 按 `ID3D11Texture2D::IID` 查询底层 DXGI 纹理句柄并交由 `from_raw` RAII 托管。
    let (texture, array_slice) = unsafe {
        dxgi_buf
            .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
            .ok()
            .filter(|()| !raw_tex.is_null())
            .map(|()| {
                (
                    ID3D11Texture2D::from_raw(raw_tex),
                    dxgi_buf.GetSubresourceIndex().unwrap_or(0),
                )
            })?
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` 为有效 COM `ID3D11Texture2D` 引用。
    unsafe { texture.GetDesc(&mut desc) };
    Some((texture, array_slice, desc.Format))
}

/// 将 D3D11VA 解码输出的 `NV12` / `P010` / `AYUV` `ID3D11Texture2D` 子资源拷贝至缓存 staging 纹理并回读至 `dst_bytes`。
pub fn copy_dxgi_surface_to_scratch(
    d3d: &MfD3d11Context,
    cache: &mut StagingTextureCache,
    dxgi_buf: &IMFDXGIBuffer,
    width: u32,
    height: u32,
    dst_bytes: &mut Vec<u8>,
) -> Result<DecodedSurfaceLayout, AppError> {
    let (src_tex, subresource, _) = try_extract_dxgi_texture(
        &dxgi_buf
            .cast::<windows::Win32::Media::MediaFoundation::IMFMediaBuffer>()
            .map_err(|err| {
                AppError::Media(format!("IMFDXGIBuffer 转 IMFMediaBuffer 失败：{err}"))
            })?,
    )
    .ok_or_else(|| AppError::Media("IMFDXGIBuffer::GetResource 失败".to_owned()))?;

    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `src_tex` 为有效 COM 纹理。
    unsafe { src_tex.GetDesc(&mut src_desc) };
    if width == 0 || height == 0 || src_desc.Width < width || src_desc.Height < height {
        return Err(AppError::Media(format!(
            "D3D11VA 解码纹理尺寸 ({}x{}) 不兼容目标输出 ({width}x{height})",
            src_desc.Width, src_desc.Height
        )));
    }
    let (row_bytes, is_semiplanar, layout_kind) = match src_desc.Format {
        DXGI_FORMAT_NV12 => (
            width as usize,
            true,
            DecodedSurfaceLayout::Nv12 {
                stride_bytes: width,
            },
        ),
        DXGI_FORMAT_P010 => {
            let stride = width
                .checked_mul(2)
                .ok_or_else(|| AppError::Media("P010 行字节宽度溢出".to_owned()))?;
            (
                stride as usize,
                true,
                DecodedSurfaceLayout::P010 {
                    stride_bytes: stride,
                },
            )
        }
        DXGI_FORMAT_AYUV => {
            let stride = width
                .checked_mul(4)
                .ok_or_else(|| AppError::Media("AYUV 行字节宽度溢出".to_owned()))?;
            (
                stride as usize,
                false,
                DecodedSurfaceLayout::Ayuv {
                    stride_bytes: stride,
                },
            )
        }
        other => {
            return Err(AppError::Media(format!(
                "D3D11VA 解码输出格式 {other:?} 非受支持的 NV12 / P010 / AYUV"
            )));
        }
    };

    let staging = ensure_staging_texture(d3d, cache, &src_desc)?;
    // SAFETY: 将指定子资源复制到单层 staging 纹理并映射回读，严格校验指针与行步长后立即解除映射。
    unsafe {
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|err| AppError::Media(format!("staging 转 ID3D11Resource 失败：{err}")))?;
        let src_res: ID3D11Resource = src_tex
            .cast()
            .map_err(|err| AppError::Media(format!("src_tex 转 ID3D11Resource 失败：{err}")))?;
        d3d.context
            .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, subresource, None);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("映射解码 staging 纹理失败：{err}")))?;
        let row_pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || row_pitch < row_bytes {
            d3d.context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "D3D11VA 解码 staging 映射无效：null={}, row_pitch={row_pitch}, min={row_bytes}",
                mapped.pData.is_null()
            )));
        }
        if is_semiplanar {
            copy_semiplanar_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                src_desc.Height as usize,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        } else {
            copy_packed_rows_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        }
        d3d.context.Unmap(&dst_res, 0);
    }
    Ok(layout_kind)
}

/// 将带行步长与编码对齐高度的半平面 NV12 / P010 紧凑拷贝至目标切片。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖至少 `src_stride * (src_coded_height + height / 2)` 字节。
pub(crate) unsafe fn copy_semiplanar_strided(
    src_base: *const u8,
    src_stride: usize,
    src_coded_height: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let y_len = row_bytes * height;
    let uv_rows = height / 2;
    dst_bytes.resize(y_len + row_bytes * uv_rows, 0);
    let (dst_y, dst_uv) = dst_bytes.split_at_mut(y_len);
    // SAFETY: 调用方已校验边界覆盖 Y 与 UV 平面。
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_y.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        let uv_base = src_base.add(src_coded_height * src_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                uv_base.add(row * src_stride),
                dst_uv.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}

/// 将单平面打包像素（如 `AYUV`）按有效行宽紧凑拷贝至目标切片。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖至少 `(height - 1) * src_stride + row_bytes` 字节。
pub(crate) unsafe fn copy_packed_rows_strided(
    src_base: *const u8,
    src_stride: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    dst_bytes.resize(row_bytes * height, 0);
    // SAFETY: 调用方已校验 `src_base` 非空及有效步长与边界。
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_bytes.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}

/// 将带行步长与编码对齐高度的三平面 I420 / IYUV 紧凑拷贝至目标切片。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖 Y/U/V 全量有效行。
pub(crate) unsafe fn copy_i420_planar_strided(
    src_base: *const u8,
    src_stride: usize,
    src_coded_height: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let y_len = row_bytes * height;
    let uv_row_bytes = row_bytes / 2;
    let uv_rows = height / 2;
    let uv_plane_len = uv_row_bytes * uv_rows;
    let src_uv_stride = src_stride / 2;
    let src_coded_uv_rows = src_coded_height / 2;
    dst_bytes.resize(y_len + uv_plane_len * 2, 0);
    let (dst_y, dst_rest) = dst_bytes.split_at_mut(y_len);
    let (dst_u, dst_v) = dst_rest.split_at_mut(uv_plane_len);
    // SAFETY: 调用方已校验 `src_base` 非空且三平面总内存覆盖 Y/U/V 全量有效行。
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_y.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        let u_base = src_base.add(src_coded_height * src_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                u_base.add(row * src_uv_stride),
                dst_u.as_mut_ptr().add(row * uv_row_bytes),
                uv_row_bytes,
            );
        }
        let v_base = u_base.add(src_coded_uv_rows * src_uv_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                v_base.add(row * src_uv_stride),
                dst_v.as_mut_ptr().add(row * uv_row_bytes),
                uv_row_bytes,
            );
        }
    }
}
