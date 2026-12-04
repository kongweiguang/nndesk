//! 无头被控端单会话媒体热重配、单连接副屏订阅与虚拟麦克风自动路由执行器：
//! - `UpdateProfile` 始终回发权威 `NegotiateStream`；
//! - `SubscribeDisplay` / `UnsubscribeDisplay` 在同一会话内去重启停从属 `HostMediaRunner`；
//! - `SetMicPassthrough` 连接 `AudioEndpointPort` 默认录音端点切换并在无虚拟声卡时提供扬声器对讲外放兜底。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, StreamNegotiation, negotiate_stream_for_display,
    ports::{media::EncoderConfig, transport::PeerTransport},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use nndesk_media::{
    CpalAudioPlayer, FrameBufferPool, HostMediaConfig, probe_virtual_mic_render_device,
};
use nndesk_protocol::SystemControlKind;
use tracing::{info, warn};

use crate::{
    session_control::{ControlContext, send_system_control_ack},
    session_control_os::run_blocking_bounded,
    session_pumps::{SubscribeDisplayRequest, spawn_runner_bridges, start_host_media_runner},
};

/// 异步处理单连接副屏订阅 `SubscribeDisplay`。
pub(crate) fn spawn_subscribe_display_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    profile: StreamProfile,
) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel.is_cancelled() {
            return;
        }
        if ctx.orchestrator.active_display_id(ctx.session_id) == Some(display_id) {
            if let Some(runner) = ctx
                .media_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
            return;
        }
        let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let base_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let displays = ctx.orchestrator.displays();
        let prefer_hw = ctx
            .control_state
            .prefer_hardware_codec
            .load(Ordering::SeqCst);
        if let Err(err) = ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer,
                &ctx.cancel,
                SubscribeDisplayRequest {
                    display_id,
                    codec,
                    profile: Some(&profile),
                    base_cfg: &base_cfg,
                    peer_caps: &ctx.peer_capabilities,
                    displays: &displays,
                    prefer_hw,
                },
            )
            .await
        {
            warn!(session_id = %ctx.session_id, display_id, "启动从属副屏编码管线失败：{err}");
        }
    });
}

/// 异步处理独立副屏窗口关闭退订 `UnsubscribeDisplay`（绝不断主会话）。
pub(crate) fn spawn_unsubscribe_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
    });
}

/// 异步执行 `SetMicPassthrough`：优先虚拟麦克风自动路由，未装虚拟声卡时回退扬声器语音对讲外放。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            if let Some(ref ep) = ctx.deps.audio_endpoint {
                let _ = ep.restore_original_default_mic();
            }
            send_system_control_ack(&ctx.peer, SystemControlKind::MicPassthrough, true, None).await;
            return;
        }

        let preferred_input = ctx
            .selected_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let audio_ep = ctx.deps.audio_endpoint.clone();

        let open_res = run_blocking_bounded("打开反向语音注入通道", move || {
            if let Some(device_name) = probe_virtual_mic_render_device() {
                let player = CpalAudioPlayer::new_for_device_name(&device_name)?;
                let mut detail = format!("虚拟麦克风直通已激活：{device_name}");
                if let Some(ep) = audio_ep
                    && let Ok(Some(switched)) =
                        ep.activate_virtual_mic_as_default(preferred_input.as_deref())
                {
                    detail = format!("已自动切换默认麦克风至虚拟声卡：{}", switched.name);
                }
                return Ok((player, detail));
            }

            let fallback = CpalAudioPlayer::new_with_reference_tap(None, None).map_err(|err| {
                AppError::Media(format!(
                    "被控端未检测到虚拟声卡且无可用扬声器外放对讲端点：{err}"
                ))
            })?;
            Ok((
                fallback,
                "未检测到虚拟声卡，已启用扬声器语音对讲外放兜底".to_owned(),
            ))
        })
        .await;

        match open_res {
            Ok((player, detail)) => {
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                        if let Some(ref ep) = ctx.deps.audio_endpoint {
                            let _ = ep.restore_original_default_mic();
                        }
                        return;
                    }
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %detail, "无头被控端反向麦克风已就绪");
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(detail),
                )
                .await;
            }
            Err(reason) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步执行 `SetHardwareCodec`。
pub(crate) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel.is_cancelled() {
            return;
        }
        let prev_prefer_hw = ctx
            .control_state
            .prefer_hardware_codec
            .swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let display_id = ctx
            .orchestrator
            .active_display_id(ctx.session_id)
            .unwrap_or(0);

        let (target_codec, mut target_cfg) = if !enabled && prev_codec != VideoCodecKind::H264 {
            let mut downgraded = prev_cfg.clone();
            downgraded.chroma = ChromaSubsampling::Yuv420;
            downgraded.color_depth = ColorDepth::Bit8;
            (VideoCodecKind::H264, downgraded)
        } else {
            (prev_codec, prev_cfg.clone())
        };
        target_cfg.target_fps = target_cfg.target_fps.max(1);

        match rebuild_media_runner(&ctx, target_codec, target_cfg.clone(), display_id).await {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = target_codec;
                *ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = target_cfg.clone();
                if target_codec != prev_codec {
                    let audio_on = ctx.audio_enabled.load(Ordering::SeqCst);
                    let next_neg = StreamNegotiation {
                        selected_codec: target_codec,
                        display_id,
                        width: target_cfg.width,
                        height: target_cfg.height,
                        target_fps: target_cfg.target_fps,
                        initial_bitrate_kbps: target_cfg.bitrate_kbps,
                        chroma: target_cfg.chroma,
                        color_depth: target_cfg.color_depth,
                        audio_enabled: audio_on,
                        true_opus_enabled: audio_on,
                        adjustment_reasons: Vec::new(),
                    };
                    let _ = ctx
                        .peer
                        .send_control(&ControlMessage::NegotiateStream(next_neg))
                        .await;
                }
                send_system_control_ack(&ctx.peer, SystemControlKind::HardwareCodec, true, None)
                    .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "会话热切换硬件编码偏好失败：{err}");
                ctx.control_state
                    .prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                if !ctx.cancel.is_cancelled() {
                    let _ = rebuild_media_runner(&ctx, prev_codec, prev_cfg, display_id).await;
                }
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

/// 异步串行执行 `UpdateProfile` 能力交集热重配并始终回发权威 `NegotiateStream`。
pub(crate) fn spawn_hot_profile_update_op(ctx: Arc<ControlContext>, profile: StreamProfile) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        apply_hot_profile_update(&ctx, &profile).await;
    });
}

async fn apply_hot_profile_update(ctx: &ControlContext, profile: &StreamProfile) {
    ctx.clipboard_sync_enabled
        .store(profile.clipboard_sync, Ordering::SeqCst);

    let clamped = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == ctx.session_id)
        .map(|r| r.negotiated)
        .unwrap_or_else(|| {
            let host_caps = ctx.orchestrator.host_capabilities();
            let displays = ctx.orchestrator.displays();
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            negotiate_stream_for_display(
                profile,
                None,
                &ctx.peer_capabilities,
                &host_caps,
                &displays,
                active_id,
            )
        });

    let next_audio = clamped.audio_enabled && ctx.deps.enable_audio_capture;
    let prev_audio = ctx.audio_enabled.swap(next_audio, Ordering::SeqCst);
    if prev_audio != next_audio {
        ctx.audio_notify.notify_waiters();
    }

    let mut clamped_profile = profile.clone();
    clamped_profile.preferred_codec = clamped.selected_codec;
    clamped_profile.target_fps = clamped.target_fps;
    clamped_profile.chroma = clamped.chroma;
    clamped_profile.color_depth = clamped.color_depth;
    clamped_profile.audio_enabled = next_audio;

    let (prev_codec, prev_chroma, prev_depth, next_cfg) = {
        let mut abr_guard = ctx.abr.lock().unwrap_or_else(|p| p.into_inner());
        abr_guard.reconfigure_from_profile(&clamped_profile);
        let mut cfg = ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg.chroma;
        let prev_depth = cfg.color_depth;
        cfg.width = clamped.width;
        cfg.height = clamped.height;
        cfg.target_fps = clamped.target_fps;
        cfg.bitrate_kbps = abr_guard.current_bitrate_kbps().clamp(
            clamped_profile.min_bitrate_kbps,
            clamped_profile.max_bitrate_kbps,
        );
        cfg.chroma = clamped.chroma;
        cfg.color_depth = clamped.color_depth;
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, cfg.clone())
    };

    if clamped.selected_codec != prev_codec {
        match rebuild_media_runner(ctx, clamped.selected_codec, next_cfg, clamped.display_id).await
        {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                    clamped.selected_codec;
                let _ = ctx
                    .peer
                    .send_control(&ControlMessage::NegotiateStream(clamped))
                    .await;
            }
            Err(err) => warn!(session_id = %ctx.session_id, "无头被控端热切编码器失败：{err}"),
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

    let _ = ctx
        .peer
        .send_control(&ControlMessage::NegotiateStream(clamped))
        .await;
}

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
    let carry_seq = old_runner
        .as_ref()
        .map_or(1, |runner| runner.next_frame_seq());
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if ctx.cancel.is_cancelled() {
        return Err(AppError::Cancelled("会话已断开".to_owned()));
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
    }
    .with_initial_frame_seq(carry_seq);
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let mut new_runner = start_host_media_runner(
        &effective_deps,
        codec,
        next_cfg,
        media_config,
        pool,
        &ctx.peer_capabilities,
    )
    .await?;
    if ctx.cancel.is_cancelled() {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = new_runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Cancelled("会话已断开".to_owned()));
    }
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
