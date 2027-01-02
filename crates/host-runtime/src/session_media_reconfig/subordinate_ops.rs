//! 无头被控端单会话副屏订阅/退订与硬软编热切换执行器（`session_media_reconfig` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{ControlMessage, negotiate_stream_for_display};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use nndesk_protocol::SystemControlKind;
use tracing::warn;

use super::rebuild::rebuild_media_runner;
use crate::{
    session_control::{ControlContext, enforce_software_codec_clamp, send_system_control_ack},
    session_pumps::{SubscribeDisplayRequest, SyncSubordinatesRequest},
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
        let active_primary = ctx.orchestrator.active_display_id(ctx.session_id);
        let mut cursor_registration = ctx.subordinate_runners.provisional_cursor_guard(display_id);
        let cursor_existed = active_primary == Some(display_id)
            || ctx.subordinate_runners.contains_subordinate(display_id);
        let (_, cursor_changed) = ctx.subordinate_runners.prepare_subordinate_cursor(
            display_id,
            profile.cursor_mode,
            ctx.capture_backend,
        );
        if cursor_existed && cursor_changed {
            ctx.subordinate_runners.apply_cursor_capture_modes().await;
        }
        if active_primary == Some(display_id) {
            if let Some(r) = ctx
                .media_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                r.request_idr();
            }
            cursor_registration.commit();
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
        match ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer,
                &ctx.cancel,
                SubscribeDisplayRequest {
                    display_id,
                    codec,
                    base_cfg: &base_cfg,
                    peer_caps: &ctx.peer_capabilities,
                    displays: &displays,
                    prefer_hw,
                },
            )
            .await
        {
            Ok(()) => cursor_registration.commit(),
            Err(err) => {
                warn!(session_id = %ctx.session_id, display_id, "启动从属副屏编码管线失败：{err}");
            }
        }
    });
}

/// 异步处理独立副屏窗口关闭退订 `UnsubscribeDisplay`（绝不断主会话）。
pub(crate) fn spawn_unsubscribe_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        // 与订阅/热重配串行化，阻止构造中的订阅在退订后复活已移除副屏。
        let _guard = ctx.runner_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        ctx.peer.release_display(display_id);
    });
}

/// 异步执行 `SetHardwareCodec`：重新按会话请求档位与硬/软编偏好仲裁编码格式，同步主/副屏运行器并回发 `NegotiateStream`。
pub(crate) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel.is_cancelled() {
            return;
        }
        if enabled && let Some(block_reason) = nndesk_media::hardware_codec_block_reason() {
            warn!(
                session_id = %ctx.session_id,
                reason = %block_reason,
                "系统服务被控端硬件编解码受全局护盾拦截，诚实拒绝远端开启硬件编解码请求"
            );
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(block_reason),
            )
            .await;
            return;
        }
        // 策略放行但无可用 GPU 硬编（或不支持平台、仅硬解）时，在修改原子偏好/协商/运行器前诚实拒绝。
        let has_hw_encoder = ctx.deps.encoder_override.is_some()
            || (nndesk_media::platform_supports_hardware_codecs()
                && matches!(
                    nndesk_media::current_guard_state_snapshot(),
                    nndesk_media::HardwareCodecGuardState::Active {
                        hw_encoder: true,
                        ..
                    }
                ));
        if enabled && !has_hw_encoder {
            let reason = "被控端未检测到可用 GPU 硬件编码器，当前使用 OpenH264 软件编码".to_owned();
            warn!(
                session_id = %ctx.session_id,
                "系统服务被控端未检测到可用 GPU 硬件编码器，诚实拒绝远端开启硬件编解码请求"
            );
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(reason),
            )
            .await;
            return;
        }
        let st = &ctx.control_state;
        let prev_prefer_hw = st.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let (prev_saved_hw, expected_generation, display_id, desired_profile) = {
            let mut saved_guard = st.saved_hw_format.lock().unwrap_or_else(|p| p.into_inner());
            let prev_saved = *saved_guard;
            let record_opt = ctx
                .orchestrator
                .active_sessions()
                .into_iter()
                .find(|r| r.session_id == ctx.session_id);
            let expected_gen = record_opt.as_ref().map(|r| r.session_generation);
            let disp_id = record_opt.as_ref().map_or(0, |r| r.active_display_id);
            let mut profile = record_opt
                .map(|r| r.current_profile)
                .unwrap_or_else(StreamProfile::balanced);

            if !enabled && prev_prefer_hw {
                let fmt = if prev_codec != VideoCodecKind::H264
                    || prev_cfg.chroma != ChromaSubsampling::Yuv420
                    || prev_cfg.color_depth != ColorDepth::Bit8
                {
                    (prev_codec, prev_cfg.chroma, prev_cfg.color_depth)
                } else {
                    (profile.preferred_codec, profile.chroma, profile.color_depth)
                };
                *saved_guard = Some(fmt);
            } else if enabled
                && !prev_prefer_hw
                && let Some((c, ch, d)) = saved_guard.take()
                && profile.preferred_codec == VideoCodecKind::H264
                && profile.chroma == ChromaSubsampling::Yuv420
                && profile.color_depth == ColorDepth::Bit8
            {
                profile.preferred_codec = c;
                profile.chroma = ch;
                profile.color_depth = d;
            }
            (prev_saved, expected_gen, disp_id, profile)
        };

        let host_caps = ctx.orchestrator.host_capabilities();
        let displays = ctx.orchestrator.displays();
        let mut next_neg = negotiate_stream_for_display(
            &desired_profile,
            None,
            &ctx.peer_capabilities,
            &host_caps,
            &displays,
            Some(display_id),
        );
        enforce_software_codec_clamp(&mut next_neg, enabled);

        let mut target_cfg = prev_cfg.clone();
        if next_neg.width > 0 && next_neg.height > 0 {
            target_cfg.width = next_neg.width;
            target_cfg.height = next_neg.height;
        }
        target_cfg.target_fps = next_neg.target_fps.max(1);
        target_cfg.chroma = next_neg.chroma;
        target_cfg.color_depth = next_neg.color_depth;
        next_neg.initial_bitrate_kbps = target_cfg.bitrate_kbps;
        let audio_on = ctx.audio_enabled.load(Ordering::SeqCst);
        next_neg.audio_enabled = audio_on;
        next_neg.true_opus_enabled = audio_on;
        let target_codec = next_neg.selected_codec;

        // 重建完成前绝不提前修改权威 `prefer_hardware_codec` / `effective_fallback` / `negotiated`，
        // 确保失败路径零污染，成功路径按代次安全落盘偏好且保留既有回退约束。
        match rebuild_media_runner(
            &ctx,
            target_codec,
            target_cfg.clone(),
            display_id,
            None,
            None,
            enabled,
        )
        .await
        {
            Ok(effective_neg) => {
                let committed_pref = expected_generation.is_some_and(|generation| {
                    ctx.orchestrator.set_session_hardware_codec_if_generation(
                        ctx.session_id,
                        generation,
                        enabled,
                    )
                });
                if !committed_pref {
                    warn!(
                        session_id = %ctx.session_id,
                        expected_generation,
                        "无头宿主硬软编码切换提交偏好时会话已退出或代次已变化，跳过过期状态覆写与回执"
                    );
                    return;
                }
                let effective_codec = effective_neg.selected_codec;
                let effective_cfg = ctx
                    .active_enc_cfg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                ctx.subordinate_runners
                    .sync_all_runners(
                        &ctx.deps,
                        &ctx.peer,
                        &ctx.cancel,
                        SyncSubordinatesRequest {
                            codec: effective_codec,
                            base_cfg: &effective_cfg,
                            peer_caps: &ctx.peer_capabilities,
                            displays: &displays,
                            prefer_hw: enabled,
                        },
                    )
                    .await;
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer,
                        &ControlMessage::NegotiateStream(effective_neg),
                    )
                    .await;
                send_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::HardwareCodec,
                    true,
                    None,
                )
                .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "会话热切换硬件编码偏好失败：{err}");
                ctx.control_state
                    .prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                *ctx.control_state
                    .saved_hw_format
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = prev_saved_hw;
                send_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::HardwareCodec,
                    false,
                    Some(err.to_string()),
                )
                .await;
            }
        }
    });
}
