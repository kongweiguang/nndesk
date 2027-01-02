//! D3D11 VideoProcessor 输入/输出表面槽管理、`_SRGB` 非 sRGB 副本回退与 DXGI 零拷贝样本构造。
//!
//! 设计原因：将 COM 视图创建、驱动兼容回退与外部样本封装从核心 `VideoProcessorBlt` 调度中拆分，降低单文件体积。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV,
                D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
                D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
                ID3D11Resource, ID3D11Texture2D, ID3D11VideoDevice, ID3D11VideoProcessorEnumerator,
                ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
            },
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_SAMPLE_DESC,
            },
        },
        Media::MediaFoundation::{
            IMF2DBuffer, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateSample,
        },
    },
    core::Interface,
};

use super::D3d11VideoColorConverter;

pub(super) struct OutputSurfaceSlot {
    pub(super) texture: ID3D11Texture2D,
    pub(super) output_view: ID3D11VideoProcessorOutputView,
}

pub(super) struct CachedInputView {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
    /// 若驱动拒绝 `_SRGB` 直接创建输入视图，则缓存同设备非 sRGB 副本纹理用于每次拷贝转换。
    srgb_fallback_copy: Option<ID3D11Texture2D>,
}

impl D3d11VideoColorConverter {
    /// 获取或复用输入纹理对应的视图；若驱动拒绝 `_SRGB` 纹理则自动回退到同设备非 sRGB 副本纹理。
    pub(super) fn get_or_create_input_view(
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
pub(super) unsafe fn create_output_slot(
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
