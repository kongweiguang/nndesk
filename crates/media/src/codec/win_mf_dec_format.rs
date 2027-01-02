//! Windows Media Foundation 硬件解码器输入/输出媒体类型精确协商、比特流 SPS 位深/色度嗅探与表面提取辅助模块。
//!
//! 设计原因：修复旧实现按驱动 `GetOutputAvailableType` 枚举顺序盲选首个子类型（常在 8-bit 4:2:0 流上误选 `P010`
//! 导致 `try_convert_dxgi_nv12_direct_to_bgra` 零中转快路径失效）的根因缺陷。本模块先完整收集驱动候选列表，
//! 再严格按输入流真实位深与色度子采样优先级挑选匹配子类型（8-bit 4:2:0 必优先 `NV12`）。
//!
//! @author kongweiguang

use std::ptr;

use nndesk_proto::VideoCodecKind;
use nndesk_session_core::AppError;
use windows::{
    Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFDXGIBuffer, IMFMediaBuffer, IMFMediaType, IMFTransform,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
        MFCreateMediaType, MFMediaType_Video, MFVideoArea, MFVideoFormat_AYUV, MFVideoFormat_I420,
        MFVideoFormat_IYUV, MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoInterlace_Progressive,
    },
    core::{GUID, Interface},
};

use crate::{
    codec::{
        annex_b::iter_annex_b_nals,
        win_hevc_syntax::{
            BitReader, HevcSps, NAL_SPS, hevc_nal_type, split_hevc_annex_b_nals, unescape_rbsp,
        },
        win_mf_common::{
            codec_to_mf_subtype, get_attr_struct, get_attr_u32, get_attr_u64, pack_u64, unpack_u64,
        },
        win_mf_d3d::{
            DecodedSurfaceLayout, DirectBgraOutputSpec, MfD3d11Context, StagingTextureCache,
            copy_dxgi_surface_to_scratch, copy_i420_planar_strided, copy_packed_rows_strided,
            copy_semiplanar_strided,
        },
    },
    color::{
        AyuvLayout, ColorSpace, I420Layout, Nv12Layout, P010Layout, ayuv_to_bgra_into,
        i420_to_bgra_into, nv12_planes_to_bgra_into_with_scratch, p010_to_bgra_into,
    },
};

/// 硬件解码器当前协商落地的输出像素格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecoderPixelFormat {
    Nv12,
    P010,
    Ayuv,
    I420,
}

impl DecoderPixelFormat {
    /// 返回有效像素宽对应的单行字节数。
    pub const fn row_bytes(self, width: u32) -> u32 {
        match self {
            Self::Nv12 | Self::I420 => width,
            Self::P010 => width.saturating_mul(2),
            Self::Ayuv => width.saturating_mul(4),
        }
    }

    /// 构造对应的紧凑回读表面布局元数据。
    pub const fn into_surface_layout(self, stride_bytes: u32) -> DecodedSurfaceLayout {
        match self {
            Self::Nv12 => DecodedSurfaceLayout::Nv12 { stride_bytes },
            Self::P010 => DecodedSurfaceLayout::P010 { stride_bytes },
            Self::Ayuv => DecodedSurfaceLayout::Ayuv { stride_bytes },
            Self::I420 => DecodedSurfaceLayout::I420 { stride_bytes },
        }
    }

    /// 将 Media Foundation 视频子类型 GUID 映射为受支持的解码输出格式。
    pub fn from_mf_subtype(subtype: GUID) -> Option<Self> {
        if subtype == MFVideoFormat_NV12 {
            Some(Self::Nv12)
        } else if subtype == MFVideoFormat_P010 {
            Some(Self::P010)
        } else if subtype == MFVideoFormat_AYUV {
            Some(Self::Ayuv)
        } else if subtype == MFVideoFormat_IYUV || subtype == MFVideoFormat_I420 {
            Some(Self::I420)
        } else {
            None
        }
    }
}

/// 输入压缩视频流经 SPS 嗅探得到的真实位深与色度子采样提示（默认 8-bit 4:2:0）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamFormatHint {
    pub bit_depth: u8,
    pub chroma_format_idc: u8,
}

impl Default for StreamFormatHint {
    /// 返回默认 8-bit 4:2:0 主流桌面编码流格式提示。
    fn default() -> Self {
        Self {
            bit_depth: 8,
            chroma_format_idc: 1,
        }
    }
}

/// 解码回读与软件色彩空间转换共用的可复用暂存缓冲集合。
#[derive(Default)]
pub(crate) struct DecoderScratchBuffers {
    pub(crate) surface: Vec<u8>,
    pub(crate) uv: Vec<u8>,
    pub(crate) p010_u16: Vec<u16>,
}

/// 解码输出表面拷贝几何参数规格。
#[derive(Clone, Copy, Debug)]
pub(crate) struct SurfaceExtractSpec {
    pub(crate) output_format: OutputFormatInfo,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) coded_h: u32,
}

/// 解码输出视频几何与步长参数。
#[derive(Clone, Copy, Debug)]
pub(crate) struct OutputFormatInfo {
    pub pixel_format: DecoderPixelFormat,
    pub coded_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub stride: u32,
}

/// 按输入流真实位深与色度给出严格的输出子类型优先序列（8-bit 4:2:0 必优先 `NV12` 以命中 GPU 快路径）。
pub const fn preferred_decoder_output_order(hint: StreamFormatHint) -> [DecoderPixelFormat; 4] {
    use DecoderPixelFormat::{Ayuv, I420, Nv12, P010};
    if hint.chroma_format_idc == 3 {
        [Ayuv, Nv12, P010, I420]
    } else if hint.bit_depth > 8 {
        [P010, Nv12, Ayuv, I420]
    } else {
        [Nv12, P010, Ayuv, I420]
    }
}

/// 从驱动按任意顺序枚举出的候选像素格式切片中，按 `hint` 真实位深与色度挑选最优候选下标。
pub fn choose_best_decoder_output_index(
    available: &[DecoderPixelFormat],
    hint: StreamFormatHint,
) -> Option<usize> {
    for wanted in preferred_decoder_output_order(hint) {
        if let Some(idx) = available.iter().position(|&cand| cand == wanted) {
            return Some(idx);
        }
    }
    None
}

/// 嗅探 Annex-B 数据包中的 H.264 / HEVC SPS，提取真实位深与 `chroma_format_idc`；未携带 SPS 时返回 `None`。
pub fn sniff_packet_stream_format(
    codec: VideoCodecKind,
    annex_b: &[u8],
) -> Option<StreamFormatHint> {
    match codec {
        VideoCodecKind::Hevc => split_hevc_annex_b_nals(annex_b)
            .into_iter()
            .filter(|nal| hevc_nal_type(nal) == Some(NAL_SPS))
            .filter_map(|nal| HevcSps::parse(nal).ok())
            .map(|sps| StreamFormatHint {
                bit_depth: sps.bit_depth_luma,
                chroma_format_idc: sps.chroma_format_idc,
            })
            .next_back(),
        VideoCodecKind::H264 => iter_annex_b_nals(annex_b)
            .into_iter()
            .filter(|n| n.body.len() >= 4 && (n.body[0] & 0x1F) == 7)
            .filter_map(|n| parse_h264_sps_hint(n.body))
            .next_back(),
        VideoCodecKind::Av1 => None,
    }
}

/// 浅解析 H.264 SPS NAL 的 `chroma_format_idc` 与亮度位深提示。
fn parse_h264_sps_hint(sps_nal: &[u8]) -> Option<StreamFormatHint> {
    let profile_idc = *sps_nal.get(1)?;
    let rb = unescape_rbsp(sps_nal.get(4..)?, 128);
    let mut r = BitReader::new(&rb);
    let _sps_id = r.ue_max(31).ok()?;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.ue_max(3).ok()? as u8;
        if chroma_format_idc == 3 {
            let _ = r.flag().ok()?;
        }
        let bit_depth = r.ue_max(6).ok()? as u8 + 8;
        Some(StreamFormatHint {
            bit_depth,
            chroma_format_idc,
        })
    } else {
        Some(StreamFormatHint::default())
    }
}

/// 配置硬件解码器输入压缩媒体类型（H.264 / HEVC）。
pub(crate) fn configure_decoder_input_type(
    transform: &IMFTransform,
    codec: VideoCodecKind,
) -> Result<(), AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    // SAFETY: 构造输入媒体类型并绑定到流 0，附带 1080p@60 初始占位供 HEVC MFT 启动期枚举输出类型。
    unsafe {
        let in_type: IMFMediaType = MFCreateMediaType()
            .map_err(|err| AppError::Media(format!("MFCreateMediaType(dec_in) 失败：{err}")))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| AppError::Media(format!("设置解码输入主类型失败：{err}")))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|err| AppError::Media(format!("设置解码输入子类型失败：{err}")))?;
        let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(1920, 1080));
        let _ = in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(60, 1));
        let _ = in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
        let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        transform
            .SetInputType(0, &in_type, 0)
            .map_err(|err| AppError::Media(format!("硬件解码器 SetInputType 失败：{err}")))
    }
}

/// 收集解码器全部可用输出媒体类型，严格按 `hint` 位深与色度优先级而非驱动枚举顺序设置输出格式。
pub(crate) fn select_decoder_output_type(
    transform: &IMFTransform,
    hint: StreamFormatHint,
) -> Result<OutputFormatInfo, AppError> {
    let mut candidates: Vec<(IMFMediaType, DecoderPixelFormat)> = Vec::new();
    // SAFETY: 先无副作用完整枚举流 0 的可用输出类型，再按 `preferred_decoder_output_order` 择优绑定。
    unsafe {
        for idx in 0..128u32 {
            let Ok(mt) = transform.GetOutputAvailableType(0, idx) else {
                break;
            };
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE)
                && let Some(fmt) = DecoderPixelFormat::from_mf_subtype(sub)
            {
                candidates.push((mt, fmt));
            }
        }
        let mut last_error = String::new();
        for wanted in preferred_decoder_output_order(hint) {
            for (candidate, pixel_format) in &candidates {
                if *pixel_format != wanted {
                    continue;
                }
                if let Err(err) = transform.SetOutputType(0, candidate, 0) {
                    last_error = format!("{pixel_format:?}: {err}");
                    continue;
                }
                let active = transform
                    .GetOutputCurrentType(0)
                    .unwrap_or_else(|_| candidate.clone());
                let active_attrs = active.cast().map_err(|err| {
                    AppError::Media(format!("转换输出媒体类型 IMFAttributes 失败：{err}"))
                })?;
                let (coded_w, coded_h) =
                    get_attr_u64(&active_attrs, &MF_MT_FRAME_SIZE).map_or((0, 0), unpack_u64);
                let (disp_w, disp_h) =
                    get_attr_struct::<MFVideoArea>(&active_attrs, &MF_MT_MINIMUM_DISPLAY_APERTURE)
                        .map_or((coded_w, coded_h), |area| {
                            (
                                (area.Area.cx.max(0) as u32).min(coded_w.max(1)),
                                (area.Area.cy.max(0) as u32).min(coded_h.max(1)),
                            )
                        });
                let min_stride = pixel_format.row_bytes(coded_w);
                let stride = get_attr_u32(&active_attrs, &MF_MT_DEFAULT_STRIDE)
                    .map(|raw| (raw as i32).unsigned_abs())
                    .filter(|&s| s >= min_stride)
                    .unwrap_or(min_stride);
                return Ok(OutputFormatInfo {
                    pixel_format: *pixel_format,
                    coded_height: coded_h,
                    display_width: if disp_w == 0 { coded_w } else { disp_w },
                    display_height: if disp_h == 0 { coded_h } else { disp_h },
                    stride,
                });
            }
        }
        Err(AppError::Media(format!(
            "硬件解码器未提供兼容的 NV12 / P010 / AYUV / IYUV 输出媒体类型（{last_error}）"
        )))
    }
}

/// 将解码器输出缓冲（`IMFDXGIBuffer` / `IMF2DBuffer` / 线性缓冲）规范化复制到 `surface_scratch`。
pub(crate) fn extract_decoder_surface_to_scratch(
    buffer: &IMFMediaBuffer,
    d3d11: Option<&MfD3d11Context>,
    staging: &mut StagingTextureCache,
    spec: SurfaceExtractSpec,
    surface_scratch: &mut Vec<u8>,
) -> Result<DecodedSurfaceLayout, AppError> {
    let SurfaceExtractSpec {
        output_format,
        width,
        height,
        coded_h,
    } = spec;
    if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>()
        && let Some(d3d) = d3d11
        && let Ok(layout) =
            copy_dxgi_surface_to_scratch(d3d, staging, &dxgi_buf, width, height, surface_scratch)
    {
        return Ok(layout);
    }

    let fmt = output_format.pixel_format;
    let row_bytes = fmt.row_bytes(width) as usize;
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let (mut scan0, mut pitch) = (ptr::null_mut(), 0i32);
        // SAFETY: 配对 `Lock2D` / `Unlock2D`，拒绝负 pitch 防止高地址越界。
        if unsafe { buf2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
            let res = if !scan0.is_null() && pitch > 0 && (pitch as usize) >= row_bytes {
                unsafe {
                    copy_decoder_surface_bytes(
                        fmt,
                        scan0,
                        pitch as usize,
                        coded_h as usize,
                        row_bytes,
                        height as usize,
                        surface_scratch,
                    );
                }
                Ok(fmt.into_surface_layout(row_bytes as u32))
            } else {
                Err(AppError::Media(format!(
                    "Lock2D 步长非法：pitch={pitch}, min={row_bytes}"
                )))
            };
            let _ = unsafe { buf2d.Unlock2D() };
            if res.is_ok() {
                return res;
            }
        }
    }

    let (mut raw_ptr, mut cur_len) = (ptr::null_mut(), 0u32);
    // SAFETY: 锁定线性缓冲并验证总字节数覆盖全部平面后拷贝，随后立即 `Unlock`。
    unsafe {
        buffer
            .Lock(&mut raw_ptr, None, Some(&mut cur_len))
            .map_err(|err| AppError::Media(format!("IMFMediaBuffer::Lock 失败：{err}")))?;
    }
    let stride = (output_format.stride as usize).max(row_bytes);
    let (ch, h) = (coded_h as usize, height as usize);
    let needed = match fmt {
        DecoderPixelFormat::Nv12 | DecoderPixelFormat::P010 => stride.checked_mul(ch + h / 2),
        DecoderPixelFormat::I420 => stride
            .checked_mul(ch)
            .and_then(|y| (stride / 2).checked_mul(ch / 2 + h / 2)?.checked_add(y)),
        DecoderPixelFormat::Ayuv => stride.checked_mul(h),
    };
    let result = if !raw_ptr.is_null()
        && let Some(min_bytes) = needed
        && (cur_len as usize) >= min_bytes
    {
        unsafe {
            copy_decoder_surface_bytes(
                fmt,
                raw_ptr,
                stride,
                coded_h as usize,
                row_bytes,
                height as usize,
                surface_scratch,
            );
        }
        Ok(fmt.into_surface_layout(row_bytes as u32))
    } else {
        Err(AppError::Media(format!(
            "线性 {fmt:?} 输出长度不足：actual={cur_len}, needed={needed:?}"
        )))
    };
    let _ = unsafe { buffer.Unlock() };
    result
}

/// 将 `scratch.surface` 中已规整布局的 YUV 数据转换为 BGRA8 写入 `dst_bgra`。
pub(crate) fn convert_scratch_surface_to_bgra(
    layout: DecodedSurfaceLayout,
    out: DirectBgraOutputSpec,
    scratch: &mut DecoderScratchBuffers,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let (width, height, bgra_stride) = (out.width, out.height, out.bgra_stride);
    match layout {
        DecodedSurfaceLayout::Nv12 { stride_bytes } => {
            let l = Nv12Layout::with_strides(width, height, stride_bytes, stride_bytes)?;
            nv12_planes_to_bgra_into_with_scratch(
                &scratch.surface[..l.y_len],
                &scratch.surface[l.y_len..l.total_len],
                l,
                ColorSpace::Bt709Limited,
                bgra_stride,
                &mut scratch.uv,
                dst_bgra,
            )
        }
        DecodedSurfaceLayout::P010 { stride_bytes } => {
            let l = P010Layout::with_byte_strides(width, height, stride_bytes, stride_bytes)?;
            p010_to_bgra_into(
                &scratch.surface,
                l,
                ColorSpace::Bt709Limited,
                bgra_stride,
                &mut scratch.p010_u16,
                dst_bgra,
            )
        }
        DecodedSurfaceLayout::Ayuv { stride_bytes } => {
            let l = AyuvLayout::with_stride(width, height, stride_bytes)?;
            ayuv_to_bgra_into(
                &scratch.surface,
                l,
                ColorSpace::Bt709Limited,
                bgra_stride,
                dst_bgra,
            )
        }
        DecodedSurfaceLayout::I420 { stride_bytes } => {
            let l = I420Layout::with_strides(
                width,
                height,
                stride_bytes,
                stride_bytes / 2,
                stride_bytes / 2,
            )?;
            i420_to_bgra_into(
                &scratch.surface,
                l,
                ColorSpace::Bt709Limited,
                bgra_stride,
                dst_bgra,
            )
        }
    }
}

/// 按解码表面像素格式将步长对齐平面紧密拷贝至 `dst_bytes`。
unsafe fn copy_decoder_surface_bytes(
    fmt: DecoderPixelFormat,
    src_base: *const u8,
    src_stride: usize,
    coded_h: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    // SAFETY: 调用方已验证 `src_base` 非空且缓冲区大小覆盖目标平面扫描行。
    unsafe {
        match fmt {
            DecoderPixelFormat::Nv12 | DecoderPixelFormat::P010 => {
                copy_semiplanar_strided(
                    src_base, src_stride, coded_h, row_bytes, height, dst_bytes,
                );
            }
            DecoderPixelFormat::I420 => {
                copy_i420_planar_strided(
                    src_base, src_stride, coded_h, row_bytes, height, dst_bytes,
                );
            }
            DecoderPixelFormat::Ayuv => {
                copy_packed_rows_strided(src_base, src_stride, row_bytes, height, dst_bytes);
            }
        }
    }
}
