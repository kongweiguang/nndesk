//! 单流视频编码器候选策略与权威生效格式状态机。
//!
//! 设计原因：
//! - 过去 `EncoderFactory::create` 只做同编码标准的后端回退，HEVC/AV1 初始化失败会直接让会话断开；
//! - 协商配置不等于已成功建立的编码管线，上层必须使用本模块返回的 `EffectiveVideoFormat` 作为
//!   协商、遥测、帧头与恢复决策的唯一真值；
//! - 候选链显式区分硬件与 OpenH264 软编，避免工厂内部隐式二次尝试破坏回退顺序、导致重复占用硬件会话。
//!
//! @author kongweiguang

mod plan;

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, VideoEncoder},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use self::plan::normalize_candidate_config;
pub use self::plan::{
    apply_effective_format_to_negotiation, codec_display_name, describe_fallback_reason,
    plan_encoder_candidates,
};
use crate::codec::{CodecBackendKind, EncoderFactory};

/// 编码器降级/恢复原因分类；必须在产生失败的位置归类，禁止上层解析本地化错误字符串。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderFallbackReason {
    /// 同一编码标准内高保真格式不可用（如 HEVC 4:4:4 / 10-bit 降级为 4:2:0 8-bit）。
    FormatUnavailable,
    /// 请求的编码标准在本地或对端不可用（如 HEVC / AV1 不可用）。
    CodecUnavailable,
    /// 硬件编码器初始化失败或当前资源不可分配。
    HardwareUnavailable,
    /// 运行期编码持续失败触发恢复。
    RuntimeFailure,
}

impl EncoderFallbackReason {
    /// 返回用于结构化日志的固定英文标签，避免日志解析依赖中文文案。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FormatUnavailable => "format_unavailable",
            Self::CodecUnavailable => "codec_unavailable",
            Self::HardwareUnavailable => "hardware_unavailable",
            Self::RuntimeFailure => "runtime_failure",
        }
    }
}

/// 单条视频流当前实际生效的编码与色彩格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveVideoFormat {
    pub codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub hw_accelerated: bool,
    pub fallback_reason: Option<EncoderFallbackReason>,
}

impl EffectiveVideoFormat {
    /// 由编码标准与配置推导保守的生效格式；H.264 按产品策略强制 4:2:0 8-bit。
    pub fn baseline_for(codec: VideoCodecKind, config: &EncoderConfig) -> Self {
        let (chroma, color_depth) = if codec == VideoCodecKind::H264 {
            (ChromaSubsampling::Yuv420, ColorDepth::Bit8)
        } else {
            (config.chroma, config.color_depth)
        };
        Self {
            codec,
            chroma,
            color_depth,
            hw_accelerated: false,
            fallback_reason: None,
        }
    }
}

/// 候选用哪一类后端构造，确保硬件尝试与软编尝试互不混淆。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderBackendChoice {
    Hardware,
    OpenH264Software,
}

/// 单个合法编码器候选：已归一化维度/像素格式并携带 H.264 档次提示。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderCandidate {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub backend: EncoderBackendChoice,
    pub profile_hint: H264ProfileHint,
}

/// 单流编码器选择请求。
#[derive(Clone, Debug)]
pub struct EncoderSelectionRequest {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub prefer_hardware: bool,
    pub peer_supported_codecs: Vec<VideoCodecKind>,
    pub h264_profile_hint: H264ProfileHint,
    /// 运行期恢复时跳过当前生效候选及其之前的候选，防止重新选中刚失败的硬件路径。
    pub resume_after: Option<EffectiveVideoFormat>,
}

impl EncoderSelectionRequest {
    /// 构造常规启动/热重配请求。
    pub fn new(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
        peer_supported_codecs: Vec<VideoCodecKind>,
        h264_profile_hint: H264ProfileHint,
    ) -> Self {
        Self {
            codec,
            config,
            prefer_hardware,
            peer_supported_codecs,
            h264_profile_hint,
            resume_after: None,
        }
    }

    /// 构造运行期持久失败后的下一候选恢复请求。
    pub fn for_recovery(
        current: EffectiveVideoFormat,
        config: EncoderConfig,
        prefer_hardware: bool,
        peer_supported_codecs: Vec<VideoCodecKind>,
        h264_profile_hint: H264ProfileHint,
    ) -> Self {
        Self {
            codec: current.codec,
            config,
            prefer_hardware,
            peer_supported_codecs,
            h264_profile_hint,
            resume_after: Some(current),
        }
    }
}

/// 成功构造出的编码器及其权威生效配置。
pub struct SelectedEncoder {
    pub encoder: Box<dyn VideoEncoder>,
    pub effective: EffectiveVideoFormat,
    pub config: EncoderConfig,
    pub backend: CodecBackendKind,
    pub profile_hint: H264ProfileHint,
}

/// 测试/组合根可注入的候选构造器；生产路径默认使用 `EncoderFactory`。
pub type EncoderSelectionOverride = std::sync::Arc<
    dyn Fn(&EncoderCandidate) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError>
        + Send
        + Sync,
>;

/// 判断候选项是否匹配当前生效格式，用于运行期恢复时跳过已失败候选。
fn candidate_matches_effective(
    candidate: &EncoderCandidate,
    current: &EffectiveVideoFormat,
) -> bool {
    candidate.codec == current.codec
        && candidate.config.chroma == current.chroma
        && candidate.config.color_depth == current.color_depth
        && (candidate.backend == EncoderBackendChoice::Hardware) == current.hw_accelerated
}

/// 执行候选选择并返回权威生效格式与可用编码器。
///
/// 约束：
/// - 每次构造候选前检查取消信号，取消后不再申请任何硬件/软件资源；
/// - 候选构造失败或返回类型/加速属性与候选不一致时先释放实例再进入下一候选；
/// - 硬件候选必须同时满足后端声明与实际编码器 `is_hardware()`，杜绝虚报硬件加速。
pub fn select_encoder(
    request: &EncoderSelectionRequest,
    override_ctor: Option<&EncoderSelectionOverride>,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<SelectedEncoder, AppError> {
    let mut candidates = plan_encoder_candidates(request);
    if let Some(current) = request.resume_after
        && let Some(match_idx) = candidates
            .iter()
            .position(|candidate| candidate_matches_effective(candidate, &current))
    {
        candidates.drain(..=match_idx);
    }

    if candidates.is_empty() {
        return Err(AppError::Media(format!(
            "当前环境与对端没有共同可用的视频编码器（请求 {:?}，对端支持 {:?}）",
            request.codec, request.peer_supported_codecs
        )));
    }

    let mut saw_hardware_failure = false;
    let mut last_error: Option<AppError> = None;
    let mut attempted = 0usize;
    let req_norm = normalize_candidate_config(request.codec, &request.config, false);

    for candidate in &candidates {
        if cancelled.is_some_and(|is_cancelled| is_cancelled()) {
            return Err(AppError::Cancelled(
                "视频编码器候选选择已取消，不再申请剩余编码资源".to_owned(),
            ));
        }
        attempted = attempted.saturating_add(1);
        let built = match override_ctor {
            Some(ctor) => ctor(candidate),
            None => match candidate.backend {
                EncoderBackendChoice::Hardware => {
                    EncoderFactory::create_hardware_with_profile_hint(
                        candidate.codec,
                        candidate.config.clone(),
                        candidate.profile_hint,
                    )
                }
                EncoderBackendChoice::OpenH264Software => {
                    EncoderFactory::create_software_h264(candidate.config.clone())
                }
            },
        };
        match built {
            Ok((backend, encoder)) => {
                let wants_hw = candidate.backend == EncoderBackendChoice::Hardware;
                let accel_matches = if wants_hw {
                    backend.is_hardware() && encoder.is_hardware()
                } else {
                    !backend.is_hardware() && !encoder.is_hardware()
                };
                if encoder.kind() != candidate.codec || !accel_matches {
                    saw_hardware_failure |= wants_hw && !accel_matches;
                    tracing::warn!(
                        requested = ?candidate.codec,
                        produced = ?encoder.kind(),
                        backend = ?backend,
                        is_hardware = encoder.is_hardware(),
                        "候选编码器返回的编码标准或硬软属性不符合策略，释放后继续下一候选"
                    );
                    continue;
                }
                let mut effective =
                    EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
                let negotiated = encoder.negotiated_config();
                if let Some(ref neg) = negotiated
                    && candidate.codec != VideoCodecKind::H264
                {
                    effective.chroma = neg.chroma;
                    effective.color_depth = neg.color_depth;
                }
                effective.hw_accelerated = backend.is_hardware() && encoder.is_hardware();
                let cand_norm =
                    normalize_candidate_config(candidate.codec, &candidate.config, false);
                effective.fallback_reason = if candidate.codec != request.codec {
                    Some(EncoderFallbackReason::CodecUnavailable)
                } else if candidate.backend == EncoderBackendChoice::OpenH264Software
                    && request.prefer_hardware
                    && saw_hardware_failure
                {
                    Some(EncoderFallbackReason::HardwareUnavailable)
                } else if negotiated.as_ref().is_some_and(|n| {
                    n.chroma != cand_norm.chroma || n.color_depth != cand_norm.color_depth
                }) || (effective.chroma != req_norm.chroma
                    || effective.color_depth != req_norm.color_depth)
                {
                    Some(EncoderFallbackReason::FormatUnavailable)
                } else {
                    None
                };
                let mut selected_cfg = candidate.config.clone();
                selected_cfg.chroma = effective.chroma;
                selected_cfg.color_depth = effective.color_depth;
                return Ok(SelectedEncoder {
                    encoder,
                    effective,
                    config: selected_cfg,
                    backend,
                    profile_hint: candidate.profile_hint,
                });
            }
            Err(err) => {
                saw_hardware_failure |= candidate.backend == EncoderBackendChoice::Hardware;
                tracing::warn!(
                    codec = ?candidate.codec,
                    backend = ?candidate.backend,
                    "编码器候选初始化失败，按策略尝试下一候选：{err}"
                );
                last_error = Some(err);
            }
        }
    }

    let detail = last_error
        .map(|err| err.to_string())
        .unwrap_or_else(|| "没有可构造的编码器候选".to_owned());
    Err(AppError::Media(format!(
        "当前环境无可用视频编码器（请求 {:?}，共尝试 {attempted} 个候选）：{detail}",
        request.codec
    )))
}
