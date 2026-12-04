//! 桌面内嵌被控端媒体管线热重配、单连接副屏订阅与虚拟麦克风自动路由执行器（`host_control` 子模块）：
//! - **M1 闭环**：`UpdateProfile` 始终向主控端回发权威 `ControlMessage::NegotiateStream(clamped)`，彻底根除
//!   修改帧率/音频开关或被主控端 240ms 快照覆盖导致的 UI 假状态；
//! - **M2 单连接多屏**：`SubscribeDisplay` / `UnsubscribeDisplay` 在单会话内去重启停从属 `HostMediaRunner`；
//! - **M4 虚拟麦克风自动路由**：优先打开虚拟声卡输出并通过 `AudioEndpointPort` 自动切换系统默认录音端点，
//!   未装虚拟声卡时支持扬声器语音对讲外放兜底与清晰中文状态回传。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, StreamNegotiation, SystemControlKind,
    negotiate_stream_for_display,
    ports::{media::EncoderConfig, transport::PeerTransport},
    resolve_h264_profile_hint,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use nndesk_media::{
    CpalAudioPlayer, DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig,
    probe_virtual_mic_render_device,
};
use tracing::{info, warn};

use super::{ControlRxContext, build_clamped_stream_profile, send_system_control_ack};
use crate::{
    host_control_os::run_blocking_bounded, host_pumps::subordinate::SubscribeDisplayRequest,
    host_service::start_host_media_runner,
};

/// 异步处理 `SubscribeDisplay`：若与当前主屏相同则仅补发 IDR，否则启动去重从属 `HostMediaRunner`。
pub(super) fn spawn_subscribe_display_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    profile: StreamProfile,
) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        let active_primary = ctx.orchestrator.active_display_id(ctx.session_id);
        if active_primary == Some(display_id) {
            if let Some(runner) = ctx
                .runner_for_ctrl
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
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let displays = ctx.orchestrator.displays();
        let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
        if let Err(err) = ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer_ctrl,
                &ctx.cancel_ctrl,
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

/// 异步处理 `UnsubscribeDisplay`：停止并回收指定独立副屏的从属 `HostMediaRunner`（绝不断主会话）。
pub(super) fn spawn_unsubscribe_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
    });
}

/// 异步派发 `SetMicPassthrough`：连接虚拟声卡 + `AudioEndpointPort` 默认麦自动切换，无虚拟声卡时回退扬声器语音对讲。
pub(super) fn spawn_mic_passthrough_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            if let Some(ref ep) = ctx.deps.audio_endpoint {
                let _ = ep.restore_original_default_mic();
            }
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::MicPassthrough,
                true,
                None,
            )
            .await;
            return;
        }

        let preferred_input = ctx
            .selected_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let audio_ep = ctx.deps.audio_endpoint.clone();

        let open_res = run_blocking_bounded("打开被控端反向语音注入通道", move || {
            if let Some(device_name) = probe_virtual_mic_render_device() {
                let player = CpalAudioPlayer::new_for_device_name(&device_name)?;
                let mut detail = format!("虚拟麦克风直通已激活：{device_name}");
                if let Some(ep) = audio_ep {
                    match ep.activate_virtual_mic_as_default(preferred_input.as_deref()) {
                        Ok(Some(switched)) => {
                            detail = format!(
                                "已自动切换系统默认麦克风至虚拟声卡：{}",
                                switched.name
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!("自动切换默认录音端点至虚拟麦克风失败：{err}");
                        }
                    }
                }
                return Ok((player, detail));
            }

            // 未安装虚拟声卡时启用物理扬声器语音对讲外放兜底（不挂载参考流防本地自激）。
            let fallback_player = CpalAudioPlayer::new_with_reference_tap(None, None).map_err(|err| {
                AppError::Media(format!(
                    "被控端未检测到虚拟声卡（如 VB-Cable / BlackHole），且无可用扬声器外放对讲端点：{err}"
                ))
            })?;
            Ok((
                fallback_player,
                "未检测到虚拟声卡，已启用扬声器语音对讲外放兜底".to_owned(),
            ))
        })
        .await;

        match open_res {
            Ok((player, detail)) => {
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel_ctrl.is_cancelled() {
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
                info!(session_id = %ctx.session_id, %detail, "桌面被控端反向麦克风已就绪");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(detail),
                )
                .await;
            }
            Err(reason) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步串行执行 `SetHardwareCodec`：更新硬/软编偏好并热重建 `HostMediaRunner`，失败自动回滚。
pub(super) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        let prev_prefer_hw = ctx.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .cfg_for_ctrl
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

        match rebuild_desktop_media_runner(&ctx, target_codec, target_cfg.clone(), display_id).await
        {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = target_codec;
                *ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = target_cfg.clone();
                if target_codec != prev_codec {
                    let audio_on = ctx.audio_enabled.load(Ordering::Relaxed);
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
                        .peer_ctrl
                        .send_control(&ControlMessage::NegotiateStream(next_neg))
                        .await;
                }
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::HardwareCodec,
                    true,
                    None,
                )
                .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "热切换硬软编码偏好失败：{err}");
                ctx.prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                if !ctx.cancel_ctrl.is_cancelled() {
                    let _ =
                        rebuild_desktop_media_runner(&ctx, prev_codec, prev_cfg, display_id).await;
                }
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::HardwareCodec,
                    false,
                    Some(err.to_string()),
                )
                .await;
            }
        }
    });
}

/// 异步串行执行 `UpdateProfile` 能力交集钳制热重配，并始终向主控端回发权威 `NegotiateStream`。
pub(super) fn spawn_hot_profile_update_op(ctx: Arc<ControlRxContext>, profile: StreamProfile) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        ctx.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);

        // 优先直接读取编排器内刚由 `handle_control_message` 计算出的精确仲裁结果（含 4:4:4/HDR 互斥原因）。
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
                    &profile,
                    None,
                    &ctx.peer_capabilities,
                    &host_caps,
                    &displays,
                    active_id,
                )
            });

        ctx.audio_enabled.store(
            clamped.audio_enabled && ctx.deps.enable_audio_capture,
            Ordering::Relaxed,
        );
        let clamped_profile = build_clamped_stream_profile(&profile, &clamped);

        let (prev_codec, prev_chroma, prev_depth, next_cfg) = {
            let mut abr_guard = ctx.abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            abr_guard.reconfigure_from_profile(&clamped_profile);
            let mut cfg_guard = ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            let prev_chroma = cfg_guard.chroma;
            let prev_depth = cfg_guard.color_depth;
            cfg_guard.target_fps = clamped.target_fps;
            cfg_guard.bitrate_kbps = abr_guard.current_bitrate_kbps().clamp(
                clamped_profile.min_bitrate_kbps,
                clamped_profile.max_bitrate_kbps,
            );
            cfg_guard.chroma = clamped.chroma;
            cfg_guard.color_depth = clamped.color_depth;
            let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
            (prev_codec, prev_chroma, prev_depth, cfg_guard.clone())
        };

        if clamped.selected_codec != prev_codec {
            match rebuild_desktop_media_runner(
                &ctx,
                clamped.selected_codec,
                next_cfg,
                clamped.display_id,
            )
            .await
            {
                Ok(()) => {
                    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                        clamped.selected_codec;
                    info!(
                        session_id = %ctx.session_id,
                        from = ?prev_codec,
                        to = ?clamped.selected_codec,
                        "被控端热切编码器完成，回发最新 NegotiateStream"
                    );
                    let _ = ctx
                        .peer_ctrl
                        .send_control(&ControlMessage::NegotiateStream(clamped))
                        .await;
                }
                Err(err) => warn!(session_id = %ctx.session_id, "热切编码器失败：{err}"),
            }
            return;
        }

        if let Some(runner) = ctx
            .runner_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = runner.reconfigure(next_cfg);
            if clamped.chroma != prev_chroma || clamped.color_depth != prev_depth {
                runner.request_idr();
            }
        }
        // 无论变更的是帧率、音频开关、码率区间还是色度/位深，一律回发权威 NegotiateStream 以同步主控端状态！
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::NegotiateStream(clamped))
            .await;
    });
}

async fn rebuild_desktop_media_runner(
    ctx: &ControlRxContext,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
) -> Result<(), AppError> {
    let old_runner = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    let carry_seq = old_runner
        .as_ref()
        .map_or(1, nndesk_media::HostMediaRunner::next_frame_seq);
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if ctx.cancel_ctrl.is_cancelled() {
        return Err(AppError::Cancelled(
            "会话已断开，取消媒体管线热重建".to_owned(),
        ));
    }

    let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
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
    let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
    let h264_hint = resolve_h264_profile_hint(&ctx.peer_capabilities);
    let mut new_runner = start_host_media_runner(
        &effective_deps,
        codec,
        next_cfg,
        h264_hint,
        media_config,
        pool,
    )
    .await?;
    if ctx.cancel_ctrl.is_cancelled() {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = new_runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Cancelled(
            "会话已断开，回收刚创建的媒体管线".to_owned(),
        ));
    }
    new_runner.request_idr();

    *ctx.encoded_rx_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = new_runner.encoded_receiver().clone();
    *ctx.cursor_rx_slot.lock().unwrap_or_else(|p| p.into_inner()) =
        new_runner.cursor_receiver().clone();
    *ctx.runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
    Ok(())
}
