//! 无头被控端单会话媒体管线热重配器：
//! 负责 `UpdateProfile` 能力交集钳制、H.264 ↔ HEVC 编码器热重建、会话级硬软编切换（`SetHardwareCodec`）
//! 与音视频桥接热挂接，通过 `runner_op_lock` 串行化以消除并发重建竞态且不阻塞 Plane 0。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, negotiate_stream_parameters,
    ports::{media::EncoderConfig, transport::PeerTransport},
};
use nndesk_domain::{StreamProfile, VideoCodecKind};
use nndesk_media::{FrameBufferPool, HostMediaConfig};
use nndesk_protocol::SystemControlKind;
use tracing::{info, warn};

use crate::{
    session_control::{ControlContext, send_system_control_ack},
    session_pumps::{spawn_runner_bridges, start_host_media_runner},
};

/// 异步执行 `SetHardwareCodec`：更新本会话硬件编码偏好并串行热重建 `HostMediaRunner`，完成后回发 Ack。
pub(crate) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlContext>, enabled: bool) {
    ctx.control_state
        .prefer_hardware_codec
        .store(enabled, Ordering::SeqCst);
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let enc_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let display_id = ctx
            .orchestrator
            .active_display_id(ctx.session_id)
            .unwrap_or(0);
        match rebuild_media_runner(&ctx, codec, enc_cfg, display_id).await {
            Ok(()) => {
                send_system_control_ack(&ctx.peer, SystemControlKind::HardwareCodec, true, None)
                    .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "会话热切换硬件编码偏好失败：{err}");
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::HardwareCodec,
                    false,
                    Some(err.to_string()),
                )
                .await;
            }
        }
    });
}

/// 异步串行执行 `UpdateProfile` 能力交集热重配：支持 H.264 ↔ HEVC 编码器热重建、
/// 会话中音频热开关与回发权威 `NegotiateStream`，不阻塞 Plane 0 控制循环。
pub(crate) fn spawn_hot_profile_update_op(ctx: Arc<ControlContext>, profile: StreamProfile) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        apply_hot_profile_update(&ctx, &profile).await;
    });
}

/// 按双方能力矩阵求交集执行 `UpdateProfile` 热重配，确保不支持的色度/位深/编码器自动钳制而非黑屏。
async fn apply_hot_profile_update(ctx: &ControlContext, profile: &StreamProfile) {
    ctx.clipboard_sync_enabled
        .store(profile.clipboard_sync, Ordering::SeqCst);
    let host_caps = ctx.orchestrator.host_capabilities();
    let displays = ctx.orchestrator.displays();
    let mut clamped =
        negotiate_stream_parameters(profile, &ctx.peer_capabilities, &host_caps, &displays);
    if let Some(active_id) = ctx.orchestrator.active_display_id(ctx.session_id) {
        clamped.display_id = active_id;
    }

    let next_audio = clamped.audio_enabled && ctx.deps.enable_audio_capture;
    let prev_audio = ctx.audio_enabled.swap(next_audio, Ordering::SeqCst);
    if prev_audio != next_audio {
        ctx.audio_notify.notify_waiters();
    }

    let (prev_codec, prev_chroma, prev_depth, prev_fps, next_cfg) = {
        let mut abr_guard = ctx.abr.lock().unwrap_or_else(|p| p.into_inner());
        abr_guard.reconfigure_from_profile(profile);
        let mut cfg = ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg.chroma;
        let prev_depth = cfg.color_depth;
        let prev_fps = cfg.target_fps;
        cfg.width = clamped.width;
        cfg.height = clamped.height;
        cfg.target_fps = clamped.target_fps;
        cfg.bitrate_kbps = abr_guard
            .current_bitrate_kbps()
            .clamp(profile.min_bitrate_kbps, profile.max_bitrate_kbps);
        cfg.chroma = clamped.chroma;
        cfg.color_depth = clamped.color_depth;
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, prev_fps, cfg.clone())
    };

    if clamped.selected_codec != prev_codec {
        match rebuild_media_runner(ctx, clamped.selected_codec, next_cfg, clamped.display_id).await
        {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                    clamped.selected_codec;
                info!(
                    session_id = %ctx.session_id,
                    from = ?prev_codec,
                    to = ?clamped.selected_codec,
                    chroma = ?clamped.chroma,
                    depth = ?clamped.color_depth,
                    "无头被控端热切视频编码器完成，回发最新 NegotiateStream"
                );
                let _ = ctx
                    .peer
                    .send_control(&ControlMessage::NegotiateStream(clamped))
                    .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, "无头被控端热切编码器失败：{err}");
            }
        }
        return;
    }

    if let Some(runner) = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        let _ = runner.reconfigure(next_cfg);
        if clamped.chroma != prev_chroma || clamped.color_depth != prev_depth {
            runner.request_idr();
        }
    }

    let negotiated_changed = clamped.chroma != prev_chroma
        || clamped.color_depth != prev_depth
        || clamped.target_fps != prev_fps
        || prev_audio != next_audio
        || clamped.chroma != profile.chroma
        || clamped.color_depth != profile.color_depth
        || clamped.selected_codec != profile.preferred_codec;
    if negotiated_changed {
        let _ = ctx
            .peer
            .send_control(&ControlMessage::NegotiateStream(clamped))
            .await;
    }
}

/// 停止旧媒体运行器并按会话当前硬软编偏好热重建 `HostMediaRunner` 与帧桥接任务（由调用方持有 `runner_op_lock`）。
async fn rebuild_media_runner(
    ctx: &ControlContext,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
) -> Result<(), AppError> {
    let old_bridge = {
        let mut guard = ctx
            .runner_bridge_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut *guard, ctx.cancel.child_token())
    };
    old_bridge.cancel();

    let old_runner = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }

    let prefer_hw = ctx
        .control_state
        .prefer_hardware_codec
        .load(Ordering::SeqCst);
    let mut effective_deps = ctx.deps.clone();
    effective_deps.prefer_hardware_encoder = prefer_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

    let media_config = HostMediaConfig {
        initial_display_id: display_id,
        target_fps: next_cfg.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    };
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let new_runner = start_host_media_runner(
        &effective_deps,
        codec,
        next_cfg,
        media_config,
        pool,
        &ctx.peer_capabilities,
    )
    .await?;
    new_runner.request_idr();

    let new_bridge_cancel = ctx
        .runner_bridge_cancel
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let _ = spawn_runner_bridges(
        &new_runner,
        ctx.video_tx.clone(),
        ctx.cursor_tx.clone(),
        new_bridge_cancel,
    );
    *ctx.media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
    Ok(())
}
