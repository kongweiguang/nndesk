//! 运行期编码器持续失败恢复策略与恢复请求推进回归测试。
#![cfg(feature = "desktop")]
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_media::{
    CodecBackendKind, ENCODER_RECOVERY_MIN_INTERVAL, ENCODER_RUNTIME_FAILURE_THRESHOLD,
    EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFailureKind,
    EncoderFailureTracker, EncoderSelectionOverride, EncoderSelectionRequest, select_encoder,
    set_hardware_codec_user_enabled,
};
use nndesk_proto::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_session_core::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, VideoEncoder},
};

static GUARD_LOCK: Mutex<()> = Mutex::new(());

use crate::host_media::fakes::StubVideoEncoder;

fn config() -> EncoderConfig {
    EncoderConfig {
        width: 1280,
        height: 720,
        target_fps: 60,
        bitrate_kbps: 8_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    }
}

fn h264_hw_encoder(candidate: &EncoderCandidate) -> (CodecBackendKind, Box<dyn VideoEncoder>) {
    (
        CodecBackendKind::MfNvenc,
        Box::new(StubVideoEncoder::new(candidate.codec, true, true, 5)),
    )
}

/// 临时单帧/双帧失败低于阈值不得触发恢复，后续成功立即清空连续失败计数。
#[test]
fn transient_encode_failure_recovers_without_codec_change() {
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    tracker.on_encode_success();
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
}

/// 连续失败达到阈值后上报一次可恢复故障，并在节流间隔内抑制重复广播。
#[test]
fn persistent_hevc_failure_advances_to_h264() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _global_guard = crate::GLOBAL_CODEC_STATE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    let mut emitted = None;
    for _ in 0..ENCODER_RUNTIME_FAILURE_THRESHOLD {
        emitted = tracker.on_encode_failure(VideoCodecKind::Hevc, now);
    }
    let failure = emitted.expect("threshold must emit recovery event");
    assert_eq!(failure.codec, VideoCodecKind::Hevc);
    assert_eq!(
        failure.consecutive_failures,
        ENCODER_RUNTIME_FAILURE_THRESHOLD
    );
    assert_eq!(failure.kind, EncoderFailureKind::EncodeFailed);
    for _ in 0..ENCODER_RUNTIME_FAILURE_THRESHOLD {
        assert!(
            tracker
                .on_encode_failure(VideoCodecKind::Hevc, now + Duration::from_millis(200))
                .is_none(),
            "节流窗口内不得重复触发硬件重建"
        );
    }
    let throttled = now + ENCODER_RECOVERY_MIN_INTERVAL + Duration::from_millis(1);
    let retried = tracker
        .on_encode_failure(VideoCodecKind::Hevc, throttled)
        .expect("节流间隔后可再次上报恢复");
    assert!(retried.consecutive_failures >= ENCODER_RUNTIME_FAILURE_THRESHOLD);

    let current = EffectiveVideoFormat {
        codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: None,
    };
    let request = EncoderSelectionRequest::for_recovery(
        current,
        config(),
        true,
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        H264ProfileHint::High,
    );
    let attempts = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_ctor = Arc::clone(&attempts);
    let ctor: EncoderSelectionOverride = Arc::new(move |candidate| {
        attempts_ctor
            .lock()
            .unwrap()
            .push(format!("{:?}/{:?}", candidate.codec, candidate.backend));
        if candidate.codec == VideoCodecKind::Hevc {
            return Err(AppError::Media("recovered from HEVC".to_owned()));
        }
        assert_eq!(candidate.backend, EncoderBackendChoice::Hardware);
        Ok(h264_hw_encoder(candidate))
    });
    let selected = select_encoder(&request, Some(&ctor), None)
        .expect("recovery must advance from HEVC hardware to H.264 hardware");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(selected.effective.hw_accelerated);
    assert!(
        attempts
            .lock()
            .unwrap()
            .iter()
            .all(|label| !label.starts_with("Hevc/")),
        "resume_after 必须跳过刚刚失败的 HEVC 候选"
    );
}

/// 当前 H.264 硬件失败后，恢复请求跳到 OpenH264 软件兜底并保持用户硬件偏好不变。
#[test]
fn failed_hardware_reset_advances_to_software() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _global_guard = crate::GLOBAL_CODEC_STATE_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let current = EffectiveVideoFormat {
        codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: None,
    };
    let request = EncoderSelectionRequest::for_recovery(
        current,
        config(),
        true,
        vec![VideoCodecKind::H264],
        H264ProfileHint::ConstrainedBaseline,
    );
    let ctor: EncoderSelectionOverride = Arc::new(|candidate| {
        assert_eq!(candidate.backend, EncoderBackendChoice::OpenH264Software);
        assert_eq!(candidate.profile_hint, H264ProfileHint::ConstrainedBaseline);
        Ok((
            CodecBackendKind::OpenH264Software,
            Box::new(StubVideoEncoder::new(candidate.codec, false, true, 5))
                as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(&request, Some(&ctor), None).expect("software recovery");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(!selected.effective.hw_accelerated);
    assert!(request.prefer_hardware, "运行期降级不得篡改用户硬件偏好");
}

/// 热重配失败无需等待连续 3 帧即立即请求恢复，且归类为 ReconfigureFailed。
#[test]
fn failed_reconfigure_requests_recovery() {
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    let event = tracker
        .on_reconfigure_failure(VideoCodecKind::H264, now)
        .expect("reconfigure failure must request recovery immediately");
    assert_eq!(event.kind, EncoderFailureKind::ReconfigureFailed);
    assert_eq!(event.consecutive_failures, 1);
    assert!(
        tracker
            .on_reconfigure_failure(VideoCodecKind::H264, now + Duration::from_millis(10))
            .is_none(),
        "立即连续重配失败仍需遵守节流"
    );
}
