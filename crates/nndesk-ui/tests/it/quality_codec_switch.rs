//! 控制中心色彩与编码单飞等待态、快照可见相等与 HEVC 置灰门控回归测试（Issue #63）。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_proto::{
    AccessMode, ChromaSubsampling, ColorDepth, EndpointIdentity, SessionGeneration, SessionId,
    SessionPhase, StreamProfile, TelemetrySnapshot, VideoCodecKind,
};
use nndesk_session_core::{HostVideoCapabilities, StreamNegotiation, ViewerSessionSnapshot};
use nndesk_ui::session::{
    PendingQualityCodecChange, QualityCodecSettlement,
    capabilities::{BannerTone, SYSTEM_CONTROL_ACK_TIMEOUT},
    chroma_444_pill_disabled_reason, collect_applicable_codec_adjustment_reasons,
    collect_unseen_adjustment_reasons, effective_quality_format, hdr10_switch_disabled,
    hdr10_switch_disabled_reason, hdr10_switch_toggle_block_reason, hevc_pill_disabled_reason,
    hevc_pill_disabled_reason_for_endpoints, resolve_quality_negotiation_feedback,
    settle_pending_quality_codec_change, settle_pending_quality_codec_change_with_context,
    viewer_snapshot_visibly_equal,
};

/// 构造最小推流态快照夹具，供可见相等判定测试仅翻转单一字段。
fn base_snapshot() -> ViewerSessionSnapshot {
    ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(1),
        phase: SessionPhase::Streaming,
        target_endpoint: EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("endpoint"),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        negotiated: Some(negotiation(
            VideoCodecKind::H264,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        )),
        negotiation_revision: 1,
        local_supports_hevc: true,
        local_supports_yuv444: true,
        local_supports_hdr10: true,
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: vec![0],
        force_relay: false,
        remote_os: None,
        remote_host_name: None,
        remote_capabilities: None,
        remote_video_capabilities: None,
        telemetry: TelemetrySnapshot::default(),
        last_error: None,
    }
}

/// 构造指定编码、色度与位深的权威流协商结果。
fn negotiation(
    codec: VideoCodecKind,
    chroma: ChromaSubsampling,
    depth: ColorDepth,
) -> StreamNegotiation {
    StreamNegotiation {
        selected_codec: codec,
        chroma,
        color_depth: depth,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 12_000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    }
}

/// 仅 `telemetry.color_depth`、`negotiation_revision` 或 `local_supports_hevc` 变更时也必须触发视图刷新。
#[test]
fn viewer_snapshot_visibly_equal_detects_color_depth_and_revision_changes() {
    let base = base_snapshot();
    assert!(viewer_snapshot_visibly_equal(&base, &base));

    let mut depth_changed = base.clone();
    depth_changed.telemetry.color_depth = Some(ColorDepth::Bit10);
    assert!(!viewer_snapshot_visibly_equal(&base, &depth_changed));

    let mut rev_changed = base.clone();
    rev_changed.negotiation_revision = base.negotiation_revision + 1;
    assert!(!viewer_snapshot_visibly_equal(&base, &rev_changed));

    let mut hevc_cap_changed = base.clone();
    hevc_cap_changed.local_supports_hevc = false;
    assert!(!viewer_snapshot_visibly_equal(&base, &hevc_cap_changed));

    let mut yuv444_cap_changed = base.clone();
    yuv444_cap_changed.local_supports_yuv444 = false;
    assert!(!viewer_snapshot_visibly_equal(&base, &yuv444_cap_changed));

    let mut hdr_cap_changed = base.clone();
    hdr_cap_changed.local_supports_hdr10 = false;
    assert!(!viewer_snapshot_visibly_equal(&base, &hdr_cap_changed));

    let mut remote_cap_changed = base.clone();
    remote_cap_changed.remote_video_capabilities = Some(HostVideoCapabilities {
        supports_hevc: false,
        supports_yuv444: false,
        supports_hdr10: false,
    });
    assert!(!viewer_snapshot_visibly_equal(&base, &remote_cap_changed));
}

/// 验证单飞等待态仅在 `negotiation_revision` 推进后结算，且正确区分生效、H.264 降级、主机原因去重、失败与钳制。
#[test]
fn pending_quality_codec_change_settles_truthfully_without_duplicate_banners() {
    let pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::Hevc,
        requested_chroma: ChromaSubsampling::Yuv444,
        requested_depth: ColorDepth::Bit8,
        baseline_codec: VideoCodecKind::H264,
        baseline_chroma: ChromaSubsampling::Yuv420,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 3,
        expect_h264_downgrade_note: false,
        submitted_at: Instant::now(),
    };

    // 修订号未推进前即使快照重复轮询也必须保持等待态。
    let same_rev_neg = negotiation(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv444,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 3, Some(&same_rev_neg), false),
        QualityCodecSettlement::StillPending
    );

    // 修订号推进且匹配目标格式 -> 生效。
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&same_rev_neg), false),
        QualityCodecSettlement::Applied {
            h264_downgraded: false
        }
    );

    // 被控端携带新 adjustment_reasons 且格式与目标不一致 -> 交由主机横幅单次展示，避免双横幅。
    let fallback_h264 = negotiation(
        VideoCodecKind::H264,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&fallback_h264), true),
        QualityCodecSettlement::AdjustedByHostReason
    );

    // 无原因且回到请求前基线（如旧版宿主空原因返回 H.264）-> 中性未变更提示，不再误报红色失败。
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&fallback_h264), false),
        QualityCodecSettlement::Unchanged
    );

    // 显式错误详情 -> 保留真实 Failed（红色错误横幅）。
    assert_eq!(
        settle_pending_quality_codec_change_with_context(
            &pending,
            4,
            Some(&fallback_h264),
            false,
            None,
            true
        ),
        QualityCodecSettlement::Failed
    );

    // 远端动态能力位明确否定目标格式 -> UnsupportedByRemote。
    assert_eq!(
        settle_pending_quality_codec_change_with_context(
            &pending,
            4,
            Some(&fallback_h264),
            false,
            Some(HostVideoCapabilities {
                supports_hevc: false,
                supports_yuv444: false,
                supports_hdr10: false,
            }),
            false
        ),
        QualityCodecSettlement::UnsupportedByRemote
    );

    // 无新原因但落到第三种可用格式（HEVC 4:2:0 8-bit）-> 钳制提示。
    let clamped_hevc = negotiation(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        settle_pending_quality_codec_change(&pending, 4, Some(&clamped_hevc), false),
        QualityCodecSettlement::Clamped
    );

    // 切回 H.264 并同步关闭 4:4:4/HDR10 时保留专用降级说明分支。
    let downgrade_pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::H264,
        requested_chroma: ChromaSubsampling::Yuv420,
        requested_depth: ColorDepth::Bit8,
        baseline_codec: VideoCodecKind::Hevc,
        baseline_chroma: ChromaSubsampling::Yuv444,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 4,
        expect_h264_downgrade_note: true,
        submitted_at: Instant::now() - SYSTEM_CONTROL_ACK_TIMEOUT,
    };
    assert_eq!(
        settle_pending_quality_codec_change(&downgrade_pending, 5, Some(&fallback_h264), false),
        QualityCodecSettlement::Applied {
            h264_downgraded: true
        }
    );
    assert!(downgrade_pending.submitted_at.elapsed() >= SYSTEM_CONTROL_ACK_TIMEOUT);
    assert_eq!(SYSTEM_CONTROL_ACK_TIMEOUT, Duration::from_secs(8));
}

/// 验证 HEVC 胶囊在等待中、软编模式与本机无 HEVC 能力时的禁用优先级与文案键，以及生效格式优先读取 `negotiated`。
#[test]
fn hevc_pill_gating_and_effective_format_truth() {
    assert_eq!(
        hevc_pill_disabled_reason(true, true, true),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_pending"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(false, true, false),
        Some(nndesk_ui::i18n::t(
            "session.quality.software_codec_limit_note"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(false, false, false),
        Some(nndesk_ui::i18n::t(
            "session.quality.software_codec_limit_note"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason(true, false, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_unsupported"
        ))
    );
    assert_eq!(hevc_pill_disabled_reason(true, true, false), None);

    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::Hevc;
    profile.chroma = ChromaSubsampling::Yuv444;
    profile.color_depth = ColorDepth::Bit10;
    let neg = negotiation(
        VideoCodecKind::H264,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    assert_eq!(
        effective_quality_format(&profile, Some(&neg)),
        (
            VideoCodecKind::H264,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8
        )
    );
    assert_eq!(
        effective_quality_format(&profile, None),
        (
            VideoCodecKind::Hevc,
            ChromaSubsampling::Yuv444,
            ColorDepth::Bit10
        )
    );
}

/// 回归测试（Issue #63）：验证联合双端能力门控（HEVC、锐利 4:4:4、10-bit HDR）
/// 包括软编优先、本机不支持、远端显式不支持、HEVC 前置条件与旧版 `None` 兼容可点击。
#[test]
fn joint_endpoint_capability_gating_covers_hevc_444_and_hdr10() {
    let h264_only_host = Some(HostVideoCapabilities {
        supports_hevc: false,
        supports_yuv444: false,
        supports_hdr10: false,
    });
    let hevc_only_host = Some(HostVideoCapabilities {
        supports_hevc: true,
        supports_yuv444: false,
        supports_hdr10: false,
    });
    let full_host = Some(HostVideoCapabilities {
        supports_hevc: true,
        supports_yuv444: true,
        supports_hdr10: true,
    });

    // HEVC 远端不支持明确提示，旧版 None 保持可点击。
    assert_eq!(
        hevc_pill_disabled_reason_for_endpoints(true, true, h264_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_remote_unsupported"
        ))
    );
    assert_eq!(
        hevc_pill_disabled_reason_for_endpoints(true, true, None, false),
        None
    );
    assert_eq!(
        hevc_pill_disabled_reason_for_endpoints(true, true, hevc_only_host, false),
        None
    );

    // 4:4:4 与 HDR10 均严格校验软编 -> 本机 HEVC -> 本机特性 -> 远端 HEVC -> 远端特性。
    assert_eq!(
        chroma_444_pill_disabled_reason(false, false, false, h264_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.quality.software_codec_limit_note"
        ))
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, false, true, full_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_unsupported"
        ))
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, true, false, full_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_chroma_444_local_unsupported"
        ))
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, true, true, h264_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_remote_unsupported"
        ))
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, true, true, hevc_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_chroma_444_remote_unsupported"
        ))
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, true, true, None, false),
        None
    );
    assert_eq!(
        chroma_444_pill_disabled_reason(true, true, true, full_host, false),
        None
    );

    assert_eq!(
        hdr10_switch_disabled_reason(true, true, false, full_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_hdr_local_unsupported"
        ))
    );
    assert_eq!(
        hdr10_switch_disabled_reason(true, true, true, h264_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_codec_remote_unsupported"
        ))
    );
    assert_eq!(
        hdr10_switch_disabled_reason(true, true, true, hevc_only_host, false),
        Some(nndesk_ui::i18n::t(
            "session.control_center.quality_hdr_remote_unsupported"
        ))
    );
    assert_eq!(
        hdr10_switch_disabled_reason(true, true, true, None, false),
        None
    );
    assert_eq!(
        hdr10_switch_disabled_reason(true, true, true, full_host, false),
        None
    );
}

/// 核心回归（Issue #63）：复现“首连已记录 HEVC 回退原因 -> 用户再次点击 HEVC/4:4:4/HDR10 ->
/// rev 2 返回相同回退原因”，确保被动去重不吞掉主动结算解释，且严格仅弹一条 Info 横幅、
/// 零误报成功、零红色编码器失败提示，并正确过滤无关刷新率原因与处理空原因旧宿主及超时文案。
#[test]
fn lifecycle_repeated_fallback_and_legacy_empty_reasons_settle_with_single_info_banner() {
    let fallback_reason = "当前连接双端未共同支持 HEVC，已自动回退为 H.264".to_owned();
    let refresh_reason =
        "当前物理显示器最高刷新率为 60Hz 且未启用虚拟屏，帧率已适配为 60fps".to_owned();
    let hw_recovery_reason = "视频编码已自动恢复，当前使用 H.264。".to_owned();

    // 确认适用原因抽取保留 HEVC 回退，剔除刷新率钳制与纯自动恢复文案。
    assert_eq!(
        collect_applicable_codec_adjustment_reasons(&[
            refresh_reason.clone(),
            hw_recovery_reason,
            fallback_reason.clone(),
            fallback_reason.clone(),
        ]),
        vec![fallback_reason.clone()]
    );

    // rev 1：首连已将回退原因写入 last_negotiation_reasons。
    let last_seen = vec![fallback_reason.clone()];
    for (codec, chroma, depth) in [
        (
            VideoCodecKind::Hevc,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        ),
        (
            VideoCodecKind::Hevc,
            ChromaSubsampling::Yuv444,
            ColorDepth::Bit8,
        ),
        (
            VideoCodecKind::Hevc,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit10,
        ),
    ] {
        let pending = PendingQualityCodecChange {
            requested_codec: codec,
            requested_chroma: chroma,
            requested_depth: depth,
            baseline_codec: VideoCodecKind::H264,
            baseline_chroma: ChromaSubsampling::Yuv420,
            baseline_depth: ColorDepth::Bit8,
            baseline_negotiation_revision: 1,
            expect_h264_downgrade_note: false,
            submitted_at: Instant::now(),
        };
        let mut rev2_neg = negotiation(
            VideoCodecKind::H264,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
        );
        rev2_neg.adjustment_reasons = vec![fallback_reason.clone()];
        let unseen = collect_unseen_adjustment_reasons(&last_seen, &rev2_neg.adjustment_reasons);
        assert!(unseen.is_empty(), "重复原因已被被动去重过滤");

        let feedback =
            resolve_quality_negotiation_feedback(Some(&pending), &unseen, 2, Some(&rev2_neg), None);
        assert!(feedback.clear_pending);
        assert_eq!(
            feedback.banner,
            Some((BannerTone::Info, fallback_reason.clone()))
        );
    }

    // 旧版 v0.1.45 宿主空原因返回 H.264 -> 单条 Info 中性提示，绝非红色 Failed。
    let hevc_pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::Hevc,
        requested_chroma: ChromaSubsampling::Yuv420,
        requested_depth: ColorDepth::Bit8,
        baseline_codec: VideoCodecKind::H264,
        baseline_chroma: ChromaSubsampling::Yuv420,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 1,
        expect_h264_downgrade_note: false,
        submitted_at: Instant::now(),
    };
    let legacy_empty_neg = negotiation(
        VideoCodecKind::H264,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
    );
    let legacy_feedback = resolve_quality_negotiation_feedback(
        Some(&hevc_pending),
        &[],
        2,
        Some(&legacy_empty_neg),
        None,
    );
    assert!(legacy_feedback.clear_pending);
    assert_eq!(
        legacy_feedback.banner,
        Some((
            BannerTone::Info,
            nndesk_ui::i18n::tf(
                "session.control_center.quality_codec_unchanged",
                &[("codec", "H.264")],
            ),
        ))
    );

    // 仅含无关刷新率原因时：记录进 last_negotiation_reasons，但本次主动编码切换仍报中性未变更提示。
    let mut refresh_only_neg = legacy_empty_neg.clone();
    refresh_only_neg.adjustment_reasons = vec![refresh_reason.clone()];
    let refresh_unseen =
        collect_unseen_adjustment_reasons(&[], &refresh_only_neg.adjustment_reasons);
    let refresh_feedback = resolve_quality_negotiation_feedback(
        Some(&hevc_pending),
        &refresh_unseen,
        2,
        Some(&refresh_only_neg),
        None,
    );
    assert!(refresh_feedback.clear_pending);
    assert_eq!(
        refresh_feedback.next_seen_reasons,
        Some(vec![refresh_reason.clone()])
    );
    assert_eq!(
        refresh_feedback.banner,
        Some((
            BannerTone::Info,
            nndesk_ui::i18n::tf(
                "session.control_center.quality_codec_unchanged",
                &[("codec", "H.264")],
            ),
        ))
    );

    // 同时存在刷新率原因与 HEVC 回退原因：仅以单条 Info 横幅展示适用的 HEVC 回退原因。
    let mut mixed_neg = legacy_empty_neg.clone();
    mixed_neg.adjustment_reasons = vec![refresh_reason.clone(), fallback_reason.clone()];
    let mixed_unseen = collect_unseen_adjustment_reasons(&[], &mixed_neg.adjustment_reasons);
    let mixed_feedback = resolve_quality_negotiation_feedback(
        Some(&hevc_pending),
        &mixed_unseen,
        2,
        Some(&mixed_neg),
        None,
    );
    assert!(mixed_feedback.clear_pending);
    assert_eq!(
        mixed_feedback.next_seen_reasons,
        Some(vec![refresh_reason, fallback_reason.clone()])
    );
    assert_eq!(
        mixed_feedback.banner,
        Some((BannerTone::Info, fallback_reason))
    );

    // 4:4:4 与 HDR10 硬件互斥回退（即使已在 last_negotiation_reasons 中）：仍返回单条 Info 原因。
    let mutex_reason =
        "当前 GPU 硬件编解码器不支持同时开启真彩 4:4:4 与 10-bit HDR，已自动关闭 HDR 以优先保障真彩文字清晰度"
            .to_owned();
    let hdr_pending = PendingQualityCodecChange {
        requested_codec: VideoCodecKind::Hevc,
        requested_chroma: ChromaSubsampling::Yuv444,
        requested_depth: ColorDepth::Bit10,
        baseline_codec: VideoCodecKind::Hevc,
        baseline_chroma: ChromaSubsampling::Yuv444,
        baseline_depth: ColorDepth::Bit8,
        baseline_negotiation_revision: 1,
        expect_h264_downgrade_note: false,
        submitted_at: Instant::now(),
    };
    let mut mutex_neg = negotiation(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv444,
        ColorDepth::Bit8,
    );
    mutex_neg.adjustment_reasons = vec![mutex_reason.clone()];
    let mutex_unseen = collect_unseen_adjustment_reasons(
        std::slice::from_ref(&mutex_reason),
        &mutex_neg.adjustment_reasons,
    );
    assert!(mutex_unseen.is_empty());
    let mutex_feedback = resolve_quality_negotiation_feedback(
        Some(&hdr_pending),
        &mutex_unseen,
        2,
        Some(&mutex_neg),
        None,
    );
    assert!(mutex_feedback.clear_pending);
    assert_eq!(
        mutex_feedback.banner,
        Some((BannerTone::Info, mutex_reason))
    );

    // 远端显式不支持 HEVC 且回包无原因 -> 单条 Info 远端不支持提示。
    let remote_feedback = resolve_quality_negotiation_feedback(
        Some(&hevc_pending),
        &[],
        2,
        Some(&legacy_empty_neg),
        Some(HostVideoCapabilities {
            supports_hevc: false,
            supports_yuv444: false,
            supports_hdr10: false,
        }),
    );
    assert!(remote_feedback.clear_pending);
    assert_eq!(
        remote_feedback.banner,
        Some((
            BannerTone::Info,
            nndesk_ui::i18n::t("session.control_center.quality_codec_remote_unsupported")
                .to_owned(),
        ))
    );

    // 超时提示与编码失败提示文案明确区分。
    assert_ne!(
        nndesk_ui::i18n::t("session.control_center.quality_codec_timeout"),
        nndesk_ui::i18n::t("session.control_center.quality_codec_failed")
    );
}

/// 回归测试（N5）：当 10-bit HDR 已处于开启态且远端能力丢失时，开关仍须保持可关闭，
/// 仅在协商变更在途（`format_pending == true`）时禁用；而尝试开启仍必须拒绝不受支持的能力。
#[test]
fn hdr10_switch_stays_enabled_to_turn_off_after_remote_capability_loss() {
    let h264_only_host = Some(HostVideoCapabilities {
        supports_hevc: false,
        supports_yuv444: false,
        supports_hdr10: false,
    });
    let hevc_only_host = Some(HostVideoCapabilities {
        supports_hevc: true,
        supports_yuv444: false,
        supports_hdr10: false,
    });

    for remote in [h264_only_host, hevc_only_host] {
        let reason = hdr10_switch_disabled_reason(true, true, true, remote, false);
        assert!(reason.is_some(), "能力丢失时必须返回禁用原因");

        // 已开启 HDR 且非 pending -> 允许关闭（disabled = false, toggle(false) = None）。
        assert!(!hdr10_switch_disabled(true, false, reason));
        assert_eq!(
            hdr10_switch_toggle_block_reason(false, true, true, true, remote, false),
            None
        );

        // 已开启 HDR 但协商在途 -> 锁定关闭（disabled = true, toggle(false) = pending 文案）。
        assert!(hdr10_switch_disabled(true, true, reason));
        assert_eq!(
            hdr10_switch_toggle_block_reason(false, true, true, true, remote, true),
            Some(nndesk_ui::i18n::t(
                "session.control_center.quality_codec_pending"
            ))
        );

        // 未开启 HDR -> 维持禁用且开启切换仍被拦截。
        assert!(hdr10_switch_disabled(false, false, reason));
        assert_eq!(
            hdr10_switch_toggle_block_reason(true, true, true, true, remote, false),
            reason
        );
    }
}
