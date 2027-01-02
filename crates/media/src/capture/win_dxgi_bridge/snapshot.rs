//! DXGI 首帧 `WAIT_TIMEOUT` GDI 初始桌面快照合成、Staging 缓存与读回辅助模块。
//!
//! @author kongweiguang

use std::{mem::size_of, ptr};

use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, DisplayInfo, PixelFormat},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
            ID3D11Resource, ID3D11Texture2D,
        },
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
        },
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY,
            SelectObject,
        },
    },
    core::Interface,
};

use crate::{capture::win_dxgi_enum::now_unix_micros, frame_pool::FrameBufferPool};

/// 抓取目标显示器当前桌面的初始 BGRA8 快照（安全桌面不可读时回退中性深灰帧）。
pub(crate) fn capture_gdi_desktop_snapshot_bgra(
    info: &DisplayInfo,
    pool: &FrameBufferPool,
) -> CapturedFrame {
    let width = (info.width & !1).max(2);
    let height = (info.height & !1).max(2);
    let row_bytes = (width as usize) * 4;
    let total_bytes = row_bytes * (height as usize);
    let mut pooled = pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();
    if !try_bitblt_desktop_rect(info.x, info.y, width, height, dst) {
        for px in dst.as_chunks_mut::<4>().0 {
            *px = [24, 26, 30, 255];
        }
    }
    CapturedFrame {
        display_id: info.id,
        width,
        height,
        stride: row_bytes as u32,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    }
}

/// 将内存中的 BGRA8 `CapturedFrame` 上传为目标 `ID3D11Device` 默认显存纹理。
pub(crate) fn upload_bgra_frame_to_d3d11_texture(
    device: &ID3D11Device,
    frame: &CapturedFrame,
) -> Result<ID3D11Texture2D, AppError> {
    let min_bytes = (frame.stride as usize).saturating_mul(frame.height as usize);
    if frame.width == 0 || frame.height == 0 || frame.data.len() < min_bytes {
        return Err(AppError::Media(
            "初始桌面快照帧尺寸或字节长度不足".to_owned(),
        ));
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: frame.width,
        Height: frame.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: frame.data.as_ptr().cast(),
        SysMemPitch: frame.stride,
        SysMemSlicePitch: 0,
    };
    let mut created = None;
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut created))
            .map_err(|err| AppError::Media(format!("上传初始桌面快照至 D3D11 纹理失败：{err}")))?;
    }
    created.ok_or_else(|| AppError::Media("CreateTexture2D 返回空快照纹理".to_owned()))
}

/// 采集侧 CPU 可读 `D3D11_USAGE_STAGING` 持久化纹理缓存。
pub(crate) struct StagingTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl StagingTextureCache {
    /// 创建空 Staging 纹理缓存。
    pub(crate) fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// 释放缓存纹理并归零尺寸记录。
    pub(crate) fn reset(&mut self) {
        self.texture = None;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    /// 确保缓存的 Staging 纹理与目标尺寸及格式一致。
    pub(crate) fn ensure(
        &mut self,
        device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.texture
            && self.width == desc.Width
            && self.height == desc.Height
            && self.format == desc.Format
        {
            return Ok(existing.clone());
        }
        let mut sdesc = *desc;
        sdesc.Usage = D3D11_USAGE_STAGING;
        sdesc.BindFlags = 0;
        sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        sdesc.MiscFlags = 0;
        sdesc.MipLevels = 1;
        sdesc.ArraySize = 1;
        let mut texture = None;
        unsafe {
            device
                .CreateTexture2D(&sdesc, None, Some(&mut texture))
                .map_err(|err| AppError::Media(format!("创建 DXGI staging 纹理失败：{err}")))?;
        }
        let tex = texture
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空 staging 纹理".to_owned()))?;
        self.texture = Some(tex.clone());
        self.width = desc.Width;
        self.height = desc.Height;
        self.format = desc.Format;
        Ok(tex)
    }
}

/// 将采集设备侧的 `desktop_tex` 经 `staging` 拷贝映射读回至 `FrameBufferPool` 池化缓冲。
pub(crate) unsafe fn readback_desktop_via_staging(
    context: &ID3D11DeviceContext,
    desktop_tex: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    desc: &D3D11_TEXTURE2D_DESC,
    pool: &FrameBufferPool,
) -> Result<(u32, Vec<u8>), AppError> {
    unsafe {
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|err| AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}")))?;
        let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
            AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
        })?;
        context.CopyResource(&dst_res, &src_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("映射 staging 纹理失败：{err}")))?;
        let row_bytes = (desc.Width as usize) * 4;
        let total_bytes = row_bytes * (desc.Height as usize);
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData.cast::<u8>();
        if src_base.is_null() || src_pitch < row_bytes {
            context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "DXGI staging 纹理映射无效：null={}, row_pitch={src_pitch}, min={row_bytes}",
                src_base.is_null()
            )));
        }
        let mut pooled = pool.acquire_sized(total_bytes);
        let dst_slice = pooled.as_vec_mut();
        if src_pitch == row_bytes {
            ptr::copy_nonoverlapping(src_base, dst_slice.as_mut_ptr(), total_bytes);
        } else {
            for row in 0..desc.Height as usize {
                ptr::copy_nonoverlapping(
                    src_base.add(row * src_pitch),
                    dst_slice.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
        }
        context.Unmap(&dst_res, 0);
        Ok((row_bytes as u32, pooled.into_vec()))
    }
}

/// 使用 Win32 GDI 从虚拟桌面 `(src_x, src_y)` 拷贝 `width × height` 的 32bpp 顶向下 BGRA 像素。
fn try_bitblt_desktop_rect(
    src_x: i32,
    src_y: i32,
    width: u32,
    height: u32,
    dst_bgra: &mut [u8],
) -> bool {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if dst_bgra.len() < expected {
        return false;
    }
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
        let Ok(dib) = CreateDIBSection(
            Some(screen_dc),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        ) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        };
        if dib.is_invalid() || bits_ptr.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }
        let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen_dc),
            src_x,
            src_y,
            SRCCOPY,
        )
        .is_ok();
        if blt_ok {
            ptr::copy_nonoverlapping(bits_ptr.cast::<u8>(), dst_bgra.as_mut_ptr(), expected);
            for px in dst_bgra[..expected].as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }
        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        blt_ok
    }
}
