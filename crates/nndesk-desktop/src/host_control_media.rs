//! 桌面内嵌被控端媒体管线热重配、单连接副屏订阅与虚拟麦克风自动路由执行器（`host_control` 子模块）：
//! - **M1 闭环**：`UpdateProfile` 始终向主控端回发权威 `ControlMessage::NegotiateStream(clamped)`，彻底根除
//!   修改帧率/音频开关或被主控端 240ms 快照覆盖导致的 UI 假状态；
//! - **M2 单连接多屏**：`SubscribeDisplay` / `UnsubscribeDisplay` 在单会话内去重启停从属 `HostMediaRunner`；
//! - **M4 虚拟麦克风与语音对讲拆分**：虚拟麦克风严格校验同家族成对虚拟声卡并拒绝静默公放，
//!   扬声器语音对讲独立外放且与虚拟麦克风互斥。
//!
//! @author kongweiguang

#[path = "host_control_mic.rs"]
mod mic_ops;

pub(crate) use nndesk_host_runtime::profile_commit::{
    HostProfileUpdate, commit_profile_negotiation, commit_recovery_negotiation,
    rollback_profile_update,
};

pub use mic_ops::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
pub(super) use mic_ops::{
    spawn_mic_passthrough_op, spawn_rebind_virtual_mic_op, spawn_voice_intercom_op,
};

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, HostMediaProfileTransaction, ShutdownDeadline, SystemControlKind,
    negotiate_stream_for_display, ports::media::EncoderConfig, resolve_h264_profile_hint,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, CursorMode, StreamProfile, TransportPathKind, VideoCodecKind,
};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostEncoderRecoveryReceiver, HostMediaConfig,
};
use tracing::{error, info, warn};

use super::{
    ControlRxContext, build_clamped_stream_profile, enforce_software_codec_clamp,
    send_system_control_ack,
};
use crate::{
    host_pumps::subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest},
    host_service::{
        NO_HARDWARE_ENCODER_ACK_REASON, apply_effective_hardware_encoder_deps,
        prepare_host_media_encoder, resolve_runtime_hardware_encoder_preference,
        spawn_prepared_host_media_runner,
    },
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
            if let Some(runner) = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
            cursor_registration.commit();
            return;
        }
        let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let base_cfg = ctx
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let displays = ctx.orchestrator.displays();
        let prefer_hw = resolve_runtime_hardware_encoder_preference(
            ctx.prefer_hardware_codec.load(Ordering::SeqCst),
            ctx.deps.encoder_override.is_some(),
        );
        match ctx
            .subordinate_runners
            .subscribe_display(
                &ctx.deps,
                &ctx.peer_ctrl,
                &ctx.cancel_ctrl,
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

/// 异步处理 `UnsubscribeDisplay`：停止并回收指定独立副屏的从属 `HostMediaRunner`（绝不断主会话）。
pub(super) fn spawn_unsubscribe_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        // 与订阅/热重配串行化，防止构造中的订阅在退订后复活已移除副屏。
        let _guard = ctx.runner_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        ctx.peer_ctrl.release_display(display_id);
    });
}

/// 异步串行执行 `SetHardwareCodec`：更新硬/软编偏好并重新按会话请求档位仲裁格式，同步主/副屏 `HostMediaRunner`。
pub(super) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        if enabled && let Some(block_reason) = nndesk_media::hardware_codec_block_reason() {
            warn!(
                session_id = %ctx.session_id,
                reason = %block_reason,
                "被控端当前硬件编解码受全局护盾拦截，诚实拒绝远端开启硬件编解码请求"
            );
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(block_reason),
            )
            .await;
            return;
        }
        // 策略放行但无可用硬编（或平台不支持、仅硬解）时，必须在改动原子偏好/协商/运行器之前诚实拒绝。
        if enabled
            && !resolve_runtime_hardware_encoder_preference(
                true,
                ctx.deps.encoder_override.is_some(),
            )
        {
            warn!(
                session_id = %ctx.session_id,
                "被控端未检测到可用 GPU 硬件编码器，诚实拒绝远端开启硬件编解码请求"
            );
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::HardwareCodec,
                false,
                Some(NO_HARDWARE_ENCODER_ACK_REASON.to_owned()),
            )
            .await;
            return;
        }
        let prev_prefer_hw = ctx.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let prev_saved_hw = *ctx
            .saved_hw_format
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let record_opt = ctx
            .orchestrator
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == ctx.session_id);
        let expected_generation = record_opt.as_ref().map(|r| r.session_generation);
        let display_id = record_opt.as_ref().map_or(0, |r| r.active_display_id);
        let mut desired_profile = record_opt
            .map(|r| r.current_profile)
            .unwrap_or_else(StreamProfile::balanced);

        if !enabled && prev_prefer_hw {
            let fmt = if prev_codec != VideoCodecKind::H264
                || prev_cfg.chroma != ChromaSubsampling::Yuv420
                || prev_cfg.color_depth != ColorDepth::Bit8
            {
                (prev_codec, prev_cfg.chroma, prev_cfg.color_depth)
            } else {
                (
                    desired_profile.preferred_codec,
                    desired_profile.chroma,
                    desired_profile.color_depth,
                )
            };
            *ctx.saved_hw_format
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(fmt);
        } else if enabled
            && !prev_prefer_hw
            && let Some((saved_codec, saved_chroma, saved_depth)) = ctx
                .saved_hw_format
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            && desired_profile.preferred_codec == VideoCodecKind::H264
            && desired_profile.chroma == ChromaSubsampling::Yuv420
            && desired_profile.color_depth == ColorDepth::Bit8
        {
            desired_profile.preferred_codec = saved_codec;
            desired_profile.chroma = saved_chroma;
            desired_profile.color_depth = saved_depth;
        }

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
        let audio_on = ctx.audio_enabled.load(Ordering::Relaxed);
        next_neg.audio_enabled = audio_on;
        next_neg.true_opus_enabled = audio_on;
        let target_codec = next_neg.selected_codec;

        // 重建完成前绝不提前修改权威 `prefer_hardware_codec` / `effective_fallback` / `negotiated`，
        // 确保失败路径零污染，成功路径按代次安全落盘偏好且保留既有回退约束。
        match rebuild_desktop_media_runner(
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
                        "硬软编码切换提交偏好时会话已退出或代次已变化，跳过过期状态覆写与回执"
                    );
                    return;
                }
                let effective_cfg = ctx
                    .cfg_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                ctx.subordinate_runners
                    .sync_all_runners(
                        &ctx.deps,
                        &ctx.peer_ctrl,
                        &ctx.cancel_ctrl,
                        SyncSubordinatesRequest {
                            codec: effective_neg.selected_codec,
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
                        &ctx.peer_ctrl,
                        &ControlMessage::NegotiateStream(effective_neg),
                    )
                    .await;
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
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
                *ctx.saved_hw_format
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = prev_saved_hw;
                send_system_control_ack(
                    &ctx.peer_ctrl,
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

/// 将热切换 Profile 与真实活跃媒体路径绑定到同一 ABR 状态机，返回编码器应提交的码率与帧率。
///
/// 设计原因：WebRTC 桥活跃时真实媒体路径由 `sample_abr_inputs` 给出（可能为 Direct），
/// 而 Iroh 路径可能仍为 Relay；必须复用 ABR 泵同一采样源并调用 `reconfigure_for_path`，
/// 确保 ABR 当前值与编码器配置完全一致且路径切换会清理旧基线，避免状态分叉或错误压回中继边界。
fn reconfigure_hot_profile_abr(
    abr: &mut nndesk_transport::AbrController,
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> (u32, u16) {
    abr.reconfigure_for_path(profile, path, rtt_ms);
    (abr.current_bitrate_kbps(), abr.current_fps())
}

/// 提交已通过替代运行器验证的非运行器共享配置；失败路径绝不会调用本函数。
fn commit_profile_non_runner_state(
    ctx: &ControlRxContext,
    clipboard_sync: bool,
    saved_hw_format: Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>,
    audio_enabled: bool,
    prev_audio: bool,
    abr: nndesk_transport::AbrController,
) {
    *ctx.abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = abr;
    ctx.peer_ctrl
        .set_video_relay_cap_policy((ctx.relay_cap_policy_provider)());
    ctx.clipboard_sync.store(clipboard_sync, Ordering::Relaxed);
    *ctx.saved_hw_format
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = saved_hw_format;
    if !clipboard_sync {
        ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
    }
    ctx.audio_enabled.store(audio_enabled, Ordering::Relaxed);
    if prev_audio != audio_enabled {
        ctx.audio_rebind_notify.notify_waiters();
    }
}

/// 按候选前完整快照回滚，同时恢复 effective_fallback、协商和保留光标呈现。
async fn rollback_failed_profile_update(ctx: &ControlRxContext, update: &HostProfileUpdate) {
    if !rollback_profile_update(&ctx.orchestrator, ctx.session_id, update) {
        return;
    }
    ctx.subordinate_runners
        .rollback_cursor_requested_mode(update.tx.snapshot.profile.cursor_mode);
    let restored = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == ctx.session_id)
        .map(|record| record.negotiated);
    if let Some(restored) = restored {
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer_ctrl, &ControlMessage::NegotiateStream(restored))
            .await;
        // 协商恢复后才重发保留呈现；发布器已直发的消息不会在这里重复发送。
        for message in ctx.subordinate_runners.reannounce_cursor_presentations() {
            let _ = ctx
                .webrtc_slot
                .send_control_prefer_p2p(&ctx.peer_ctrl, &message)
                .await;
        }
    }
    ctx.subordinate_runners.apply_cursor_capture_modes().await;
}

#[path = "host_control_media_profile.rs"]
mod profile_ops;
#[path = "host_control_media_rebuild.rs"]
mod rebuild_ops;

pub(super) use profile_ops::spawn_hot_profile_update_op;
pub(crate) use profile_ops::spawn_primary_encoder_recovery_watcher;
use rebuild_ops::rebuild_desktop_media_runner;
