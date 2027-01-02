//! 跨适配器/降级回读路径复用的 `D3D11_USAGE_STAGING` 纹理缓存（拆离自 `win_d3d11_vp.rs`）。
//!
//! @author kongweiguang

use std::ptr;

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11Resource,
            ID3D11Texture2D,
        },
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_UNKNOWN,
        },
    },
    core::Interface,
};

use crate::frame_pool::FrameBufferPool;

/// 跨适配器/降级回读路径复用的 `D3D11_USAGE_STAGING` 纹理缓存：
/// - 仅在源纹理所属 `ID3D11Device`、宽度、高度或 `DXGI_FORMAT` 发生变化时重建 staging 纹理；
/// - 持有 `_owner_device` 强引用杜绝旧设备释放后新设备复用同一 COM 地址的 ABA 隐患。
pub struct ReadbackStagingCache {
    device_raw: usize,
    _owner_device: Option<ID3D11Device>,
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl ReadbackStagingCache {
    /// 构造空白回读 staging 纹理缓存。
    pub fn new() -> Self {
        Self {
            device_raw: 0,
            _owner_device: None,
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// 按需返回或重建匹配目标设备与几何格式的 CPU 可读 `D3D11_USAGE_STAGING` 纹理。
    fn ensure_staging(
        &mut self,
        owner_device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<&ID3D11Texture2D, AppError> {
        let dev_raw = owner_device.as_raw() as usize;
        let matches = self.texture.is_some()
            && self.device_raw == dev_raw
            && self.width == desc.Width
            && self.height == desc.Height
            && self.format == desc.Format;
        if !matches {
            let mut stg_desc = *desc;
            stg_desc.Usage = D3D11_USAGE_STAGING;
            stg_desc.BindFlags = 0;
            stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            stg_desc.MiscFlags = 0;
            stg_desc.MipLevels = 1;
            stg_desc.ArraySize = 1;
            let mut staging = None;
            // SAFETY: 在纹理自身所属设备上创建单层 CPU 可读 staging 纹理。
            unsafe {
                owner_device
                    .CreateTexture2D(&stg_desc, None, Some(&mut staging))
                    .map_err(|err| AppError::Media(format!("创建回退 staging 纹理失败：{err}")))?;
            }
            let staging = staging
                .ok_or_else(|| AppError::Media("创建回退 staging 纹理返回空句柄".to_owned()))?;
            self.device_raw = dev_raw;
            self._owner_device = Some(owner_device.clone());
            self.texture = Some(staging);
            self.width = desc.Width;
            self.height = desc.Height;
            self.format = desc.Format;
        }
        self.texture
            .as_ref()
            .ok_or_else(|| AppError::Media("回退 staging 纹理缓存为空".to_owned()))
    }
}

impl Default for ReadbackStagingCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 跨适配器/降级安全回读（复用 `ReadbackStagingCache`）：避免降级路径每帧调用 `CreateTexture2D`。
pub fn readback_texture_to_captured_frame_cached(
    texture: &ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
    pool: &FrameBufferPool,
    staging_cache: &mut ReadbackStagingCache,
) -> Result<CapturedFrame, AppError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: 在纹理自身所属设备上复用/创建 staging 纹理并回读，支持跨 GPU 适配器回退。
    unsafe {
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "跨设备回退读回仅支持 BGRA8 纹理，实际为 {:?}",
                desc.Format
            )));
        }
        let owner_device = texture
            .GetDevice()
            .map_err(|err| AppError::Media(format!("获取纹理所属 D3D11 设备失败：{err}")))?;
        let owner_ctx = owner_device
            .GetImmediateContext()
            .map_err(|err| AppError::Media(format!("获取纹理设备上下文失败：{err}")))?;

        let staging = staging_cache.ensure_staging(&owner_device, &desc)?;
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|err| AppError::Media(format!("staging 转 ID3D11Resource 失败：{err}")))?;
        let src_res: ID3D11Resource = texture
            .cast()
            .map_err(|err| AppError::Media(format!("texture 转 ID3D11Resource 失败：{err}")))?;
        owner_ctx.CopyResource(&dst_res, &src_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        owner_ctx
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("映射回退 staging 纹理失败：{err}")))?;

        let row_bytes = (desc.Width as usize) * 4;
        let total_bytes = row_bytes * (desc.Height as usize);
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData.cast::<u8>();
        if src_base.is_null() || src_pitch < row_bytes {
            owner_ctx.Unmap(&dst_res, 0);
            return Err(AppError::Media(
                "回退 staging 纹理映射指针或步长无效".to_owned(),
            ));
        }
        let mut pooled = pool.acquire_reusable_len(total_bytes);
        let dst_slice = pooled.as_vec_mut();
        if dst_slice.len() != total_bytes {
            dst_slice.resize(total_bytes, 0);
        }
        for row in 0..desc.Height as usize {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_pitch),
                dst_slice.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        owner_ctx.Unmap(&dst_res, 0);

        Ok(CapturedFrame {
            display_id,
            width: desc.Width,
            height: desc.Height,
            stride: row_bytes as u32,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us,
            dirty_rects: Vec::new(),
            data: pooled.into_vec(),
            cursor: None,
        })
    }
}

/// 跨适配器/降级安全回读（单次便捷入口，内部委托 `readback_texture_to_captured_frame_cached`）。
pub fn readback_texture_to_captured_frame(
    texture: &ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
    pool: &FrameBufferPool,
) -> Result<CapturedFrame, AppError> {
    let mut cache = ReadbackStagingCache::new();
    readback_texture_to_captured_frame_cached(
        texture,
        display_id,
        capture_timestamp_us,
        pool,
        &mut cache,
    )
}
