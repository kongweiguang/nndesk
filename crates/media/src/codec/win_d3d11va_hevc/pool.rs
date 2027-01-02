//! `WinD3d11vaHevcDecoder` 的底层 D3D11 视频设备创建、硬件 Profile/Config 真实探测、
//! 128 对齐解码表面池与 DXVA Short Slice 缓冲区提交辅助子模块。
//!
//! @author kongweiguang

use std::{ptr, sync::OnceLock, time::Duration};

use nndesk_session_core::AppError;
use tracing::info;
use windows::{
    Win32::{
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_DECODER, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_SDK_VERSION, D3D11_TEX2D_VDOV,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                D3D11_VDOV_DIMENSION_TEXTURE2D, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
                D3D11_VIDEO_DECODER_BUFFER_DESC,
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
                D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, D3D11_VIDEO_DECODER_BUFFER_TYPE,
                D3D11_VIDEO_DECODER_CONFIG, D3D11_VIDEO_DECODER_DESC,
                D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDecoder,
                ID3D11VideoDecoderOutputView, ID3D11VideoDevice,
            },
            Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
        },
        Media::MediaFoundation::DXVA2_NoEncrypt,
    },
    core::{GUID, HRESULT, Interface},
};

use crate::codec::{
    win_hevc_dxva::{
        DxvaQmatrixHevc, DxvaSliceHevcShort, dxva_struct_bytes, pack_dxva_hevc_bitstream_and_slices,
    },
    win_hevc_syntax::HevcSps,
    win_mf_d3d::select_best_hardware_dxgi_adapter,
};

/// `DXVA_ModeHEVC_VLD_Main_444` 标准 GUID（`{4008018f-f537-4b36-98cf-61af8a2c1a33}`）。
pub const PROFILE_HEVC_VLD_MAIN_444: GUID = GUID::from_u128(0x4008018f_f537_4b36_98cf_61af8a2c1a33);

const HR_E_PENDING: HRESULT = HRESULT(0x8000_000Au32 as i32);
const HR_DXGI_WAS_STILL_DRAWING: HRESULT = HRESULT(0x887A_000Au32 as i32);

pub(crate) type D3dResult<T> = Result<T, (AppError, Option<HRESULT>)>;

/// 将 Windows COM/D3D 错误封装为 `(AppError, Some(HRESULT))` 以供设备丢失判定。
pub(crate) fn d3d_err(ctx: &str, err: windows::core::Error) -> (AppError, Option<HRESULT>) {
    (AppError::Media(format!("{ctx}：{err}")), Some(err.code()))
}

/// 判断 `HRESULT` 是否属于可通过重建 D3D11 设备恢复的 GPU 设备丢失/重置状态。
pub const fn is_dxgi_device_lost_hresult(hr: HRESULT) -> bool {
    matches!(
        hr.0 as u32,
        0x887A_0005 | 0x887A_0006 | 0x887A_0007 | 0x887A_0020
    )
}

/// 本机默认显卡 D3D11VA HEVC 硬解真实支持度探测快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct D3d11vaHevcProbe {
    pub main_nv12: bool,
    pub main_444_ayuv: bool,
}

/// 进程级缓存校验 `ID3D11VideoDevice` 的 `HEVC_VLD_MAIN (NV12)` 与 `HEVC_VLD_Main_444 (AYUV)` 硬解能力。
pub fn probe_d3d11va_hevc_support() -> D3d11vaHevcProbe {
    static PROBE: OnceLock<D3d11vaHevcProbe> = OnceLock::new();
    *PROBE.get_or_init(|| {
        let Ok((_dev, _ctx, vdev, _vctx)) = create_protected_video_device() else {
            return D3d11vaHevcProbe::default();
        };
        let main_nv12 = check_decoder_profile_and_config(
            &vdev,
            D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
            DXGI_FORMAT_NV12,
            1920,
            1080,
        )
        .is_ok();
        let main_444_ayuv = check_decoder_profile_and_config(
            &vdev,
            PROFILE_HEVC_VLD_MAIN_444,
            DXGI_FORMAT_AYUV,
            1920,
            1080,
        )
        .is_ok();
        D3d11vaHevcProbe {
            main_nv12,
            main_444_ayuv,
        }
    })
}

pub(crate) struct DecoderSurfacePool {
    pub key: (u32, u32, usize, u8),
    pub aligned_width: u32,
    pub aligned_height: u32,
    pub decoder: ID3D11VideoDecoder,
    pub texture: ID3D11Texture2D,
    pub views: Vec<ID3D11VideoDecoderOutputView>,
    pub next_cursor: usize,
}

impl DecoderSurfacePool {
    /// 按 SPS 编码尺寸、DPB 深度与色度格式创建 128 对齐解码纹理数组及输出视图。
    pub fn create(
        device: &ID3D11Device,
        vdev: &ID3D11VideoDevice,
        sps: &HevcSps,
        count: usize,
        key: (u32, u32, usize, u8),
    ) -> D3dResult<Self> {
        let (profile, format, label) = if sps.chroma_format_idc == 3 {
            (
                PROFILE_HEVC_VLD_MAIN_444,
                DXGI_FORMAT_AYUV,
                "HEVC Main 4:4:4 AYUV",
            )
        } else {
            (
                D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
                DXGI_FORMAT_NV12,
                "HEVC Main NV12",
            )
        };
        let (desc, config) = check_decoder_profile_and_config(
            vdev,
            profile,
            format,
            sps.coded_width,
            sps.coded_height,
        )?;
        let (aligned_w, aligned_h) = (
            (sps.coded_width + 127) & !127,
            (sps.coded_height + 127) & !127,
        );
        // SAFETY: 按 DXVA HEVC 规范创建 128 对齐 `D3D11_BIND_DECODER` 纹理数组及逐切片输出视图。
        unsafe {
            let decoder = vdev
                .CreateVideoDecoder(&desc, &config)
                .map_err(|e| d3d_err("CreateVideoDecoder", e))?;
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: aligned_w,
                Height: aligned_h,
                MipLevels: 1,
                ArraySize: count as u32,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_DECODER.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            device
                .CreateTexture2D(&tex_desc, None, Some(&mut texture))
                .map_err(|e| d3d_err("创建解码表面池", e))?;
            let texture =
                texture.ok_or_else(|| (AppError::Media("解码纹理为空".to_owned()), None))?;
            let tex_res: ID3D11Resource = texture
                .cast()
                .map_err(|e| d3d_err("解码纹理转 Resource", e))?;
            let mut views = Vec::with_capacity(count);
            for slice in 0..count as u32 {
                let vd = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                    DecodeProfile: profile,
                    ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VDOV { ArraySlice: slice },
                    },
                };
                let mut view = None;
                vdev.CreateVideoDecoderOutputView(&tex_res, &vd, Some(&mut view))
                    .map_err(|e| d3d_err("CreateVideoDecoderOutputView", e))?;
                views.push(view.ok_or_else(|| (AppError::Media("VDOV 为空".to_owned()), None))?);
            }
            info!(
                "D3D11VA {label} 就绪：{}x{}（对齐 {aligned_w}x{aligned_h} x {count} 槽）",
                sps.display_width, sps.display_height
            );
            Ok(Self {
                key,
                aligned_width: aligned_w,
                aligned_height: aligned_h,
                decoder,
                texture,
                views,
                next_cursor: 0,
            })
        }
    }
}

/// 创建带 `VIDEO_SUPPORT` 且开启 `ID3D11Multithread::SetMultithreadProtected(true)` 的硬件设备。
/// 通过 `select_best_hardware_dxgi_adapter(None)` 跳过软件光栅化器与虚拟显示适配器，避免多虚拟屏环境下误选非 GPU 适配器。
pub(crate) fn create_protected_video_device() -> Result<
    (
        ID3D11Device,
        ID3D11DeviceContext,
        ID3D11VideoDevice,
        ID3D11VideoContext,
    ),
    AppError,
> {
    let adapter = select_best_hardware_dxgi_adapter(None)?;
    let (mut device, mut context) = (None, None);
    // SAFETY: 在已过滤虚拟/软件适配器的真实硬件 GPU 上创建支持视频加速的 D3D11 设备并开启多线程锁保护。
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| AppError::Media(format!("D3D11CreateDevice(VIDEO_SUPPORT) 失败：{e}")))?;
        let device = device.ok_or_else(|| AppError::Media("D3D11Device 为空".to_owned()))?;
        let context =
            context.ok_or_else(|| AppError::Media("D3D11DeviceContext 为空".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let vdev = device
            .cast::<ID3D11VideoDevice>()
            .map_err(|e| AppError::Media(format!("不支持 ID3D11VideoDevice：{e}")))?;
        let vctx = context
            .cast::<ID3D11VideoContext>()
            .map_err(|e| AppError::Media(format!("不支持 ID3D11VideoContext：{e}")))?;
        Ok((device, context, vdev, vctx))
    }
}

/// 真实校验 `ID3D11VideoDevice` 是否支持给定解码 Profile、输出格式且至少具备 1 个 `ConfigBitstreamRaw == 1` 配置。
pub fn check_decoder_profile_and_config(
    vdev: &ID3D11VideoDevice,
    profile: GUID,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) -> D3dResult<(D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_CONFIG)> {
    // SAFETY: 只读枚举解码 Profile、校验 `CheckVideoDecoderFormat` 返回布尔真值并检索 Short Slice 配置。
    unsafe {
        let has_profile = (0..vdev.GetVideoDecoderProfileCount())
            .any(|i| vdev.GetVideoDecoderProfile(i).is_ok_and(|g| g == profile));
        let fmt_ok = has_profile
            && vdev
                .CheckVideoDecoderFormat(&profile, format)
                .is_ok_and(|b| b.as_bool());
        if !fmt_ok {
            return Err((
                AppError::Media(format!(
                    "显卡不支持解码 Profile {profile:?} / 格式 {format:?}"
                )),
                None,
            ));
        }
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: profile,
            SampleWidth: width,
            SampleHeight: height,
            OutputFormat: format,
        };
        let count = vdev
            .GetVideoDecoderConfigCount(&desc)
            .map_err(|e| d3d_err("GetVideoDecoderConfigCount", e))?;
        let mut best = None;
        for idx in 0..count {
            let mut cfg = D3D11_VIDEO_DECODER_CONFIG::default();
            if vdev.GetVideoDecoderConfig(&desc, idx, &mut cfg).is_err()
                || cfg.ConfigBitstreamRaw != 1
            {
                continue;
            }
            let plain = cfg.guidConfigBitstreamEncryption == DXVA2_NoEncrypt;
            if best.is_none() || plain {
                best = Some(cfg);
                if plain {
                    break;
                }
            }
        }
        best.map(|cfg| (desc, cfg)).ok_or_else(|| {
            (
                AppError::Media(format!("显卡无 {width}x{height} Short-Slice 解码配置")),
                None,
            )
        })
    }
}

/// 向 `ID3D11VideoContext` 提交单帧 DXVA 图像参数、可选量化矩阵、128B 对齐 Bitstream 与 Short Slice 控制表。
pub(crate) fn submit_dxva_frame_buffers(
    vctx: &ID3D11VideoContext,
    pool: &DecoderSurfacePool,
    surface_idx: usize,
    pic_params_bytes: &[u8],
    qmatrix: Option<&DxvaQmatrixHevc>,
    slices: &[&[u8]],
) -> D3dResult<()> {
    // SAFETY: 配对 `DecoderBeginFrame` / `DecoderEndFrame` 与每个 `GetDecoderBuffer` / `ReleaseDecoderBuffer`。
    unsafe {
        let mut tries = 0u32;
        loop {
            match vctx.DecoderBeginFrame(&pool.decoder, &pool.views[surface_idx], 0, None) {
                Ok(()) => break,
                Err(e)
                    if matches!(e.code(), HR_E_PENDING | HR_DXGI_WAS_STILL_DRAWING)
                        && tries < 200 =>
                {
                    tries += 1;
                    std::thread::sleep(Duration::from_micros(500));
                }
                Err(e) => return Err(d3d_err("DecoderBeginFrame", e)),
            }
        }
        let submit_res = upload_all_buffers(vctx, pool, pic_params_bytes, qmatrix, slices);
        let end_res = vctx.DecoderEndFrame(&pool.decoder);
        submit_res?;
        end_res.map_err(|e| d3d_err("DecoderEndFrame", e))
    }
}

/// 在 `DecoderBeginFrame` 作用域内依次上传图像参数、可选量化矩阵、128B 对齐比特流与短切片控制块。
unsafe fn upload_all_buffers(
    vctx: &ID3D11VideoContext,
    pool: &DecoderSurfacePool,
    pic_params_bytes: &[u8],
    qmatrix: Option<&DxvaQmatrixHevc>,
    slices: &[&[u8]],
) -> D3dResult<()> {
    // SAFETY: 调用方已处于 `DecoderBeginFrame` 作用域内，所有映射指针均先校验容量再拷贝并立即释放。
    unsafe {
        let mut descs = Vec::with_capacity(4);
        descs.push(upload_single_buffer(
            vctx,
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
            pic_params_bytes,
        )?);
        if let Some(qm) = qmatrix {
            descs.push(upload_single_buffer(
                vctx,
                &pool.decoder,
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                dxva_struct_bytes(qm),
            )?);
        }
        let (mut bs_cap, mut bs_ptr) = (0u32, ptr::null_mut());
        vctx.GetDecoderBuffer(
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
            &mut bs_cap,
            &mut bs_ptr,
        )
        .map_err(|e| d3d_err("GetDecoderBuffer(Bitstream)", e))?;
        if bs_ptr.is_null() || bs_cap == 0 {
            let _ = vctx.ReleaseDecoderBuffer(&pool.decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
            return Err((
                AppError::Media("驱动返回空 Bitstream 缓冲区".to_owned()),
                None,
            ));
        }
        let dst = std::slice::from_raw_parts_mut(bs_ptr.cast::<u8>(), bs_cap as usize);
        let packed = pack_dxva_hevc_bitstream_and_slices(slices, dst);
        let rel = vctx.ReleaseDecoderBuffer(&pool.decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
        let (aligned_bytes, slice_ctls) = packed.map_err(|e| (e, None))?;
        rel.map_err(|e| d3d_err("ReleaseDecoderBuffer(Bitstream)", e))?;
        descs.push(D3D11_VIDEO_DECODER_BUFFER_DESC {
            BufferType: D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
            DataSize: aligned_bytes as u32,
            ..Default::default()
        });
        let ctl_bytes = std::slice::from_raw_parts(
            slice_ctls.as_ptr().cast::<u8>(),
            slice_ctls.len() * std::mem::size_of::<DxvaSliceHevcShort>(),
        );
        descs.push(upload_single_buffer(
            vctx,
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
            ctl_bytes,
        )?);
        vctx.SubmitDecoderBuffers(&pool.decoder, &descs)
            .map_err(|e| d3d_err("SubmitDecoderBuffers", e))
    }
}

/// 映射单个 DXVA 解码缓冲区、写入字节切片并立即配对 `ReleaseDecoderBuffer`。
unsafe fn upload_single_buffer(
    vctx: &ID3D11VideoContext,
    decoder: &ID3D11VideoDecoder,
    kind: D3D11_VIDEO_DECODER_BUFFER_TYPE,
    bytes: &[u8],
) -> D3dResult<D3D11_VIDEO_DECODER_BUFFER_DESC> {
    // SAFETY: 映射单个驱动缓冲区并配对 `ReleaseDecoderBuffer`。
    unsafe {
        let (mut cap, mut raw) = (0u32, ptr::null_mut());
        vctx.GetDecoderBuffer(decoder, kind, &mut cap, &mut raw)
            .map_err(|e| d3d_err("GetDecoderBuffer", e))?;
        if raw.is_null() || (cap as usize) < bytes.len() {
            let _ = vctx.ReleaseDecoderBuffer(decoder, kind);
            return Err((
                AppError::Media(format!(
                    "解码缓冲 {:?} 容量不足：{cap} < {}",
                    kind.0,
                    bytes.len()
                )),
                None,
            ));
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), raw.cast::<u8>(), bytes.len());
        vctx.ReleaseDecoderBuffer(decoder, kind)
            .map_err(|e| d3d_err("ReleaseDecoderBuffer", e))?;
        Ok(D3D11_VIDEO_DECODER_BUFFER_DESC {
            BufferType: kind,
            DataSize: bytes.len() as u32,
            ..Default::default()
        })
    }
}

/// 按需懒分配或复用单层 128 对齐 `DXGI_FORMAT_NV12` CPU 可读 Staging 纹理。
pub(crate) fn ensure_nv12_staging(
    device: &ID3D11Device,
    cache: &mut Option<(u32, u32, ID3D11Texture2D)>,
    aligned_w: u32,
    aligned_h: u32,
) -> D3dResult<ID3D11Texture2D> {
    if let Some((w, h, tex)) = cache.as_ref()
        && *w == aligned_w
        && *h == aligned_h
    {
        return Ok(tex.clone());
    }
    let stg_desc = D3D11_TEXTURE2D_DESC {
        Width: aligned_w,
        Height: aligned_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut stg = None;
    // SAFETY: 创建单层 NV12 CPU 可读 Staging 纹理供解码回读复用。
    unsafe {
        device
            .CreateTexture2D(&stg_desc, None, Some(&mut stg))
            .map_err(|e| d3d_err("创建 NV12 Staging", e))?;
    }
    let stg = stg.ok_or_else(|| (AppError::Media("NV12 Staging 为空".to_owned()), None))?;
    *cache = Some((aligned_w, aligned_h, stg.clone()));
    Ok(stg)
}

/// 在同一解码纹理数组切片间拷贝最新有效参考帧内容到替身参考槽位，防止未初始化显存花屏。
pub(crate) fn copy_stand_in_texture_slices(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    src_slice: u32,
    dst_slices: impl IntoIterator<Item = u32>,
) {
    if let Ok(tex_res) = texture.cast::<ID3D11Resource>() {
        for dst_slice in dst_slices {
            // SAFETY: 同一解码纹理数组不同切片间 VRAM 拷贝填充替身帧，杜绝未初始化花屏。
            unsafe {
                context
                    .CopySubresourceRegion(&tex_res, dst_slice, 0, 0, 0, &tex_res, src_slice, None);
            }
        }
    }
}
