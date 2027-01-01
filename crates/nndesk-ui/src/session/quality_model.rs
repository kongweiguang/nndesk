//! 控制中心画质参数纯模型：`BitrateChoice`（`1~500 Mbps`）、连续滑块松手提交判定与真彩/HDR 硬件互斥仲裁。
//!
//! 拆离自 `control_center_quality.rs` 以保持单文件 `<500` 行高内聚且便于纯状态单测直接复用。
//!
//! @author kongweiguang

use nndesk_domain::{ChromaSubsampling, ColorDepth, QualityPreset, StreamProfile, VideoCodecKind};

/// 码率档位显式选择状态：与帧率、色度采样、位深解耦，确保切换其他画质项时不破坏「自动」高亮。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BitrateChoice {
    /// 自动（ABR 自适应码率，默认上限 45 Mbps）
    #[default]
    Auto,
    /// 固定档位预设（kbps：`30_000` 高码率 / `14_000` 均衡 / `8_000` 流畅）
    Preset(u32),
    /// 手动自定义码率（kbps：`1_000..=500_000`，对应 `1..=500 Mbps`）
    Custom(u32),
}

impl BitrateChoice {
    /// 自定义码率滑块下限（Mbps）。
    pub const MIN_CUSTOM_MBPS: u32 = 1;
    /// 自定义码率滑块上限（Mbps）。
    pub const MAX_CUSTOM_MBPS: u32 = 500;
    /// 自动档位默认码率上限（kbps），与 `StreamProfile::balanced()` 保持一致。
    pub const AUTO_MAX_KBPS: u32 = 45_000;
    /// 高码率档位（30 Mbps = 30,000 kbps）。
    pub const ORIGINAL_KBPS: u32 = 30_000;
    /// 均衡档位（14 Mbps = 14,000 kbps）。
    pub const ULTRA_HD_KBPS: u32 = 14_000;
    /// 流畅档位（8 Mbps = 8,000 kbps）。
    pub const HD_KBPS: u32 = 8_000;
    /// 步进快捷微调增量（Mbps）。
    pub const CUSTOM_STEP_MBPS: i32 = 5;

    /// 返回当前选择对应的码率上限（kbps）。
    pub const fn max_bitrate_kbps(self) -> u32 {
        match self {
            Self::Auto => Self::AUTO_MAX_KBPS,
            Self::Preset(kbps) | Self::Custom(kbps) => kbps,
        }
    }

    /// 返回与当前码率上限匹配的保底最低码率（kbps）。
    pub const fn min_bitrate_kbps(self) -> u32 {
        let max = self.max_bitrate_kbps();
        let sixth = max / 6;
        if sixth < 512 { 512 } else { sixth }
    }

    /// 返回当前档位对应的整数 Mbps 展示值（钳制在 `1..=500`）。
    pub const fn display_mbps(self) -> u32 {
        let mbps = self.max_bitrate_kbps() / 1_000;
        if mbps < Self::MIN_CUSTOM_MBPS {
            Self::MIN_CUSTOM_MBPS
        } else if mbps > Self::MAX_CUSTOM_MBPS {
            Self::MAX_CUSTOM_MBPS
        } else {
            mbps
        }
    }

    /// 按给定 Mbps 增量步进自定义码率，并安全钳制在 `1..=500 Mbps` 范围内。
    pub fn step_custom(self, delta_mbps: i32) -> Self {
        let base = self.display_mbps() as i32;
        let next = (base + delta_mbps)
            .clamp(Self::MIN_CUSTOM_MBPS as i32, Self::MAX_CUSTOM_MBPS as i32)
            as u32;
        Self::Custom(next * 1_000)
    }

    /// 将当前码率档位写入目标 `StreamProfile`。
    pub fn apply_to_profile(self, profile: &mut StreamProfile) {
        profile.max_bitrate_kbps = self.max_bitrate_kbps();
        profile.min_bitrate_kbps = self.min_bitrate_kbps();
        profile.quality_preset = match self {
            Self::Auto => QualityPreset::Balanced,
            Self::Preset(_) | Self::Custom(_) => QualityPreset::Custom,
        };
    }

    /// 从 `StreamProfile` 无损还原码率档位高亮状态（区分自动、8/14/30M 预设与自定义 Mbps）。
    pub fn from_stream_profile(profile: &StreamProfile) -> Self {
        let kbps = profile.max_bitrate_kbps;
        if profile.quality_preset == QualityPreset::Balanced && kbps == Self::AUTO_MAX_KBPS {
            return Self::Auto;
        }
        match kbps {
            Self::HD_KBPS => Self::Preset(Self::HD_KBPS),
            Self::ULTRA_HD_KBPS => Self::Preset(Self::ULTRA_HD_KBPS),
            Self::ORIGINAL_KBPS => Self::Preset(Self::ORIGINAL_KBPS),
            other => {
                let mbps = (other / 1_000).clamp(Self::MIN_CUSTOM_MBPS, Self::MAX_CUSTOM_MBPS);
                Self::Custom(mbps * 1_000)
            }
        }
    }

    /// 判断当前是否处于「自动」高亮态。
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 处理自定义码率滑块事件：拖动期间（`is_release = false`）仅返回预览 Mbps 不发信令，
/// 松手瞬间（`is_release = true`）且已启用自定义码率时才返回待下发的 `BitrateChoice::Custom`。
pub fn resolve_bitrate_slider_event(
    custom_enabled: bool,
    is_release: bool,
    raw_mbps: f32,
) -> (u32, Option<BitrateChoice>) {
    let clamped = if raw_mbps.is_finite() {
        (raw_mbps.round() as i64).clamp(
            i64::from(BitrateChoice::MIN_CUSTOM_MBPS),
            i64::from(BitrateChoice::MAX_CUSTOM_MBPS),
        ) as u32
    } else {
        30
    };
    let commit = (custom_enabled && is_release).then_some(BitrateChoice::Custom(clamped * 1_000));
    (clamped, commit)
}

/// 仲裁「真彩 4:4:4」与「10-bit HDR」硬件互斥联动关系，返回更新后的 `StreamProfile` 与明确中文 Toast 文案。
pub fn resolve_chroma_hdr_transition(
    current: &StreamProfile,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
    hw_mutually_exclusive: bool,
) -> (StreamProfile, String) {
    let mut next = current.clone();
    if let Some(chroma) = target_chroma {
        next.chroma = chroma;
        if chroma == ChromaSubsampling::Yuv444 {
            let mut switched_codec = false;
            let mut turned_off_hdr = false;
            if next.preferred_codec == VideoCodecKind::H264 {
                next.preferred_codec = VideoCodecKind::Hevc;
                switched_codec = true;
            }
            if hw_mutually_exclusive && next.color_depth == ColorDepth::Bit10 {
                next.color_depth = ColorDepth::Bit8;
                turned_off_hdr = true;
            }
            let note = match (turned_off_hdr, switched_codec) {
                (true, _) => crate::i18n::t("session.quality.chroma_444_disabled_hdr").to_owned(),
                (false, true) => {
                    crate::i18n::t("session.quality.chroma_444_switched_hevc").to_owned()
                }
                (false, false) => crate::i18n::t("session.quality.chroma_444_enabled").to_owned(),
            };
            return (next, note);
        }
        return (
            next,
            crate::i18n::t("session.quality.chroma_420_enabled").to_owned(),
        );
    }

    if let Some(enable_hdr) = target_hdr {
        next.color_depth = if enable_hdr {
            ColorDepth::Bit10
        } else {
            ColorDepth::Bit8
        };
        if !enable_hdr {
            return (
                next,
                crate::i18n::t("session.quality.hdr_disabled").to_owned(),
            );
        }
        let mut switched_codec = false;
        let mut downgraded_chroma = false;
        if next.preferred_codec == VideoCodecKind::H264 {
            next.preferred_codec = VideoCodecKind::Hevc;
            switched_codec = true;
        }
        if hw_mutually_exclusive && next.chroma == ChromaSubsampling::Yuv444 {
            next.chroma = ChromaSubsampling::Yuv420;
            downgraded_chroma = true;
        }
        let note = match (downgraded_chroma, switched_codec) {
            (true, _) => crate::i18n::t("session.quality.hdr_downgraded_chroma").to_owned(),
            (false, true) => crate::i18n::t("session.quality.hdr_switched_hevc").to_owned(),
            (false, false) => crate::i18n::t("session.quality.hdr_enabled").to_owned(),
        };
        return (next, note);
    }

    (next, crate::i18n::t("session.quality.applied").to_owned())
}

/// 关闭「硬件编解码加速」处于软编解码模式时的能力限制统一提示文案。
pub const SOFTWARE_CODEC_LIMIT_NOTE: &str =
    "软编解码模式仅支持 H.264 常规 4:2:0 (8-bit)，请先开启「硬件编解码加速」";

/// 校验软编解码模式（`!hardware_codec_enabled`）下对 `HEVC`/`AV1`、`真彩 4:4:4` 或 `HDR` 的请求：
/// 若当前处于软编解码模式且请求超出 H.264 + YUV420 + 8-bit 能力范围，返回明确引导文案以拦截乐观假切换。
pub fn guard_software_codec_profile_change(
    hardware_codec_enabled: bool,
    target_codec: Option<VideoCodecKind>,
    target_chroma: Option<ChromaSubsampling>,
    target_hdr: Option<bool>,
) -> Option<&'static str> {
    if hardware_codec_enabled {
        return None;
    }
    let disallowed = matches!(
        target_codec,
        Some(VideoCodecKind::Hevc | VideoCodecKind::Av1)
    ) || target_chroma == Some(ChromaSubsampling::Yuv444)
        || target_hdr == Some(true);
    disallowed.then(|| crate::i18n::t("session.quality.software_codec_limit_note"))
}

/// 在途编码/色度/HDR 切换请求：仅在 `update_profile` 受理后建立，等待 `negotiation_revision` 推进后结算真实结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingQualityCodecChange {
    pub requested_codec: VideoCodecKind,
    pub requested_chroma: ChromaSubsampling,
    pub requested_depth: ColorDepth,
    pub baseline_codec: VideoCodecKind,
    pub baseline_chroma: ChromaSubsampling,
    pub baseline_depth: ColorDepth,
    pub baseline_negotiation_revision: u64,
    pub expect_h264_downgrade_note: bool,
    pub submitted_at: std::time::Instant,
}

/// 在途编码/色度/HDR 切换遇到新协商快照时的结算结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QualityCodecSettlement {
    /// 尚未收到更新的 `NegotiateStream`，继续保持单飞禁用态。
    StillPending,
    /// 协商已落到目标格式（`h264_downgraded` 标识切回 H.264 同步关闭了 4:4:4/HDR10）。
    Applied { h264_downgraded: bool },
    /// 被控端返回了不同格式且响应携带适用的编码/色度/HDR 调整原因（即便与历史原因重复）。
    AdjustedByHostReason,
    /// 被控端未附带适用原因，但动态能力位明确表明目标能力不受远端支持。
    UnsupportedByRemote,
    /// 被控端未附带原因且仍保持请求前基线格式（例如旧版宿主空原因回退）。
    Unchanged,
    /// 存在显式错误/失败详情时的真实切换失败。
    Failed,
    /// 被控端钳制为既非目标也非基线的其他可用格式且未附带适用原因。
    Clamped,
}

/// 单次协商快照应用时待办编码切换与被动调整提示的联合裁决结果（保证单次仅弹一条横幅）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QualityNegotiationFeedback {
    pub clear_pending: bool,
    pub next_seen_reasons: Option<Vec<String>>,
    pub banner: Option<(crate::session::capabilities::BannerTone, String)>,
}

/// 返回面向用户提示的视频编码标准名称。
fn codec_display_label(codec: VideoCodecKind) -> &'static str {
    match codec {
        VideoCodecKind::H264 => "H.264",
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
    }
}

/// 从 `StreamNegotiation.adjustment_reasons` 提取与编码/色度/HDR 相关的原因（保留顺序并去重）。
///
/// 设计原因：主动点击切换编码器时必须不受历史去重缓存屏蔽，否则重复的 HEVC 回退说明会被误吞并误判为失败；
/// 同时必须排除刷新率钳制等无关原因，防止将其错误当作编码器切换解释。
pub fn collect_applicable_codec_adjustment_reasons(reasons: &[String]) -> Vec<String> {
    let mut matched = Vec::new();
    for raw in reasons {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_recovery_only = lower.contains("已自动恢复")
            && !lower.contains("回退")
            && !lower.contains("不支持")
            && !lower.contains("暂不可用")
            && !lower.contains("关闭");
        if is_recovery_only {
            continue;
        }
        let applicable = [
            "hevc",
            "h.264",
            "h264",
            "av1",
            "所选编码",
            "软编",
            "硬件编码",
            "硬件编解码",
            "色彩模式",
            "色度",
            "位深",
            "真彩",
            "4:4:4",
            "yuv444",
            "yuv 4:4:4",
            "4:2:0",
            "hdr",
            "10-bit",
            "8-bit",
            "codec",
            "chroma",
            "hardware encod",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
        if applicable && !matched.iter().any(|existing: &String| existing == trimmed) {
            matched.push(trimmed.to_owned());
        }
    }
    matched
}

/// 判断被控端动态视频能力位是否明确否定当前在途切换请求的目标格式（HEVC 为 4:4:4 / HDR10 前置）。
fn remote_rejects_pending_format(
    pending: &PendingQualityCodecChange,
    remote: nndesk_application::HostVideoCapabilities,
) -> Option<&'static str> {
    if (pending.requested_codec == VideoCodecKind::Hevc
        || pending.requested_chroma == ChromaSubsampling::Yuv444
        || pending.requested_depth == ColorDepth::Bit10)
        && !remote.supports_hevc
    {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_remote_unsupported",
        ));
    }
    if pending.requested_chroma == ChromaSubsampling::Yuv444 && !remote.supports_yuv444 {
        return Some(crate::i18n::t(
            "session.control_center.quality_chroma_444_remote_unsupported",
        ));
    }
    if pending.requested_depth == ColorDepth::Bit10 && !remote.supports_hdr10 {
        return Some(crate::i18n::t(
            "session.control_center.quality_hdr_remote_unsupported",
        ));
    }
    None
}

/// 计算当前会话实际生效的 `(codec, chroma, color_depth)` 三元组（优先权威 `negotiated`，缺省回退 `profile`）。
pub fn effective_quality_format(
    profile: &StreamProfile,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
) -> (VideoCodecKind, ChromaSubsampling, ColorDepth) {
    match negotiated {
        Some(neg) => (neg.selected_codec, neg.chroma, neg.color_depth),
        None => (profile.preferred_codec, profile.chroma, profile.color_depth),
    }
}

/// 按协商修订号、适用原因、远端动态能力与显式错误标识结算在途切换状态。
///
/// 约束：仅当调用方提供显式错误标识时返回 `Failed`（红色错误横幅）；无原因且回到基线格式时收敛为
/// `Unchanged`（中性提示），彻底杜绝旧版宿主或重复回退场景误报“编码器切换失败”。
pub fn settle_pending_quality_codec_change_with_context(
    pending: &PendingQualityCodecChange,
    negotiation_revision: u64,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
    has_applicable_host_reason: bool,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
    has_explicit_error: bool,
) -> QualityCodecSettlement {
    if negotiation_revision <= pending.baseline_negotiation_revision {
        return QualityCodecSettlement::StillPending;
    }
    let Some(neg) = negotiated else {
        return QualityCodecSettlement::StillPending;
    };
    let actual = (neg.selected_codec, neg.chroma, neg.color_depth);
    let requested = (
        pending.requested_codec,
        pending.requested_chroma,
        pending.requested_depth,
    );
    if actual == requested {
        return QualityCodecSettlement::Applied {
            h264_downgraded: pending.expect_h264_downgrade_note,
        };
    }
    if has_explicit_error {
        return QualityCodecSettlement::Failed;
    }
    if has_applicable_host_reason {
        return QualityCodecSettlement::AdjustedByHostReason;
    }
    if remote_video_capabilities
        .and_then(|remote| remote_rejects_pending_format(pending, remote))
        .is_some()
    {
        return QualityCodecSettlement::UnsupportedByRemote;
    }
    let baseline = (
        pending.baseline_codec,
        pending.baseline_chroma,
        pending.baseline_depth,
    );
    if actual == baseline {
        QualityCodecSettlement::Unchanged
    } else {
        QualityCodecSettlement::Clamped
    }
}

/// 兼容既有签名：默认不传远端动态能力与显式错误标识，委托至 `settle_pending_quality_codec_change_with_context`。
pub fn settle_pending_quality_codec_change(
    pending: &PendingQualityCodecChange,
    negotiation_revision: u64,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
    has_applicable_host_reason: bool,
) -> QualityCodecSettlement {
    settle_pending_quality_codec_change_with_context(
        pending,
        negotiation_revision,
        negotiated,
        has_applicable_host_reason,
        None,
        false,
    )
}

/// 联合裁决在途编码切换结算与被动 `adjustment_reasons` 提示，确保单次快照应用最多弹出一条横幅。
///
/// 设计原因：将被动去重（避免遥测轮询重复刷屏）与主动切换解释（即便原因与历史重复也必须如实说明本次点击为何未生效）
/// 清晰拆离，消除 `lifecycle.rs` 中重复回退被误判为红色编码器失败的根因。
pub fn resolve_quality_negotiation_feedback(
    pending: Option<&PendingQualityCodecChange>,
    unseen_reasons: &[String],
    negotiation_revision: u64,
    negotiated: Option<&nndesk_application::StreamNegotiation>,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
) -> QualityNegotiationFeedback {
    use crate::session::capabilities::BannerTone;

    let next_seen_reasons = negotiated
        .filter(|_| !unseen_reasons.is_empty())
        .map(|neg| neg.adjustment_reasons.clone());
    let Some(pending) = pending else {
        let banner =
            (!unseen_reasons.is_empty()).then(|| (BannerTone::Info, unseen_reasons.join("；")));
        return QualityNegotiationFeedback {
            clear_pending: false,
            next_seen_reasons,
            banner,
        };
    };
    let applicable_reasons = negotiated
        .map(|neg| collect_applicable_codec_adjustment_reasons(&neg.adjustment_reasons))
        .unwrap_or_default();
    let settlement = settle_pending_quality_codec_change_with_context(
        pending,
        negotiation_revision,
        negotiated,
        !applicable_reasons.is_empty(),
        remote_video_capabilities,
        false,
    );
    match settlement {
        QualityCodecSettlement::StillPending => QualityNegotiationFeedback {
            clear_pending: false,
            next_seen_reasons,
            banner: (!unseen_reasons.is_empty())
                .then(|| (BannerTone::Info, unseen_reasons.join("；"))),
        },
        QualityCodecSettlement::Applied { h264_downgraded } => QualityNegotiationFeedback {
            clear_pending: true,
            next_seen_reasons,
            banner: Some((
                BannerTone::Success,
                if h264_downgraded {
                    crate::i18n::t("session.control_center.quality_codec_h264_downgraded")
                } else {
                    crate::i18n::t("session.control_center.quality_codec_applied")
                }
                .to_owned(),
            )),
        },
        QualityCodecSettlement::AdjustedByHostReason => QualityNegotiationFeedback {
            clear_pending: true,
            next_seen_reasons,
            banner: Some((BannerTone::Info, applicable_reasons.join("；"))),
        },
        QualityCodecSettlement::UnsupportedByRemote => {
            let msg = remote_video_capabilities
                .and_then(|remote| remote_rejects_pending_format(pending, remote))
                .unwrap_or_else(|| {
                    crate::i18n::t("session.control_center.quality_codec_remote_unsupported")
                });
            QualityNegotiationFeedback {
                clear_pending: true,
                next_seen_reasons,
                banner: Some((BannerTone::Info, msg.to_owned())),
            }
        }
        QualityCodecSettlement::Unchanged => {
            let codec = negotiated
                .map(|neg| neg.selected_codec)
                .unwrap_or(pending.baseline_codec);
            QualityNegotiationFeedback {
                clear_pending: true,
                next_seen_reasons,
                banner: Some((
                    BannerTone::Info,
                    crate::i18n::tf(
                        "session.control_center.quality_codec_unchanged",
                        &[("codec", codec_display_label(codec))],
                    ),
                )),
            }
        }
        QualityCodecSettlement::Clamped => QualityNegotiationFeedback {
            clear_pending: true,
            next_seen_reasons,
            banner: Some((
                BannerTone::Info,
                crate::i18n::t("session.control_center.quality_codec_clamped").to_owned(),
            )),
        },
        QualityCodecSettlement::Failed => QualityNegotiationFeedback {
            clear_pending: true,
            next_seen_reasons,
            banner: Some((
                BannerTone::Error,
                crate::i18n::t("session.control_center.quality_codec_failed").to_owned(),
            )),
        },
    }
}

/// 判定控制中心「HEVC」胶囊按钮是否应禁用并返回点击置灰项时的本地化提示文案（联合校验双端能力）。
/// 远端能力为 `None`（旧版宿主）时保持兼容可点击，交由协商回包诚实提示。
pub fn hevc_pill_disabled_reason_for_endpoints(
    hw_enabled: bool,
    local_supports_hevc: bool,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
    format_pending: bool,
) -> Option<&'static str> {
    if format_pending {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_pending",
        ));
    }
    if !hw_enabled {
        return Some(crate::i18n::t("session.quality.software_codec_limit_note"));
    }
    if !local_supports_hevc {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_unsupported",
        ));
    }
    if let Some(remote) = remote_video_capabilities
        && !remote.supports_hevc
    {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_remote_unsupported",
        ));
    }
    None
}

/// 兼容既有签名：仅按本机 HEVC 解码能力与软硬编门控判断，委托至双端联合判定函数。
pub fn hevc_pill_disabled_reason(
    hw_enabled: bool,
    local_supports_hevc: bool,
    format_pending: bool,
) -> Option<&'static str> {
    hevc_pill_disabled_reason_for_endpoints(hw_enabled, local_supports_hevc, None, format_pending)
}

/// 判定控制中心「锐利 4:4:4」分段按钮是否应禁用（HEVC 为双端前置条件；旧版宿主保持兼容可点击）。
pub fn chroma_444_pill_disabled_reason(
    hw_enabled: bool,
    local_supports_hevc: bool,
    local_supports_yuv444: bool,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
    format_pending: bool,
) -> Option<&'static str> {
    if format_pending {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_pending",
        ));
    }
    if !hw_enabled {
        return Some(crate::i18n::t("session.quality.software_codec_limit_note"));
    }
    if !local_supports_hevc {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_unsupported",
        ));
    }
    if !local_supports_yuv444 {
        return Some(crate::i18n::t(
            "session.control_center.quality_chroma_444_local_unsupported",
        ));
    }
    if let Some(remote) = remote_video_capabilities {
        if !remote.supports_hevc {
            return Some(crate::i18n::t(
                "session.control_center.quality_codec_remote_unsupported",
            ));
        }
        if !remote.supports_yuv444 {
            return Some(crate::i18n::t(
                "session.control_center.quality_chroma_444_remote_unsupported",
            ));
        }
    }
    None
}

/// 判定控制中心「10-bit HDR」开关是否应禁用（HEVC 为双端前置条件；旧版宿主保持兼容可点击）。
pub fn hdr10_switch_disabled_reason(
    hw_enabled: bool,
    local_supports_hevc: bool,
    local_supports_hdr10: bool,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
    format_pending: bool,
) -> Option<&'static str> {
    if format_pending {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_pending",
        ));
    }
    if !hw_enabled {
        return Some(crate::i18n::t("session.quality.software_codec_limit_note"));
    }
    if !local_supports_hevc {
        return Some(crate::i18n::t(
            "session.control_center.quality_codec_unsupported",
        ));
    }
    if !local_supports_hdr10 {
        return Some(crate::i18n::t(
            "session.control_center.quality_hdr_local_unsupported",
        ));
    }
    if let Some(remote) = remote_video_capabilities {
        if !remote.supports_hevc {
            return Some(crate::i18n::t(
                "session.control_center.quality_codec_remote_unsupported",
            ));
        }
        if !remote.supports_hdr10 {
            return Some(crate::i18n::t(
                "session.control_center.quality_hdr_remote_unsupported",
            ));
        }
    }
    None
}

/// 判定控制中心「10-bit HDR」开关是否应禁用：HDR 已激活时即便能力失效也允许用户关闭，
/// 仅在协商变更在途（`format_pending`）时锁定；未激活时遵循完整双端能力门控。
pub fn hdr10_switch_disabled(
    eff_hdr: bool,
    format_pending: bool,
    hdr_disabled_reason: Option<&str>,
) -> bool {
    if eff_hdr {
        format_pending
    } else {
        hdr_disabled_reason.is_some()
    }
}

/// 校验点击切换「10-bit HDR」开关时是否应拦截并返回提示文案：
/// - 开启（`checked = true`）须通过完整软硬编与双端能力门控；
/// - 关闭（`checked = false`）允许在能力丢失后手动退出 HDR，仅在 `format_pending` 在途时拦截。
pub fn hdr10_switch_toggle_block_reason(
    checked: bool,
    hw_enabled: bool,
    local_supports_hevc: bool,
    local_supports_hdr10: bool,
    remote_video_capabilities: Option<nndesk_application::HostVideoCapabilities>,
    format_pending: bool,
) -> Option<&'static str> {
    if checked {
        hdr10_switch_disabled_reason(
            hw_enabled,
            local_supports_hevc,
            local_supports_hdr10,
            remote_video_capabilities,
            format_pending,
        )
    } else {
        format_pending.then(|| crate::i18n::t("session.control_center.quality_codec_pending"))
    }
}
