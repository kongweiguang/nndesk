//! Windows D3D11 零拷贝视频表面按需 BGRA8 截屏回读（P1-F）。
//!
//! 设计原因与约束：
//! - 正常播放热路径绝不触碰本模块（100% VRAM 零拷贝）；
//! - 仅当用户显式触发截屏且 `last_rendered_image` 缺失或落后于 `last_presented_surface_seq` 时，
//!   在调用线程创建临时 staging 纹理执行一次同步回读，避免长期保留双份 4K BGRA 缓冲。
//!
//! @author kongweiguang

#![cfg(target_os = "windows")]

use std::ptr;

use nndesk_media::frame_pool::D3d11SharedVideoSurface;
use nndesk_session_core::ports::media::{DecodedFrame, PixelFormat};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
            ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
            ID3D11VideoContext1, ID3D11VideoDevice,
        },
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    },
    core::Interface,
};

use super::{
    CONSUMER_KEYED_MUTEX_TIMEOUT_MS, KeyedMutexGuard, SharedTextureCache,
    viewport::{
        VideoProcessorSpec, build_video_processor_state, create_d3d11_video_device_for_luid,
    },
};

/// 将任意 `D3d11SharedVideoSurface`（BGRA8 或 NV12/P010）按需回读为 CPU `DecodedFrame::Bgra8`。
pub fn readback_d3d11_surface_bgra(
    surface: &D3d11SharedVideoSurface,
) -> Result<DecodedFrame, String> {
    if surface.width < 2 || surface.height < 2 {
        return Err("D3D11 视频表面尺寸无效，无法截屏".to_owned());
    }
    let (device, context, video_device, video_context) =
        create_d3d11_video_device_for_luid(surface.adapter_luid)?;
    let same_device = super::viewport::texture_matches_device(&surface.texture, &device);
    let mut cache = SharedTextureCache::default();
    let opened_holder;
    let (src_tex, src_slice, _guard) = if same_device {
        (surface.texture.clone(), surface.array_slice, None)
    } else {
        let handle = surface
            .try_shared_handle()
            .ok_or_else(|| "D3D11 跨设备视频表面缺少共享句柄，无法截屏回读".to_owned())?;
        opened_holder = cache.open_or_get(
            &device,
            handle,
            surface.width,
            surface.height,
            surface.dxgi_format,
        )?;
        let guard = if let (Some(mutex), Some(acq), Some(rel)) = (
            opened_holder.keyed_mutex.as_ref(),
            surface.keyed_mutex_acquire_key,
            surface.keyed_mutex_release_key,
        ) {
            Some(KeyedMutexGuard::acquire(
                mutex,
                acq,
                rel,
                CONSUMER_KEYED_MUTEX_TIMEOUT_MS,
            )?)
        } else {
            None
        };
        (opened_holder.texture.clone(), 0, guard)
    };

    let bgra_tex = if surface.dxgi_format == DXGI_FORMAT_B8G8R8A8_UNORM {
        src_tex
    } else {
        convert_to_bgra_texture(
            &device,
            &video_device,
            &video_context,
            &src_tex,
            src_slice,
            surface.width,
            surface.height,
            surface.is_hdr10,
        )?
    };
    let data =
        copy_bgra_texture_to_vec(&device, &context, &bgra_tex, surface.width, surface.height)?;
    Ok(DecodedFrame {
        frame_seq: surface.frame_seq,
        capture_timestamp_us: surface.capture_timestamp_us,
        decode_time_us: surface.decode_time_us,
        width: surface.width,
        height: surface.height,
        stride: surface.width.saturating_mul(4),
        pixel_format: PixelFormat::Bgra8,
        data,
    })
}

#[allow(clippy::too_many_arguments)]
fn convert_to_bgra_texture(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    src_tex: &ID3D11Texture2D,
    array_slice: u32,
    width: u32,
    height: u32,
    is_hdr10: bool,
) -> Result<ID3D11Texture2D, String> {
    let dst_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut dst_tex = None;
    unsafe {
        device
            .CreateTexture2D(&dst_desc, None, Some(&mut dst_tex))
            .map_err(|e| format!("创建截屏 BGRA 目标纹理失败：{e}"))?;
    }
    let dst_tex = dst_tex.ok_or_else(|| "创建截屏 BGRA 目标纹理返回空".to_owned())?;
    let vc1: Option<ID3D11VideoContext1> = video_context.cast().ok();
    let vp = build_video_processor_state(
        video_device,
        video_context,
        vc1.as_ref(),
        VideoProcessorSpec {
            src_width: width,
            src_height: height,
            dst_width: width,
            dst_height: height,
            is_hdr10: is_hdr10 && vc1.is_some(),
        },
    )?;
    let src_res: ID3D11Resource = src_tex
        .cast()
        .map_err(|e| format!("截屏源纹理转换失败：{e}"))?;
    let dst_res: ID3D11Resource = dst_tex
        .cast()
        .map_err(|e| format!("截屏目标纹理转换失败：{e}"))?;
    let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: array_slice,
            },
        },
    };
    let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let (mut in_view, mut out_view) = (None, None);
    unsafe {
        video_device
            .CreateVideoProcessorInputView(&src_res, &vp.enumerator, &in_desc, Some(&mut in_view))
            .map_err(|e| format!("创建截屏输入视图失败：{e}"))?;
        video_device
            .CreateVideoProcessorOutputView(
                &dst_res,
                &vp.enumerator,
                &out_desc,
                Some(&mut out_view),
            )
            .map_err(|e| format!("创建截屏输出视图失败：{e}"))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(in_view),
            ppFutureSurfaces: ptr::null_mut(),
            ppPastSurfacesRight: ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: ptr::null_mut(),
        };
        let res = video_context.VideoProcessorBlt(
            &vp.processor,
            out_view
                .as_ref()
                .ok_or_else(|| "截屏输出视图为空".to_owned())?,
            0,
            std::slice::from_ref(&stream),
        );
        let _ = std::mem::ManuallyDrop::take(&mut stream.pInputSurface);
        let _ = std::mem::ManuallyDrop::take(&mut stream.pInputSurfaceRight);
        res.map_err(|e| format!("截屏 VideoProcessorBlt 失败：{e}"))?;
    }
    Ok(dst_tex)
}

fn copy_bgra_texture_to_vec(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    bgra_tex: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe {
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .map_err(|e| format!("创建截屏 staging 纹理失败：{e}"))?;
    }
    let staging = staging.ok_or_else(|| "创建截屏 staging 纹理返回空".to_owned())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.CopyResource(&staging, bgra_tex);
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("映射截屏 staging 纹理失败：{e}"))?;
    }
    let row_bytes = (width as usize).saturating_mul(4);
    let mut out = vec![0u8; row_bytes.saturating_mul(height as usize)];
    let pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null() || pitch < row_bytes {
        unsafe {
            context.Unmap(&staging, 0);
        }
        return Err(format!(
            "截屏 staging 纹理映射无效（null={} pitch={pitch} row_bytes={row_bytes}）",
            mapped.pData.is_null()
        ));
    }
    for y in 0..height as usize {
        // SAFETY: 已校验 `mapped.pData` 非空且 `pitch >= row_bytes`，`Map`/`Unmap` 期间可读。
        unsafe {
            ptr::copy_nonoverlapping(
                (mapped.pData as *const u8).add(y * pitch),
                out.as_mut_ptr().add(y * row_bytes),
                row_bytes,
            );
        }
    }
    unsafe {
        context.Unmap(&staging, 0);
    }
    Ok(out)
}
