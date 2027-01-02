//! 视频编码器候选链规划、配置归一化与降级原因文案推导。
//!
//! 设计原因：与实际构造编码器实例及运行期恢复状态机拆分，保持纯策略计算与副作用执行职责清晰。
//!
//! @author kongweiguang

use nndesk_application::ports::media::{EncoderConfig, H264ProfileHint};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use super::{
    EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFallbackReason,
    EncoderSelectionRequest,
};

/// 将配置归一化为安全可编码尺寸与合法色彩：过滤奇数宽高与 0 值，并强制 H.264 使用 4:2:0 8-bit。
pub(super) fn normalize_candidate_config(
    codec: VideoCodecKind,
    base: &EncoderConfig,
    force_baseline: bool,
) -> EncoderConfig {
    let mut cfg = base.clone();
    cfg.width = (cfg.width & !1).max(2);
    cfg.height = (cfg.height & !1).max(2);
    if codec == VideoCodecKind::H264 || force_baseline {
        cfg.chroma = ChromaSubsampling::Yuv420;
        cfg.color_depth = ColorDepth::Bit8;
    }
    cfg
}

/// 生成有序且去重的编码器候选链：
/// 请求格式 → 同编码标准基线硬件（HEVC） → 互认 H.264 硬件 → OpenH264 软件兜底。
pub fn plan_encoder_candidates(request: &EncoderSelectionRequest) -> Vec<EncoderCandidate> {
    let mut out: Vec<EncoderCandidate> = Vec::new();
    let peer_allows = |codec: VideoCodecKind| {
        request.peer_supported_codecs.is_empty() || request.peer_supported_codecs.contains(&codec)
    };
    let hardware_allowed =
        request.prefer_hardware && crate::codec::hw_guard::is_hardware_codec_allowed();

    let mut push_unique = |codec, config: EncoderConfig, backend: EncoderBackendChoice| {
        let candidate = EncoderCandidate {
            codec,
            config,
            backend,
            profile_hint: if codec == VideoCodecKind::H264 {
                request.h264_profile_hint
            } else {
                H264ProfileHint::High
            },
        };
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    if !hardware_allowed {
        if peer_allows(VideoCodecKind::H264) {
            push_unique(
                VideoCodecKind::H264,
                normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                EncoderBackendChoice::OpenH264Software,
            );
        }
        return out;
    }

    match request.codec {
        VideoCodecKind::Hevc => {
            if peer_allows(VideoCodecKind::Hevc) {
                let advanced = request.config.chroma == ChromaSubsampling::Yuv444
                    || request.config.color_depth == ColorDepth::Bit10;
                if advanced {
                    push_unique(
                        VideoCodecKind::Hevc,
                        normalize_candidate_config(VideoCodecKind::Hevc, &request.config, false),
                        EncoderBackendChoice::Hardware,
                    );
                }
                push_unique(
                    VideoCodecKind::Hevc,
                    normalize_candidate_config(VideoCodecKind::Hevc, &request.config, true),
                    EncoderBackendChoice::Hardware,
                );
            }
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
        VideoCodecKind::H264 => {
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
        VideoCodecKind::Av1 => {
            // 当前版本 AV1 无可用编码后端，直接走双端互认的 H.264 回退链，避免会话硬失败。
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
    }
    out
}

/// 根据请求与最终生效格式推导唯一的中文降级提示，供 `StreamNegotiation.adjustment_reasons` 使用。
/// 返回 `None` 表示没有发生需要提示用户的降级。
pub fn describe_fallback_reason(
    requested_codec: VideoCodecKind,
    requested_chroma: ChromaSubsampling,
    requested_color_depth: ColorDepth,
    effective: &EffectiveVideoFormat,
) -> Option<String> {
    if requested_codec != effective.codec {
        return Some(match (requested_codec, effective.codec) {
            (VideoCodecKind::Hevc, VideoCodecKind::H264) if effective.hw_accelerated => {
                "HEVC 暂不可用，已自动切换至 H.264。".to_owned()
            }
            (VideoCodecKind::Hevc, VideoCodecKind::H264) => {
                "硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned()
            }
            (_, VideoCodecKind::H264) if effective.hw_accelerated => {
                "所选编码暂不可用，已自动切换至 H.264。".to_owned()
            }
            (_, VideoCodecKind::H264) => {
                "硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned()
            }
            (_, VideoCodecKind::Hevc) if effective.hw_accelerated => {
                "所选编码暂不可用，已自动切换至 HEVC。".to_owned()
            }
            (_, VideoCodecKind::Hevc) => {
                "硬件编码暂不可用，已自动切换至 HEVC 软件编码。".to_owned()
            }
            _ => "所选编码暂不可用，已自动切换为可用编码。".to_owned(),
        });
    }
    let normalized_chroma = if requested_codec == VideoCodecKind::H264 {
        ChromaSubsampling::Yuv420
    } else {
        requested_chroma
    };
    let normalized_depth = if requested_codec == VideoCodecKind::H264 {
        ColorDepth::Bit8
    } else {
        requested_color_depth
    };
    if effective.chroma != normalized_chroma || effective.color_depth != normalized_depth {
        return Some("当前环境暂不支持所选色彩模式，已切换至 4:2:0 8-bit。".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable)
        || (!effective.hw_accelerated
            && effective.codec == VideoCodecKind::H264
            && effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable))
    {
        return Some("硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable) {
        return Some("硬件编码暂不可用，已自动切换至软件编码。".to_owned());
    }
    None
}

/// 将权威生效格式写入协商结果并追加去重原因；保留原有音频/分辨率/显示/既有提示字段。
pub fn apply_effective_format_to_negotiation(
    negotiation: &nndesk_protocol::StreamNegotiation,
    requested_codec: VideoCodecKind,
    requested_chroma: ChromaSubsampling,
    requested_color_depth: ColorDepth,
    effective: &EffectiveVideoFormat,
    runtime_recovered: bool,
) -> nndesk_protocol::StreamNegotiation {
    let mut next = negotiation.clone();
    next.selected_codec = effective.codec;
    next.chroma = effective.chroma;
    next.color_depth = effective.color_depth;
    // 运行期恢复只保留一条「已自动恢复」提示，不再叠加初始降级原因，避免一次事件弹出两条横幅。
    let reason = if runtime_recovered {
        Some(format!(
            "视频编码已自动恢复，当前使用 {}。",
            codec_display_name(effective.codec)
        ))
    } else {
        describe_fallback_reason(
            requested_codec,
            requested_chroma,
            requested_color_depth,
            effective,
        )
    };
    if let Some(reason) = reason
        && !next.adjustment_reasons.contains(&reason)
    {
        next.adjustment_reasons.push(reason);
    }
    next
}

/// 返回编码标准的中文简短名称，用于用户可读提示与日志。
pub const fn codec_display_name(codec: VideoCodecKind) -> &'static str {
    match codec {
        VideoCodecKind::H264 => "H.264",
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
    }
}
