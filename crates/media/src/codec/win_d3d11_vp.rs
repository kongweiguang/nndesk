//! 基于 `ID3D11VideoDevice` + `ID3D11VideoContext` + `ID3D11VideoProcessor` 的统一显存色彩转换与缩放器
//! （合并原 `D3d11VideoColorConverter` 与重复的 `D3d11VideoScalingConverter`），
//! 并附带 `_SRGB` 输入视图驱动拒收时的自动非 sRGB 纹理回退与 `MFCreateDXGISurfaceBuffer` 零拷贝样本构造。
//!
//! @author kongweiguang

#[path = "win_d3d11_readback.rs"]
mod readback;

use std::{mem::ManuallyDrop, ptr};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV,
                D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
                ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
                ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
                ID3D11VideoProcessorOutputView,
            },
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
            },
        },
        Media::MediaFoundation::{
            IMF2DBuffer, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateSample,
        },
    },
    core::Interface,
};

pub use readback::{
    ReadbackStagingCache, readback_texture_to_captured_frame,
    readback_texture_to_captured_frame_cached,
};

/// VRAM 输出纹理轮转环深度：避免异步硬件编码器仍在读取上一帧纹理时被下一帧覆写。
const OUTPUT_SURFACE_RING_LEN: usize = 3;
/// 输入 RGB 全范围 + BT.709 色彩空间位图。
const VP_COLOR_SPACE_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
/// 输出 YUV 有限范围 + BT.709 色彩空间位图。
const VP_COLOR_SPACE_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

struct OutputSurfaceSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

struct CachedInputView {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
    /// 若驱动拒绝 `_SRGB` 直接创建输入视图，则缓存同设备非 sRGB 副本纹理用于每次拷贝转换。
    srgb_fallback_copy: Option<ID3D11Texture2D>,
}

/// GPU 缩放与色彩转换规格参数（同分辨率转换与跨分辨率缩放共用单一实现）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VideoScaleSpec {
    pub(crate) input_width: u32,
    pub(crate) input_height: u32,
    pub(crate) input_is_rgb: bool,
    pub(crate) output_width: u32,
    pub(crate) output_height: u32,
    pub(crate) output_format: DXGI_FORMAT,
}

/// D3D11 VideoProcessor 纯显存色彩转换与缩放器（统一原色彩转换与缩放两份重复实现）。
pub struct D3d11VideoColorConverter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    spec: VideoScaleSpec,
    ring: Vec<OutputSurfaceSlot>,
    ring_cursor: usize,
    cached_input: Option<CachedInputView>,
}

// SAFETY: 仅由单一编码线程独占访问，且所属 `ID3D11Device` 已开启多线程保护。
unsafe impl Send for D3d11VideoColorConverter {}

impl D3d11VideoColorConverter {
    /// 创建同分辨率 BGRA8 → NV12/P010 显存色彩转换器。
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
        Self::new_with_spec(
            device,
            context,
            VideoScaleSpec {
                input_width: width,
                input_height: height,
                input_is_rgb: true,
                output_width: width,
                output_height: height,
                output_format,
            },
        )
    }

    /// 按完整 `VideoScaleSpec` 创建显存色彩转换与缩放器。
    pub(crate) fn new_with_spec(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        spec: VideoScaleSpec,
    ) -> Result<Self, AppError> {
        if spec.output_format != DXGI_FORMAT_NV12 && spec.output_format != DXGI_FORMAT_P010 {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 仅支持 NV12 / P010 输出，实际 {:?}",
                spec.output_format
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
            InputWidth: spec.input_width,
            InputHeight: spec.input_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: spec.output_width,
            OutputHeight: spec.output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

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
                _bitfield: if spec.input_is_rgb {
                    VP_COLOR_SPACE_RGB_FULL_709
                } else {
                    VP_COLOR_SPACE_YUV_LIMITED_709
                },
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: VP_COLOR_SPACE_YUV_LIMITED_709,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            if spec.input_width != spec.output_width || spec.input_height != spec.output_height {
                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: spec.input_width as i32,
                    bottom: spec.input_height as i32,
                };
                let dst_rect = RECT {
                    left: 0,
                    top: 0,
                    right: spec.output_width as i32,
                    bottom: spec.output_height as i32,
                };
                video_context.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&src_rect),
                );
                video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
                video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
            }
            let mut ring = Vec::with_capacity(OUTPUT_SURFACE_RING_LEN);
            for _ in 0..OUTPUT_SURFACE_RING_LEN {
                ring.push(create_output_slot(
                    &device,
                    &video_device,
                    &enumerator,
                    spec.output_width,
                    spec.output_height,
                    spec.output_format,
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
            spec,
            ring,
            ring_cursor: 0,
            cached_input: None,
        })
    }

    /// 判断当前转换器是否匹配给定同分辨率输出格式。
    pub fn matches(&self, width: u32, height: u32, output_format: DXGI_FORMAT) -> bool {
        self.spec.input_width == width
            && self.spec.input_height == height
            && self.spec.output_width == width
            && self.spec.output_height == height
            && self.spec.output_format == output_format
    }

    /// 判断当前转换器是否完全匹配给定 `VideoScaleSpec`。
    pub(crate) fn matches_spec(&self, spec: VideoScaleSpec) -> bool {
        self.spec == spec
    }

    /// 同分辨率 BGRA8 → NV12/P010 显存转换入口。
    pub fn convert_bgra_to_yuv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        self.execute_blt(src_bgra, true)
    }

    /// 跨分辨率/同分辨率显存缩放与色彩转换统一入口。
    pub(crate) fn scale_and_convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        self.execute_blt(src_tex, false)
    }

    /// 执行核心 GPU `VideoProcessorBlt` 转换，并在遇到 `_SRGB` 回退副本时先做同设备显存复制。
    fn execute_blt(
        &mut self,
        src_tex: &ID3D11Texture2D,
        strict_bgra_size: bool,
    ) -> Result<ID3D11Texture2D, AppError> {
        if !texture_belongs_to_device(src_tex, &self.device) {
            return Err(AppError::Media(
                "输入纹理不属于当前 D3D11VideoProcessor 所在 GPU 设备".to_owned(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_tex` 为有效 COM 纹理。
        unsafe { src_tex.GetDesc(&mut desc) };
        let valid_fmt = if strict_bgra_size {
            desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        } else {
            matches!(
                desc.Format,
                DXGI_FORMAT_B8G8R8A8_UNORM
                    | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                    | DXGI_FORMAT_NV12
                    | DXGI_FORMAT_P010
            )
        };
        if !valid_fmt {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 不支持输入格式 {:?}",
                desc.Format
            )));
        }
        if strict_bgra_size
            && (desc.Width != self.spec.input_width || desc.Height != self.spec.input_height)
        {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 输入尺寸 ({}x{}) 与配置 ({}x{}) 不一致",
                desc.Width, desc.Height, self.spec.input_width, self.spec.input_height
            )));
        }

        let input_view = self.get_or_create_input_view(src_tex, &desc)?;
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
        unsafe { self.device_context.Flush() };
        Ok(slot.texture.clone())
    }

    /// 获取或复用输入纹理对应的视图；若驱动拒绝 `_SRGB` 纹理则自动回退到同设备非 sRGB 副本纹理。
    fn get_or_create_input_view(
        &mut self,
        src_tex: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11VideoProcessorInputView, AppError> {
        let raw_ptr = src_tex.as_raw() as usize;
        if let Some(cached) = &self.cached_input
            && cached.source_raw == raw_ptr
        {
            if let Some(fallback_copy) = &cached.srgb_fallback_copy {
                // SAFETY: 同尺寸 BGRA8 同设备显存直拷以绕过驱动对 `_SRGB` VPIV 的拒收。
                unsafe {
                    if let (Ok(dst), Ok(src)) = (
                        fallback_copy.cast::<ID3D11Resource>(),
                        src_tex.cast::<ID3D11Resource>(),
                    ) {
                        self.device_context.CopyResource(&dst, &src);
                    }
                }
            }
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
        let direct_res = unsafe {
            let src_res: ID3D11Resource = src_tex
                .cast()
                .map_err(|e| AppError::Media(format!("输入纹理转换 ID3D11Resource 失败：{e}")))?;
            self.video_device.CreateVideoProcessorInputView(
                &src_res,
                &self.enumerator,
                &view_desc,
                Some(&mut created),
            )
        };
        let (view, srgb_fallback_copy) = match (direct_res, created) {
            (Ok(()), Some(v)) => (v, None),
            (Err(err), _) if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
                let mut copy_desc = *desc;
                copy_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
                copy_desc.Usage = D3D11_USAGE_DEFAULT;
                copy_desc.BindFlags =
                    (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
                copy_desc.CPUAccessFlags = 0;
                copy_desc.MiscFlags = 0;
                let mut copy_tex = None;
                // SAFETY: 创建同尺寸非 sRGB `BGRA8_UNORM` 副本并拷贝首帧以兼容拒收 `_SRGB` 的驱动。
                unsafe {
                    self.device.CreateTexture2D(&copy_desc, None, Some(&mut copy_tex))
                        .map_err(|e| AppError::Media(format!("CreateVideoProcessorInputView(_SRGB) 失败且创建回退纹理失败：{err} / {e}")))?;
                    let copy_tex = copy_tex.ok_or_else(|| {
                        AppError::Media("创建非 sRGB 回退纹理返回空句柄".to_owned())
                    })?;
                    let dst_res: ID3D11Resource = copy_tex.cast().map_err(|e| {
                        AppError::Media(format!("非 sRGB 副本转 ID3D11Resource 失败：{e}"))
                    })?;
                    let src_res: ID3D11Resource = src_tex.cast().map_err(|e| {
                        AppError::Media(format!("源纹理转 ID3D11Resource 失败：{e}"))
                    })?;
                    self.device_context.CopyResource(&dst_res, &src_res);
                    let mut fb_view = None;
                    self.video_device
                        .CreateVideoProcessorInputView(
                            &dst_res,
                            &self.enumerator,
                            &view_desc,
                            Some(&mut fb_view),
                        )
                        .map_err(|e| {
                            AppError::Media(format!(
                                "非 sRGB 回退 CreateVideoProcessorInputView 失败：{e}"
                            ))
                        })?;
                    (
                        fb_view.ok_or_else(|| {
                            AppError::Media("非 sRGB 回退 VPIV 返回空句柄".to_owned())
                        })?,
                        Some(copy_tex),
                    )
                }
            }
            (Err(err), _) => {
                return Err(AppError::Media(format!(
                    "CreateVideoProcessorInputView 失败：{err}"
                )));
            }
            (Ok(()), None) => {
                return Err(AppError::Media(
                    "CreateVideoProcessorInputView 返回空句柄".to_owned(),
                ));
            }
        };

        self.cached_input = Some(CachedInputView {
            source_raw: raw_ptr,
            _source_texture: src_tex.clone(),
            view: view.clone(),
            srgb_fallback_copy,
        });
        Ok(view)
    }
}

/// 兼容既有 `D3d11VideoScalingConverter` 调用方的零开销复用封装（底层共享 `D3d11VideoColorConverter`）。
pub(crate) struct D3d11VideoScalingConverter(D3d11VideoColorConverter);

impl D3d11VideoScalingConverter {
    /// 创建按 `spec` 执行 GPU 硬件缩放并输出 `NV12/P010` 的显存转换器。
    pub(crate) fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        spec: VideoScaleSpec,
    ) -> Result<Self, AppError> {
        D3d11VideoColorConverter::new_with_spec(device, context, spec).map(Self)
    }

    /// 判断当前 GPU 缩放器配置是否完全匹配本次输入/输出规格。
    pub(crate) fn matches(&self, spec: VideoScaleSpec) -> bool {
        self.0.matches_spec(spec)
    }

    /// 在显存内将同设备输入纹理缩放并转换为目标格式。
    pub(crate) fn scale_and_convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        self.0.scale_and_convert(src_tex)
    }
}

/// 校验给定的 `ID3D11Texture2D` 是否创建在指定 `ID3D11Device` 上。
pub fn texture_belongs_to_device(texture: &ID3D11Texture2D, expected: &ID3D11Device) -> bool {
    // SAFETY: 比较 `GetDevice` 返回的 COM `IUnknown` 指针即可判定是否同设备。
    unsafe {
        texture
            .GetDevice()
            .is_ok_and(|owner| owner.as_raw() == expected.as_raw())
    }
}

/// 将同设备 GPU `ID3D11Texture2D` 零拷贝封装为 Media Foundation `IMFSample`。
pub fn create_dxgi_surface_sample(
    texture: &ID3D11Texture2D,
    timestamp_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, AppError> {
    // SAFETY: `MFCreateDXGISurfaceBuffer` 直接引用底层显存纹理，无任何 CPU 像素拷贝。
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
    // SAFETY: 在有效 D3D11 设备上创建默认显存纹理与输出视图。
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
