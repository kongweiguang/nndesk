//! 基于 `ID3D11VideoDevice` + `ID3D11VideoContext` + `ID3D11VideoProcessor` 的纯显存（VRAM）
//! BGRA8 → NV12 / P010 色彩空间转换器，以及 `MFCreateDXGISurfaceBuffer` 零 CPU 拷贝样本构造器。
//!
//! @author kongweiguang

use std::{mem::ManuallyDrop, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
            D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
            ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
            ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
            ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
        },
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        },
    },
    Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateSample,
    },
    core::Interface,
};

use crate::frame_pool::FrameBufferPool;

/// VRAM 输出纹理轮转环深度：避免异步硬件编码器（NVENC/AMF）仍在读取上一帧纹理时被下一帧覆写。
const OUTPUT_SURFACE_RING_LEN: usize = 3;

/// 输入 RGB 全范围（0..255）+ BT.709 色彩空间位图（RGB_Range=0, YCbCr_Matrix=BT.709, Nominal=0..255）。
const VP_COLOR_SPACE_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
/// 输出 YUV 有限范围（16..235）+ BT.709 色彩空间位图（YCbCr_Matrix=BT.709, Nominal=16..235）。
const VP_COLOR_SPACE_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

/// 单个池化 GPU 输出槽位（纹理本体 + 预创建的 VideoProcessorOutputView）。
struct OutputSurfaceSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

/// 缓存的上一次输入纹理视图（同时持有源纹理强引用，彻底消除 COM 地址复用的 ABA 隐患）。
struct CachedInputView {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
}

/// D3D11 VideoProcessor 纯显存色彩转换器：在 GPU 显存内零 CPU 参与完成 BGRA8 → NV12 / P010 转换。
pub struct D3d11VideoColorConverter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    width: u32,
    height: u32,
    output_format: DXGI_FORMAT,
    ring: Vec<OutputSurfaceSlot>,
    ring_cursor: usize,
    cached_input: Option<CachedInputView>,
}

// SAFETY: `D3d11VideoColorConverter` 仅由单一编码线程独占访问，且所属 `ID3D11Device` 已开启多线程保护。
unsafe impl Send for D3d11VideoColorConverter {}

impl D3d11VideoColorConverter {
    /// 在给定 `ID3D11Device` 上创建指定分辨率与目标格式（`DXGI_FORMAT_NV12` / `DXGI_FORMAT_P010`）的 GPU 色彩转换器。
    pub fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        output_format: DXGI_FORMAT,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 要求正偶数分辨率，实际 {width}x{height}"
            )));
        }
        if output_format != DXGI_FORMAT_NV12 && output_format != DXGI_FORMAT_P010 {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 仅支持 NV12 / P010 输出，实际 {output_format:?}"
            )));
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|err| AppError::Media(format!("D3D11 设备不支持 ID3D11VideoDevice：{err}")))?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|err| {
            AppError::Media(format!("D3D11 上下文不支持 ID3D11VideoContext：{err}"))
        })?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        // SAFETY: 创建 VideoProcessor 枚举器、处理器与 3 槽位 GPU 输出环，全部返回值严格校验。
        let (enumerator, processor, ring) = unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessorEnumerator 失败：{err}"))
                })?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|err| AppError::Media(format!("CreateVideoProcessor 失败：{err}")))?;

            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: VP_COLOR_SPACE_RGB_FULL_709,
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: VP_COLOR_SPACE_YUV_LIMITED_709,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            // 显式关闭显卡驱动自动视频增强（降噪/锐化/自动对比度），防止桌面 1px 细字在编码前被滤镜涂糊。
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let mut ring = Vec::with_capacity(OUTPUT_SURFACE_RING_LEN);
            for _ in 0..OUTPUT_SURFACE_RING_LEN {
                ring.push(create_output_slot(
                    &device,
                    &video_device,
                    &enumerator,
                    width,
                    height,
                    output_format,
                )?);
            }
            (enumerator, processor, ring)
        };

        Ok(Self {
            device,
            device_context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            width,
            height,
            output_format,
            ring,
            ring_cursor: 0,
            cached_input: None,
        })
    }

    /// 判断当前转换器是否匹配给定尺寸与目标格式。
    pub fn matches(&self, width: u32, height: u32, output_format: DXGI_FORMAT) -> bool {
        self.width == width && self.height == height && self.output_format == output_format
    }

    /// 在 VRAM 显存内将同设备 `ID3D11Texture2D`（BGRA8）转换为 NV12/P010 纹理并返回轮转环中的 GPU 纹理句柄。
    pub fn convert_bgra_to_yuv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        if !texture_belongs_to_device(src_bgra, &self.device) {
            return Err(AppError::Media(
                "输入纹理不属于当前 D3D11VideoProcessor 所在 GPU 设备".to_owned(),
            ));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_bgra` 为有效 COM 纹理。
        unsafe { src_bgra.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 输入格式 {:?} 非 BGRA8",
                desc.Format
            )));
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 输入尺寸 ({}x{}) 与配置 ({}x{}) 不一致",
                desc.Width, desc.Height, self.width, self.height
            )));
        }

        let input_view = self.get_or_create_input_view(src_bgra)?;
        let slot_idx = self.ring_cursor;
        self.ring_cursor = (self.ring_cursor + 1) % self.ring.len();
        let slot = &self.ring[slot_idx];

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: ptr::null_mut(),
            ppPastSurfacesRight: ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: ptr::null_mut(),
        };

        // SAFETY: `VideoProcessorBlt` 后立即释放 `ManuallyDrop` 持有的 COM 视图引用，绝不泄漏。
        let blt_res = unsafe {
            let res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            let _ = ManuallyDrop::take(&mut stream.pInputSurface);
            let _ = ManuallyDrop::take(&mut stream.pInputSurfaceRight);
            res
        };
        blt_res.map_err(|err| AppError::Media(format!("VideoProcessorBlt 执行失败：{err}")))?;
        // SAFETY: 立即提交 GPU 命令队列，确保异步硬件编码引擎（NVENC/AMF）在跨引擎读取该纹理前可见最新像素。
        unsafe { self.device_context.Flush() };
        Ok(slot.texture.clone())
    }

    /// 获取或复用输入纹理对应的 `ID3D11VideoProcessorInputView`。
    fn get_or_create_input_view(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, AppError> {
        let raw_ptr = src_bgra.as_raw() as usize;
        if let Some(cached) = &self.cached_input
            && cached.source_raw == raw_ptr
        {
            return Ok(cached.view.clone());
        }
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut created = None;
        // SAFETY: `src_bgra` 与 `self.video_device` 已核验同属同一 D3D11 设备。
        unsafe {
            let src_res: ID3D11Resource = src_bgra.cast().map_err(|err| {
                AppError::Media(format!("输入纹理转换 ID3D11Resource 失败：{err}"))
            })?;
            self.video_device
                .CreateVideoProcessorInputView(
                    &src_res,
                    &self.enumerator,
                    &view_desc,
                    Some(&mut created),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessorInputView 失败：{err}"))
                })?;
        }
        let view = created.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorInputView 返回空句柄".to_owned())
        })?;
        self.cached_input = Some(CachedInputView {
            source_raw: raw_ptr,
            _source_texture: src_bgra.clone(),
            view: view.clone(),
        });
        Ok(view)
    }
}

/// 校验给定的 `ID3D11Texture2D` 是否创建在指定 `ID3D11Device` 上（同适配器零拷贝前置条件）。
pub fn texture_belongs_to_device(texture: &ID3D11Texture2D, expected: &ID3D11Device) -> bool {
    // SAFETY: `GetDevice` 返回纹理所属 D3D11 设备句柄，比较 COM `IUnknown` 指针即可判定同设备。
    unsafe {
        texture
            .GetDevice()
            .is_ok_and(|owner| owner.as_raw() == expected.as_raw())
    }
}

/// 通过 `MFCreateDXGISurfaceBuffer` 将 GPU `ID3D11Texture2D` 零拷贝封装为 `IMFSample`，
/// 供支持 `MF_SA_D3D11_AWARE` 的硬件编码器（NVENC/AMF/QSV）直接从显存读取编码。
pub fn create_dxgi_surface_sample(
    texture: &ID3D11Texture2D,
    timestamp_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, AppError> {
    // SAFETY: 将有效 D3D11 纹理绑定到 `IMFMediaBuffer` 并通过 `IMF2DBuffer::GetContiguousLength` 设置有效长度。
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
            .map_err(|err| AppError::Media(format!("MFCreateDXGISurfaceBuffer 失败：{err}")))?;
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>()
            && let Ok(len) = buf2d.GetContiguousLength()
        {
            let _ = buffer.SetCurrentLength(len);
        }
        let sample = MFCreateSample()
            .map_err(|err| AppError::Media(format!("MFCreateSample(DXGI) 失败：{err}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| AppError::Media(format!("IMFSample::AddBuffer(DXGI) 失败：{err}")))?;
        let _ = sample.SetSampleTime(timestamp_100ns);
        let _ = sample.SetSampleDuration(duration_100ns);
        Ok(sample)
    }
}

/// 跨适配器/降级安全回读：在输入纹理所属的 D3D11 设备上将其拷贝至临时 staging 纹理，
/// 读回为 CPU `CapturedFrame` 以便无缝回退到 `yuvutils-rs` SIMD 软转编码路径。
pub fn readback_texture_to_captured_frame(
    texture: &ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
    pool: &FrameBufferPool,
) -> Result<CapturedFrame, AppError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: 在纹理自身所属设备上创建 staging 纹理并回读，完全支持跨 GPU 适配器回退。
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

        let mut stg_desc = desc;
        stg_desc.Usage = D3D11_USAGE_STAGING;
        stg_desc.BindFlags = 0;
        stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        stg_desc.MiscFlags = 0;
        stg_desc.MipLevels = 1;
        stg_desc.ArraySize = 1;
        let mut staging = None;
        owner_device
            .CreateTexture2D(&stg_desc, None, Some(&mut staging))
            .map_err(|err| AppError::Media(format!("创建回退 staging 纹理失败：{err}")))?;
        let staging =
            staging.ok_or_else(|| AppError::Media("创建回退 staging 纹理返回空句柄".to_owned()))?;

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
        let mut pooled = pool.acquire_sized(total_bytes);
        let dst_slice = pooled.as_vec_mut();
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

/// 创建单个 NV12/P010 GPU 输出纹理及其 `ID3D11VideoProcessorOutputView`。
unsafe fn create_output_slot(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<OutputSurfaceSlot, AppError> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: 遵循调用方提供的有效 COM 设备指针创建默认显存纹理及输出视图。
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut texture))
            .map_err(|err| AppError::Media(format!("创建 VRAM {format:?} 输出纹理失败：{err}")))?;
        let texture =
            texture.ok_or_else(|| AppError::Media("创建 VRAM 输出纹理返回空".to_owned()))?;
        let out_res: ID3D11Resource = texture
            .cast()
            .map_err(|err| AppError::Media(format!("输出纹理转 ID3D11Resource 失败：{err}")))?;
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        video_device
            .CreateVideoProcessorOutputView(
                &out_res,
                enumerator,
                &view_desc,
                Some(&mut output_view),
            )
            .map_err(|err| {
                AppError::Media(format!("CreateVideoProcessorOutputView 失败：{err}"))
            })?;
        let output_view = output_view.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorOutputView 返回空句柄".to_owned())
        })?;
        Ok(OutputSurfaceSlot {
            texture,
            output_view,
        })
    }
}
