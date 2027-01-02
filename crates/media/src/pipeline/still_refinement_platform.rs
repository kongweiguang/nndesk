//! 静止无损补帧（Wave B）平台按需单次真 RGB/BGRA 读回辅助模块。
//!
//! 设计原因与约束：
//! - Windows VRAM 管线平时纯显存零拷贝运行；仅在静止 400ms 且满足冷却门控时，
//!   对 `StillFrameCache.texture`（编码前真 `BGRA8` 纹理）执行单次 Staging 读回；
//! - macOS VRAM 管线默认 4:2:0 零拷贝缓冲已是 `420v`，因此静止 400ms 时对目标
//!   `CGDirectDisplayID` 执行单次 `CGDisplayCreateImage` `32BGRA`（受权限/窗口排除限制时静默跳过）。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::{CapturedFrame, PixelFormat};

/// 仅对真 `Bgra8` 4:4:4 采集源转换为紧凑 `Rgb8`（严格校验边界并忽略 stride 填充）。
///
/// 设计原因：CPU `Nv12`/`I420` 采集源已完成 4:2:0 色度下采样，强行以 BT.601 伪上采样为 RGB24
/// 既无法恢复丢失的色度细节，又会与 BT.709 解码链路产生明显色偏跳变，故直接旁路 `LOSSLESS_STILL`。
pub(crate) fn convert_frame_to_rgb24(frame: &CapturedFrame) -> Option<Vec<u8>> {
    if frame.pixel_format != PixelFormat::Bgra8 {
        return None;
    }
    let w = frame.width as usize;
    let h = frame.height as usize;
    let out_len = w.checked_mul(h)?.checked_mul(3)?;
    let row_bytes = w.checked_mul(4)?;
    let stride = frame.stride as usize;
    let needed = stride
        .checked_mul(h.saturating_sub(1))?
        .checked_add(row_bytes)?;
    if stride < row_bytes || frame.data.len() < needed {
        return None;
    }
    let mut rgb = vec![0u8; out_len];
    for y in 0..h {
        let src_row = &frame.data[y * stride..y * stride + row_bytes];
        let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
        for (src, dst) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<3>().0)
        {
            *dst = [src[2], src[1], src[0]];
        }
    }
    Some(rgb)
}

/// Windows VRAM 静止补帧：对已缓存的编码前 `ID3D11Texture2D` 执行单次 Staging 纹理读回。
#[cfg(windows)]
pub(crate) fn readback_d3d11_texture_bgra(
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
) -> Option<CapturedFrame> {
    use windows::Win32::Graphics::{
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_STAGING, ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB},
    };

    use crate::pipeline::still_refinement::STILL_REFINEMENT_MAX_DIMENSION;

    // SAFETY: `texture` 为调用方有效持有的 D3D11 2D 纹理，所有 COM 调用均在同一媒体线程上下文内完成。
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return None;
        }
        if desc.Width == 0
            || desc.Height == 0
            || desc.Width > STILL_REFINEMENT_MAX_DIMENSION
            || desc.Height > STILL_REFINEMENT_MAX_DIMENSION
        {
            return None;
        }
        let device = texture.GetDevice().ok()?;
        let context = device.GetImmediateContext().ok()?;
        let mut staging_desc = desc;
        staging_desc.MipLevels = 1;
        staging_desc.ArraySize = 1;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;

        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .ok()?;
        let staging = staging?;
        context.CopyResource(&staging, texture);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
        let row_bytes = (desc.Width as usize).checked_mul(4)?;
        let pitch = mapped.RowPitch as usize;
        let height = desc.Height as usize;
        let result = if !mapped.pData.is_null() && pitch >= row_bytes {
            let total_bytes = row_bytes.checked_mul(height)?;
            let mut data = vec![0u8; total_bytes];
            let src_base = mapped.pData.cast::<u8>();
            for y in 0..height {
                let src = std::slice::from_raw_parts(src_base.add(y * pitch), row_bytes);
                let dst = &mut data[y * row_bytes..(y + 1) * row_bytes];
                dst.copy_from_slice(src);
            }
            Some(CapturedFrame {
                display_id,
                width: desc.Width,
                height: desc.Height,
                stride: row_bytes as u32,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us,
                dirty_rects: Vec::new(),
                data,
                cursor: None,
            })
        } else {
            None
        };
        context.Unmap(&staging, 0);
        result
    }
}

/// macOS VRAM 静止补帧：对目标 `CGDirectDisplayID` 执行单次按需 `CGDisplayCreateImage`（`32BGRA`）。
///
/// 受屏幕录制权限、系统版本或防窥窗口排除限制返回空时直接静默返回 `None`，绝不报错中断主视频流。
#[cfg(target_os = "macos")]
pub(crate) fn capture_cg_display_bgra(
    cg_display_id: u32,
    display_id: u16,
    capture_timestamp_us: u64,
) -> Option<CapturedFrame> {
    use std::ffi::c_void;

    use crate::pipeline::still_refinement::STILL_REFINEMENT_MAX_DIMENSION;

    if cg_display_id == 0 {
        return None;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCreateImage(display_id: u32) -> *mut c_void;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGImageGetBitsPerPixel(image: *mut c_void) -> usize;
        fn CGImageGetBitmapInfo(image: *mut c_void) -> u32;
        fn CGImageGetBytesPerRow(image: *mut c_void) -> usize;
        fn CGImageGetDataProvider(image: *mut c_void) -> *mut c_void;
        fn CGImageRelease(image: *mut c_void);
        fn CGDataProviderCopyData(provider: *mut c_void) -> *mut c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: *mut c_void) -> *const u8;
        fn CFDataGetLength(data: *mut c_void) -> isize;
        fn CFRelease(cf: *const c_void);
    }

    // SAFETY: CoreGraphics/CoreFoundation 返回的 Create/Copy 对象均在本函数内配对 Release，无跨线程泄漏。
    unsafe {
        let image = CGDisplayCreateImage(cg_display_id);
        if image.is_null() {
            return None;
        }
        let width = CGImageGetWidth(image);
        let height = CGImageGetHeight(image);
        let bpp = CGImageGetBitsPerPixel(image);
        let bitmap_info = CGImageGetBitmapInfo(image);
        let bytes_per_row = CGImageGetBytesPerRow(image);
        let byte_order = bitmap_info & 0x7000;
        let alpha_info = bitmap_info & 0x1F;
        // 仅接受标准小端 `32BGRA`（`kCGBitmapByteOrder32Little` + `PremultipliedFirst` / `NoneSkipFirst`），防止通道错位。
        let is_bgra8 = byte_order == (2 << 12) && (alpha_info == 2 || alpha_info == 6);
        let result = (|| {
            if width == 0
                || height == 0
                || bpp != 32
                || !is_bgra8
                || width > STILL_REFINEMENT_MAX_DIMENSION as usize
                || height > STILL_REFINEMENT_MAX_DIMENSION as usize
            {
                return None;
            }
            let row_bytes = width.checked_mul(4)?;
            if bytes_per_row < row_bytes {
                return None;
            }
            let provider = CGImageGetDataProvider(image);
            if provider.is_null() {
                return None;
            }
            let cf_data = CGDataProviderCopyData(provider);
            if cf_data.is_null() {
                return None;
            }
            let ptr = CFDataGetBytePtr(cf_data);
            let len = CFDataGetLength(cf_data);
            let needed = bytes_per_row
                .checked_mul(height.saturating_sub(1))?
                .checked_add(row_bytes)?;
            let out = if !ptr.is_null() && len >= 0 && (len as usize) >= needed {
                let mut data = vec![0u8; row_bytes.checked_mul(height)?];
                for y in 0..height {
                    let src = std::slice::from_raw_parts(ptr.add(y * bytes_per_row), row_bytes);
                    let dst = &mut data[y * row_bytes..(y + 1) * row_bytes];
                    dst.copy_from_slice(src);
                }
                Some(CapturedFrame {
                    display_id,
                    width: width as u32,
                    height: height as u32,
                    stride: row_bytes as u32,
                    pixel_format: PixelFormat::Bgra8,
                    capture_timestamp_us,
                    dirty_rects: Vec::new(),
                    data,
                    cursor: None,
                })
            } else {
                None
            };
            CFRelease(cf_data.cast_const());
            out
        })();
        CGImageRelease(image);
        result
    }
}
