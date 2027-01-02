//! 画质协商回执反馈与编码开关能力门控（自 `quality_model.rs` 拆离）。
//!
//! @author kongweiguang

use super::control_center_quality::model::{
    PendingQualityCodecChange, QualityCodecSettlement, QualityNegotiationFeedback,
    codec_display_label, collect_applicable_codec_adjustment_reasons,
    remote_rejects_pending_format, settle_pending_quality_codec_change_with_context,
};

/// 联合裁决在途编码切换结算与被动 `adjustment_reasons` 提示，确保单次快照应用最多弹出一条横幅。
///
/// 设计原因：将被动去重（避免遥测轮询重复刷屏）与主动切换解释（即便原因与历史重复也必须如实说明本次点击为何未生效）
/// 清晰拆离，消除 `lifecycle.rs` 中重复回退被误判为红色编码器失败的根因。
pub fn resolve_quality_negotiation_feedback(
    pending: Option<&PendingQualityCodecChange>,
    unseen_reasons: &[String],
    negotiation_revision: u64,
    negotiated: Option<&nndesk_session_core::StreamNegotiation>,
    remote_video_capabilities: Option<nndesk_session_core::HostVideoCapabilities>,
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
    remote_video_capabilities: Option<nndesk_session_core::HostVideoCapabilities>,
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
    remote_video_capabilities: Option<nndesk_session_core::HostVideoCapabilities>,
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
    remote_video_capabilities: Option<nndesk_session_core::HostVideoCapabilities>,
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
    remote_video_capabilities: Option<nndesk_session_core::HostVideoCapabilities>,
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
