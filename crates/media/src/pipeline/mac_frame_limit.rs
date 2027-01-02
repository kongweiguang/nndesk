//! 给普通 Mac 采集路径落实已协商的尺寸上限。零拷贝管线仍由 ScreenCaptureKit / Metal 处理。
//! @author kongweiguang

use crate::{
    codec::mac_vt_policy::scale_cursor_info_for_frame,
    color::{I420Layout, Nv12Layout, P010Layout, Yuv444Layout, layout::validate_bgra_stride},
    frame_pool::FrameBufferPool,
};
use nndesk_session_core::{
    AppError,
    host::auth::fit_dimensions_within_caps,
    ports::media::{CapturedFrame, DirtyRect, PixelFormat},
};
use std::ffi::c_void;

/// 与系统 Accelerate 的 vImage_Buffer 一致，元素宽度以像素（色度平面以像素对）计。
#[repr(C)]
struct Buffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    /// 等比缩放四通道交错像素，保留原 BGRA 通道顺序。
    fn vImageScale_ARGB8888(src: &Buffer, dst: &Buffer, tmp: *mut c_void, flags: u32) -> isize;
    /// 分别缩放八位亮度或独立的色度平面。
    fn vImageScale_Planar8(src: &Buffer, dst: &Buffer, tmp: *mut c_void, flags: u32) -> isize;
    /// 按色度对缩放 NV12，不能把相邻的两个通道混合插值。
    fn vImageScale_CbCr8(src: &Buffer, dst: &Buffer, tmp: *mut c_void, flags: u32) -> isize;
    /// 使用十六位采样容器保留 P010 亮度精度。
    fn vImageScale_Planar16U(src: &Buffer, dst: &Buffer, tmp: *mut c_void, flags: u32) -> isize;
    /// 使用十六位交错通道缩放 P010 色度对。
    fn vImageScale_CbCr16U(src: &Buffer, dst: &Buffer, tmp: *mut c_void, flags: u32) -> isize;
}

#[derive(Clone, Copy)]
enum Channels {
    Bgra,
    Plane,
    Chroma,
    Plane16,
    Chroma16,
}

#[derive(Clone, Copy)]
struct Plane {
    width: u32,
    height: u32,
    stride: u32,
    channels: Channels,
}

struct Layout {
    planes: [Option<Plane>; 3],
    len: usize,
    stride: u32,
}

impl Layout {
    /// 使用编码器的布局校验规则。平面 I420 / 444 始终为紧凑格式，双平面允许行尾填充。
    fn new(
        format: PixelFormat,
        (width, height): (u32, u32),
        stride: Option<u32>,
    ) -> Result<Self, AppError> {
        let full = |stride, channels| {
            Some(Plane {
                width,
                height,
                stride,
                channels,
            })
        };
        let half = |stride, channels| {
            Some(Plane {
                width: width / 2,
                height: height / 2,
                stride,
                channels,
            })
        };
        let (planes, len, stride) = match format {
            PixelFormat::Bgra8 => {
                let stride = stride.unwrap_or(width.saturating_mul(4));
                (
                    [full(stride, Channels::Bgra), None, None],
                    validate_bgra_stride(width, height, stride)?,
                    stride,
                )
            }
            PixelFormat::Nv12 => {
                let stride = stride.unwrap_or(width);
                let layout = Nv12Layout::with_strides(width, height, stride, stride)?;
                (
                    [
                        full(stride, Channels::Plane),
                        half(stride, Channels::Chroma),
                        None,
                    ],
                    layout.total_len,
                    stride,
                )
            }
            PixelFormat::P010 => {
                let stride = stride.unwrap_or(width.saturating_mul(2));
                let layout = P010Layout::with_byte_strides(width, height, stride, stride)?;
                (
                    [
                        full(stride, Channels::Plane16),
                        half(stride, Channels::Chroma16),
                        None,
                    ],
                    layout.total_len,
                    stride,
                )
            }
            PixelFormat::I420 => {
                let layout = I420Layout::packed(width, height)?;
                let uv = half(width / 2, Channels::Plane);
                (
                    [full(width, Channels::Plane), uv, uv],
                    layout.total_len,
                    width,
                )
            }
            PixelFormat::Yuv444 => {
                let layout = Yuv444Layout::packed(width, height)?;
                ([full(width, Channels::Plane); 3], layout.total_len, width)
            }
        };
        Ok(Self {
            planes,
            len,
            stride,
        })
    }
}

impl Plane {
    /// 数据必须来自同一格式的校验布局。拆分切片约束每个平面的实际边界和可写范围。
    fn take(self, bytes: &mut [u8]) -> Result<(Buffer, &mut [u8]), AppError> {
        let len = (self.stride as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| AppError::Media("缩放平面大小溢出".into()))?;
        let (plane, rest) = bytes
            .split_at_mut_checked(len)
            .ok_or_else(|| AppError::Media("缩放平面长度不足".into()))?;
        if matches!(self.channels, Channels::Plane16 | Channels::Chroma16)
            && !plane.as_ptr().cast::<u16>().is_aligned()
        {
            return Err(AppError::Media("P010 缓冲区未对齐".into()));
        }
        Ok((
            Buffer {
                data: plane.as_mut_ptr().cast(),
                height: self.height as usize,
                width: self.width as usize,
                row_bytes: self.stride as usize,
            },
            rest,
        ))
    }
}

/// 全部平面缩好后才替换数据。缓冲池只接收旧图；失败时上层沿用已有采集错误处理。
pub(super) fn fit_frame(
    frame: &mut CapturedFrame,
    limit: (u32, u32),
    pool: Option<&FrameBufferPool>,
) -> Result<(), AppError> {
    let (w, h) = (frame.width, frame.height);
    // 和握手共用取整规则，避免切屏后实际码流比协商结果多出两个像素。
    let (dw, dh) = fit_dimensions_within_caps(w, h, limit.0, limit.1);
    if (dw, dh) == (w, h) {
        return Ok(());
    }
    let src = Layout::new(frame.pixel_format, (w, h), Some(frame.stride))?;
    let dst = Layout::new(frame.pixel_format, (dw, dh), None)?;
    if frame.data.len() < src.len {
        return Err(AppError::Media("缩放前采集缓冲区被截断".into()));
    }
    let mut output = pool
        .map(|p| p.acquire_reusable_len(dst.len).into_vec())
        .unwrap_or_default();
    output.resize(dst.len, 0);
    let mut source = &mut frame.data[..];
    let mut target = &mut output[..];
    for (from, to) in src
        .planes
        .into_iter()
        .flatten()
        .zip(dst.planes.into_iter().flatten())
    {
        let (input, rest) = from.take(source)?;
        source = rest;
        let (result, rest) = to.take(target)?;
        target = rest;
        let scale = match from.channels {
            Channels::Bgra => vImageScale_ARGB8888,
            Channels::Plane => vImageScale_Planar8,
            Channels::Chroma => vImageScale_CbCr8,
            Channels::Plane16 => vImageScale_Planar16U,
            Channels::Chroma16 => vImageScale_CbCr16U,
        };
        // SAFETY: 两个独立 Vec 按同一像素格式检查宽、高、步长和切片长度，同步调用不会留存指针。
        let status = unsafe { scale(&input, &result, std::ptr::null_mut(), 0) };
        if status != 0 {
            return Err(AppError::Media(format!("vImage 缩放失败，状态 {status}")));
        }
    }
    if frame.pixel_format == PixelFormat::P010 {
        // 插值生成的低六位不属于 P010 采样值。
        for pair in output.as_chunks_mut::<2>().0 {
            pair[0] &= 0xc0;
        }
    }
    let old = std::mem::replace(&mut frame.data, output);
    if let Some(pool) = pool {
        pool.recycle(old);
    }
    frame.width = dw;
    frame.height = dh;
    frame.stride = dst.stride;
    frame.cursor = frame
        .cursor
        .take()
        .map(|cursor| scale_cursor_info_for_frame(cursor, w, h, dw, dh));
    if !frame.dirty_rects.is_empty() {
        frame.dirty_rects.clear();
        frame.dirty_rects.push(DirtyRect {
            x: 0,
            y: 0,
            width: dw,
            height: dh,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! 普通 Mac 录屏路径的缩放、像素布局、光标和尺寸上限回归测试。
    //! @author kongweiguang

    use super::*;
    use nndesk_session_core::ports::media::CursorInfo;

    /// 64×48 的带行尾填充测试图。使颜色分量不同，排除交换 U/V 或误用单通道缩小。
    fn picture(format: PixelFormat, stride: u32, data: Vec<u8>) -> CapturedFrame {
        CapturedFrame {
            display_id: 2,
            width: 64,
            height: 48,
            stride,
            pixel_format: format,
            capture_timestamp_us: 534,
            cursor: Some(CursorInfo {
                x: 63,
                y: 47,
                visible: true,
                shape_update: None,
            }),
            dirty_rects: vec![DirtyRect {
                x: 62,
                y: 46,
                width: 2,
                height: 2,
            }],
            data,
        }
    }

    /// 屏幕切换、竖屏与奇数上限仍须等比，且不能把实际光标或脏区留在屏幕外。
    #[test]
    fn padded_bgra_preserves_channels_and_cursor_at_edge() {
        let mut pixels = vec![0; 272 * 48];
        for row in pixels.as_chunks_mut::<272>().0 {
            for px in row[..256].as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[21, 87, 151, 255]);
            }
        }
        let mut frame = picture(PixelFormat::Bgra8, 272, pixels);
        let pool = FrameBufferPool::new(2, 256 * 1024);
        assert!(fit_frame(&mut frame, (33, 40), Some(&pool)).is_ok());
        assert_eq!(
            (
                frame.display_id,
                frame.width,
                frame.height,
                frame.stride,
                frame.capture_timestamp_us
            ),
            (2, 32, 24, 128, 534)
        );
        assert_eq!(
            frame.cursor.as_ref().map(|c| (c.x, c.y, c.visible)),
            Some((31, 23, true))
        );
        assert_eq!(
            frame.dirty_rects,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: 32,
                height: 24
            }]
        );
        assert!(
            frame
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [21, 87, 151, 255])
        );
        let before = frame.data.as_ptr();
        assert!(fit_frame(&mut frame, (2560, 1440), Some(&pool)).is_ok());
        assert_eq!(frame.data.as_ptr(), before);
        assert_eq!(frame.data.len(), 32 * 24 * 4);
    }

    /// 带行尾的 NV12 不得混淆 UV 像素对、行宽与物理字节数。
    #[test]
    fn nv12_channels_and_padding_are_independent() {
        let mut data = vec![0; 80 * 72];
        for row in data[..80 * 48].as_chunks_mut::<80>().0 {
            row[..64].fill(67);
        }
        for row in data[80 * 48..].as_chunks_mut::<80>().0 {
            for uv in row[..64].as_chunks_mut::<2>().0 {
                uv.copy_from_slice(&[97, 204]);
            }
        }
        let mut frame = picture(PixelFormat::Nv12, 80, data);
        assert!(fit_frame(&mut frame, (32, 24), None).is_ok());
        assert_eq!(frame.stride, 32);
        assert_eq!(frame.data.len(), 32 * 36);
        assert!(frame.data[..32 * 24].iter().all(|&x| x == 67));
        assert!(
            frame.data[32 * 24..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|p| *p == [97, 204])
        );
    }

    /// 高位对齐和两个独立的色度平面要保留；输出是编码器期望的紧凑行布局。
    #[test]
    fn planar_and_high_depth_formats_preserve_planes() {
        for (format, divisor) in [(PixelFormat::I420, 4), (PixelFormat::Yuv444, 1)] {
            let mut data = vec![64; 64 * 48];
            data.extend(vec![108; 64 * 48 / divisor]);
            data.extend(vec![191; 64 * 48 / divisor]);
            let mut frame = picture(format, 64, data);
            assert!(fit_frame(&mut frame, (32, 24), None).is_ok());
            let mut expected = vec![64; 32 * 24];
            expected.extend(vec![108; 32 * 24 / divisor]);
            expected.extend(vec![191; 32 * 24 / divisor]);
            assert!(frame.data == expected);
        }
        let mut words = vec![320u16 << 6; 64 * 48];
        words.extend([267u16 << 6, 851u16 << 6].repeat(64 * 12));
        let mut frame = picture(
            PixelFormat::P010,
            128,
            words.into_iter().flat_map(u16::to_le_bytes).collect(),
        );
        assert!(fit_frame(&mut frame, (32, 24), None).is_ok());
        assert_eq!((frame.stride, frame.data.len()), (64, 64 * 36));
        let words: Vec<_> = frame
            .data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| u16::from_le_bytes(*w))
            .collect();
        assert!(words[..32 * 24].iter().all(|&w| w == 320 << 6));
        assert!(
            words[32 * 24..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|w| *w == [267 << 6, 851 << 6])
        );
    }

    /// 缓冲区不完整或行步长失真时必须在进入 vImage 前拒绝，且不提交部分缩小的数据。
    #[test]
    fn invalid_capture_layout_never_publishes_a_partial_result() {
        for (format, stride) in [
            (PixelFormat::Bgra8, 240),
            (PixelFormat::Bgra8, 256),
            (PixelFormat::Nv12, 64),
            (PixelFormat::P010, 127),
        ] {
            let mut frame = picture(format, stride, vec![13; 512]);
            assert!(fit_frame(&mut frame, (32, 24), None).is_err());
            assert_eq!(
                (frame.width, frame.height, frame.stride, frame.data.len()),
                (64, 48, stride, 512)
            );
        }
    }
}
