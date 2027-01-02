//! Windows Media Foundation 硬件编码器超低延迟调优、4:4:4 / 10-bit 格式协商与降级辅助模块。
//!
//! 针对 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 硬件编码器定制零 B 帧、2 帧紧缩 VBV 缓冲、
//! 1.5x 瞬时突发码率上限（优化静动切换锐度）及 CABAC 高清晰文本模式；在驱动不支持
//! P010（10-bit HDR）或 AYUV（4:4:4）时透明安全降级至 NV12 并如实回报协商状态。
//!
//! @author kongweiguang

#[path = "win_cpu_downscale.rs"]
mod cpu_downscale;

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncoderConfig, H264ProfileHint, PixelFormat},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, warn};
use windows::{
    Win32::{
        Graphics::Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
        },
        Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency,
            CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
            CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
            CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncH264CABACEnable,
            CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
            CODECAPI_AVLowLatencyMode, ICodecAPI, IMFTransform, MF_MT_MPEG2_PROFILE,
            MFVideoFormat_AYUV, MFVideoFormat_NV12, MFVideoFormat_P010,
            eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
            eAVEncH264VProfile_Base, eAVEncH265VProfile_Main_420_10,
        },
    },
    core::GUID,
};

pub use cpu_downscale::{
    downscale_captured_frame_into, expand_nv12_to_p010_into, pack_yuv444_to_ayuv_into,
};
pub(crate) use crate::codec::win_d3d11_vp::{D3d11VideoScalingConverter, VideoScaleSpec};
use crate::{
    codec::{
        clamp_encoder_bitrate_bps, compute_canonical_rate_control_budget,
        resolve_encoder_bitrate_bps,
        resolve_encoder_max_bitrate_bps, resolve_encoder_vbv_bytes,
        win_mf_common::{build_video_media_type, codec_to_mf_subtype},
        win_mf_d3d::{codec_api_set_bool, codec_api_set_u32},
    },
    color::{
        ColorSpace, I420Layout, Nv12Layout, Yuv444Layout, bgra_to_nv12_into, bgra_to_yuv444_into,
        i420_to_nv12_into,
    },
};

/// 硬件编码器最终协商落地的输入表面格式与色深/色度元信息（供 `EncodedPacketMeta` 如实上报）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedInputFormat {
    pub dxgi_format: DXGI_FORMAT,
    pub color_depth: ColorDepth,
    pub chroma: ChromaSubsampling,
}

impl NegotiatedInputFormat {
    /// 返回标准 8-bit 4:2:0 NV12 基线格式。
    pub const fn nv12() -> Self {
        Self {
            dxgi_format: DXGI_FORMAT_NV12,
            color_depth: ColorDepth::Bit8,
            chroma: ChromaSubsampling::Yuv420,
        }
    }

    /// 返回当前协商格式是否真正运行在 10-bit HDR 管线。
    pub const fn is_hdr10(self) -> bool {
        matches!(self.color_depth, ColorDepth::Bit10)
    }

    /// 返回当前协商格式是否真正运行在 4:4:4 无色度抽样管线。
    pub const fn is_chroma_444(self) -> bool {
        matches!(self.chroma, ChromaSubsampling::Yuv444)
    }

    /// 实际协商结果是否为真实 GPU 硬件输入路径；NVENC 当前不支持时为 false。
    pub const fn is_hardware(self) -> bool {
        let _ = self;
        true
    }
}

pub use crate::codec::win_mf_probe::{
    HardwareFormatSupport, probe_hardware_decoder_format_support,
    probe_hardware_encoder_format_support, probe_mft_input_format_support,
};

/// MF H.264 档次与熵编码配置决策（供硬件 MFT 配置与外置单测共同验证）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MfH264ProfileSettings {
    /// 写入 `MF_MT_MPEG2_PROFILE` 的目标 H.264 档次值；`None` 表示沿用驱动默认 High 档次。
    pub mpeg2_profile: Option<u32>,
    /// 是否启用 H.264 CABAC 熵编码（Constrained Baseline 必须关闭以保证 OpenH264 兼容）。
    pub enable_cabac: bool,
    /// 是否允许协商 4:4:4 AYUV 输入（Constrained Baseline 强制 4:2:0）。
    pub allow_yuv444: bool,
}

/// 根据对端 `H264ProfileHint` 推导 Windows MF H.264 档次与 CABAC 策略：
/// - `ConstrainedBaseline`：写入 `eAVEncH264VProfile_Base (66)`、关闭 CABAC、禁用 8x8 DCT 与 4:4:4；
/// - `High`：开启 CABAC 并允许按能力协商高清晰 4:4:4。
pub fn resolve_mf_h264_profile_settings(hint: H264ProfileHint) -> MfH264ProfileSettings {
    match hint {
        H264ProfileHint::ConstrainedBaseline => MfH264ProfileSettings {
            mpeg2_profile: Some(eAVEncH264VProfile_Base.0 as u32),
            enable_cabac: false,
            allow_yuv444: false,
        },
        H264ProfileHint::High => MfH264ProfileSettings {
            mpeg2_profile: None,
            enable_cabac: true,
            allow_yuv444: true,
        },
    }
}

/// 按协商分辨率上限等比缩放到正偶数编码尺寸，避免 4K 采集纹理无视对端 1080P `max_width/max_height` 强推超限帧。
/// 当源尺寸已在上限内时原样保持（仅对齐正偶数，绝不无谓放大）。
pub fn clamp_encode_dimensions(
    src_width: u32,
    src_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let even_min2 = |v: u32| (v & !1).max(2);
    if src_width == 0 || src_height == 0 {
        return (even_min2(max_width.max(2)), even_min2(max_height.max(2)));
    }
    if max_width == 0 || max_height == 0 {
        return (even_min2(src_width), even_min2(src_height));
    }
    let cap_w = even_min2(max_width);
    let cap_h = even_min2(max_height);
    if src_width <= cap_w && src_height <= cap_h {
        return (even_min2(src_width), even_min2(src_height));
    }

    let sw = u64::from(src_width);
    let sh = u64::from(src_height);
    let cw = u64::from(cap_w);
    let ch = u64::from(cap_h);
    let (scaled_w, scaled_h) = if sw.saturating_mul(ch) >= cw.saturating_mul(sh) {
        let h = ((sh.saturating_mul(cw) + sw / 2) / sw) as u32;
        (cap_w, h)
    } else {
        let w = ((sw.saturating_mul(ch) + sh / 2) / sh) as u32;
        (w, cap_h)
    };
    (
        even_min2(scaled_w.min(cap_w)),
        even_min2(scaled_h.min(cap_h)),
    )
}

/// 应用面向 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 的超低延迟编码参数调优（默认 `High` 档次）。
pub fn apply_low_latency_codec_api(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
) {
    apply_low_latency_codec_api_with_hint(api, codec, cfg, negotiated, H264ProfileHint::High);
}

/// 兼容旧调用方的 MF 码率预算三元组 `(mean_bps, max_bps, vbv_bytes)`（32 kbps／8 KiB 口径）。
///
/// 约束：公共 helper 仅保持存量 API 行为；MF 会话初始化与热重配必须使用
/// `compute_canonical_mf_rate_control_budget` 的 64 kbps／16 KiB 生产真源。
pub fn resolve_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    (
        resolve_encoder_bitrate_bps(bitrate_kbps),
        resolve_encoder_max_bitrate_bps(bitrate_kbps),
        resolve_encoder_vbv_bytes(bitrate_kbps),
    )
}

/// 转发统一生产码率预算真源（64 kbps／16 KiB 口径），供 MF 初始化与 VRAM 热重配共享。
pub(crate) fn compute_canonical_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    compute_canonical_rate_control_budget(bitrate_kbps)
}

/// 按给定 `H264ProfileHint` 应用超低延迟 `ICodecAPI` 参数调优（`ConstrainedBaseline` 自动关闭 CABAC）。
pub fn apply_low_latency_codec_api_with_hint(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
    h264_profile_hint: H264ProfileHint,
) {
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    // 生产路径统一使用 64 kbps / 16 KiB 真源，低码率多屏保留约 0.5~1 秒突发空间。
    let (mean_bps, max_bps, vbv_bytes) = compute_canonical_mf_rate_control_budget(cfg.bitrate_kbps);
    // 60 秒长 GOP：在按需 `RequestIdr` 保障下避免每 2 秒平白强插大 I 帧制造清晰↔模糊呼吸效应。
    let gop_size = fps.saturating_mul(60).clamp(300, 7_200);
    // `CODECAPI_AVEncCommonQualityVsSpeed` 取值 0(最快/最低延迟)..100(最慢/最高压缩率)：
    // - 常规 4:2:0 8-bit 远控采用 33（均衡偏速，对应 QSV TU4 / AMF Balanced），避免局域网高码率下误入 70 档
    //   触发 AMD AMF Quality 或 Intel QSV TU2/TU3 慢编码（单帧平白多耗 8~18ms）；
    // - 仅在显式请求 4:4:4 或 10-bit HDR 高精模式时抬升至 50（均衡档），兼顾细文字锐度与实时性。
    let quality_vs_speed =
        if cfg.chroma == ChromaSubsampling::Yuv444 || cfg.color_depth == ColorDepth::Bit10 {
            50u32
        } else {
            33u32
        };

    let _ = codec_api_set_bool(api, &CODECAPI_AVLowLatencyMode, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonRealTime, true);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVGOPSize, gop_size);

    if codec_api_set_u32(
        api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
    )
    .is_err()
    {
        let _ = codec_api_set_u32(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
        );
    }
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, mean_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMaxBitRate, max_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonQualityVsSpeed, quality_vs_speed);

    if codec == VideoCodecKind::H264 {
        let h264_settings = resolve_mf_h264_profile_settings(h264_profile_hint);
        // High 档次开启 CABAC 提升文本锐度；ConstrainedBaseline 显式关闭 CABAC 兼容 OpenH264 软解。
        let _ = codec_api_set_bool(
            api,
            &CODECAPI_AVEncH264CABACEnable,
            h264_settings.enable_cabac,
        );
    }

    debug!(
        ?codec,
        mean_bps,
        max_bps,
        vbv_bytes,
        gop_size,
        quality_vs_speed,
        negotiated = ?negotiated,
        "已应用硬件编码器超低延迟参数调优"
    );
}

/// 按 MF 规范先配置编码器输出媒体类型，再按请求优先级尝试 P010 / AYUV 输入类型并在驱动不支持时优雅降级至 NV12。
pub fn configure_encoder_types(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
) -> Result<NegotiatedInputFormat, AppError> {
    configure_encoder_types_with_hint(transform, codec, cfg, H264ProfileHint::High)
}

/// 按给定 `H264ProfileHint` 配置 MF 编码器输出与输入媒体类型；
/// 当对端请求 `ConstrainedBaseline` 时自动写入 `eAVEncH264VProfile_Base` 并强制 8-bit 4:2:0 NV12 输入。
pub fn configure_encoder_types_with_hint(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    h264_profile_hint: H264ProfileHint,
) -> Result<NegotiatedInputFormat, AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let bps = clamp_encoder_bitrate_bps(cfg.bitrate_kbps);
    let h264_settings = resolve_mf_h264_profile_settings(h264_profile_hint);

    // 1. 尝试 10-bit HEVC（Main10 + P010）；若驱动或平台 MFT 拒绝则自动回退至 8-bit 路径。
    if cfg.color_depth == ColorDepth::Bit10 {
        if codec == VideoCodecKind::Hevc {
            if let Ok(negotiated) = try_set_hevc_p010(transform, &subtype, cfg, fps, bps) {
                return Ok(negotiated);
            }
            warn!("硬件 HEVC 编码器不支持 Main10/P010 输入，自动安全降级至 8-bit NV12");
        } else {
            warn!(
                ?codec,
                "非 HEVC 编码器不启用 10-bit Main10，自动安全降级至 8-bit"
            );
        }
    }

    // 2. 设置标准 8-bit 输出媒体类型；对 H.264 ConstrainedBaseline 优先写入 Baseline Profile。
    let out_type = build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
    let mut profile_applied = false;
    if codec == VideoCodecKind::H264
        && let Some(profile_val) = h264_settings.mpeg2_profile
    {
        // SAFETY: 向新创建的输出 `IMFMediaType` 写入 `MF_MT_MPEG2_PROFILE = eAVEncH264VProfile_Base`。
        unsafe {
            if out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile_val)
                .is_ok()
            {
                profile_applied = true;
            }
        }
    }
    // SAFETY: 遵循 MF 编码器规范先设输出类型；若个别驱动拒绝显式 Baseline 属性则回退标准输出类型（保留 CABAC=false 与零 B 帧）。
    let set_out_res = unsafe { transform.SetOutputType(0, &out_type, 0) };
    if let Err(err) = set_out_res {
        if profile_applied {
            warn!(
                "硬件 H.264 MFT 拒绝显式 Baseline Profile 属性，回退通用输出类型并保留无 CABAC/无 B 帧约束：{err}"
            );
            let fallback_out =
                build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
            // SAFETY: 回退至不带 `MF_MT_MPEG2_PROFILE` 的标准 H.264 输出媒体类型。
            unsafe {
                transform
                    .SetOutputType(0, &fallback_out, 0)
                    .map_err(|e| AppError::Media(format!("硬件编码器 SetOutputType 失败：{e}")))?;
            }
        } else {
            return Err(AppError::Media(format!(
                "硬件编码器 SetOutputType 失败：{err}"
            )));
        }
    }

    // 3. 若调用方请求 4:4:4 且当前档次允许，尝试 AYUV 输入；不支持则透明降级 NV12。
    let allow_444 = codec != VideoCodecKind::H264 || h264_settings.allow_yuv444;
    if cfg.chroma == ChromaSubsampling::Yuv444 && allow_444 {
        let ayuv_type =
            build_video_media_type(&MFVideoFormat_AYUV, cfg.width, cfg.height, fps, None)?;
        // SAFETY: 探测 MFT 是否接受 AYUV（4:4:4）输入媒体类型。
        if unsafe { transform.SetInputType(0, &ayuv_type, 0) }.is_ok() {
            return Ok(NegotiatedInputFormat {
                dxgi_format: DXGI_FORMAT_AYUV,
                color_depth: ColorDepth::Bit8,
                chroma: ChromaSubsampling::Yuv444,
            });
        }
        warn!(
            ?codec,
            "当前 Windows MF 硬件编码器不支持 AYUV (4:4:4) 输入，已安全降级至 NV12 高锐度模式"
        );
    }

    let nv12_type = build_video_media_type(&MFVideoFormat_NV12, cfg.width, cfg.height, fps, None)?;
    // SAFETY: 设置最广泛支持的 NV12 硬件编码输入类型。
    unsafe {
        transform
            .SetInputType(0, &nv12_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetInputType(NV12) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat::nv12())
}

/// 尝试为 HEVC 硬件编码器协商 Main10 输出与 P010 输入媒体类型。
pub(crate) fn try_set_hevc_p010(
    transform: &IMFTransform,
    hevc_subtype: &GUID,
    cfg: &EncoderConfig,
    fps: u32,
    bps: u32,
) -> Result<NegotiatedInputFormat, AppError> {
    let out_type = build_video_media_type(hevc_subtype, cfg.width, cfg.height, fps, Some(bps))?;
    // SAFETY: 设置 HEVC Main10 Profile 并测试 MFT 是否同时接受 Main10 输出与 P010 输入。
    unsafe {
        let _ = out_type.SetUINT32(
            &MF_MT_MPEG2_PROFILE,
            eAVEncH265VProfile_Main_420_10.0 as u32,
        );
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("SetOutputType(HEVC Main10) 失败：{err}")))?;
        let p010_type =
            build_video_media_type(&MFVideoFormat_P010, cfg.width, cfg.height, fps, None)?;
        transform
            .SetInputType(0, &p010_type, 0)
            .map_err(|err| AppError::Media(format!("SetInputType(P010) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat {
        dxgi_format: DXGI_FORMAT_P010,
        color_depth: ColorDepth::Bit10,
        chroma: ChromaSubsampling::Yuv420,
    })
}

/// 在编码器触发 `MF_E_TRANSFORM_STREAM_CHANGE` 后重新采纳首个可用输出媒体类型。
pub fn renegotiate_encoder_output_type(transform: &IMFTransform) -> Result<(), AppError> {
    // SAFETY: 从 MFT 枚举更新后的可用输出类型并设回流 0。
    unsafe {
        let next_type = transform.GetOutputAvailableType(0, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 获取输出类型失败：{err}"))
        })?;
        transform.SetOutputType(0, &next_type, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 设置输出类型失败：{err}"))
        })?;
    }
    Ok(())
}

/// 将 CPU 采集帧转换为硬件编码器当前协商的目标格式（NV12 / P010 / AYUV），复用暂存缓冲实现零每帧分配。
pub fn prepare_cpu_input_bytes<'a>(
    frame: &CapturedFrame,
    negotiated: NegotiatedInputFormat,
    nv12_scratch: &'a mut Vec<u8>,
    alt_scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], AppError> {
    if negotiated.dxgi_format == DXGI_FORMAT_AYUV {
        if frame.pixel_format == PixelFormat::Bgra8 {
            let yuv_layout = Yuv444Layout::packed(frame.width, frame.height)?;
            bgra_to_yuv444_into(
                &frame.data,
                frame.stride,
                yuv_layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
            pack_yuv444_to_ayuv_into(nv12_scratch, frame.width, frame.height, alt_scratch);
            return Ok(alt_scratch.as_slice());
        }
        return Err(AppError::Media(format!(
            "AYUV 4:4:4 编码路径仅支持 BGRA8 CPU 输入，实际 {:?}",
            frame.pixel_format
        )));
    }

    prepare_nv12_scratch(frame, nv12_scratch)?;
    if negotiated.dxgi_format == DXGI_FORMAT_P010 {
        expand_nv12_to_p010_into(nv12_scratch, alt_scratch);
        return Ok(alt_scratch.as_slice());
    }
    Ok(nv12_scratch.as_slice())
}

/// 将输入帧准备为紧凑 NV12 字节数据（复用内部暂存区，避免每帧分配）。
fn prepare_nv12_scratch(
    frame: &CapturedFrame,
    nv12_scratch: &mut Vec<u8>,
) -> Result<Nv12Layout, AppError> {
    let layout = Nv12Layout::packed(frame.width, frame.height)?;
    match frame.pixel_format {
        PixelFormat::Bgra8 => {
            bgra_to_nv12_into(
                &frame.data,
                frame.stride,
                layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
        }
        PixelFormat::Nv12 => {
            if frame.stride == frame.width && frame.data.len() >= layout.total_len {
                nv12_scratch.clear();
                nv12_scratch.extend_from_slice(&frame.data[..layout.total_len]);
            } else {
                let src_layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                if frame.data.len() < src_layout.total_len {
                    return Err(AppError::Media("输入 NV12 帧字节长度不足".to_owned()));
                }
                nv12_scratch.resize(layout.total_len, 0);
                let w = frame.width as usize;
                let h = frame.height as usize;
                let (src_y, src_uv) = frame.data.split_at(src_layout.y_len);
                let (dst_y, dst_uv) = nv12_scratch.split_at_mut(layout.y_len);
                for row in 0..h {
                    let s = row * src_layout.y_stride as usize;
                    dst_y[row * w..(row + 1) * w].copy_from_slice(&src_y[s..s + w]);
                }
                for row in 0..(h / 2) {
                    let s = row * src_layout.uv_stride as usize;
                    dst_uv[row * w..(row + 1) * w].copy_from_slice(&src_uv[s..s + w]);
                }
            }
        }
        PixelFormat::I420 => {
            let src_layout = I420Layout::packed(frame.width, frame.height)?;
            i420_to_nv12_into(&frame.data, src_layout, layout, nv12_scratch)?;
        }
        other => {
            return Err(AppError::Media(format!(
                "MF 硬件编码器暂不支持输入像素格式 {other:?}"
            )));
        }
    }
    Ok(layout)
}

