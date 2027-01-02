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

/// 异步串行执行 `UpdateProfile` 能力交集钳制热重配，严格遵守软编偏好并同步主/副屏运行器与权威 `NegotiateStream`。
///
/// 事务边界：ABR 上下限/当前码率、音频、剪贴板与保存的硬编格式均先在本地快照上计算，
/// 仅当同编码热切无需重建或替代运行器构造并通过启动验证后才提交；任何失败均保持旧值不变。
pub(super) fn spawn_hot_profile_update_op(
    ctx: Arc<ControlRxContext>,
    tx: HostMediaProfileTransaction,
) {
    let Some(generation) = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == ctx.session_id)
        .map(|record| record.session_generation)
    else {
        warn!(session_id = %ctx.session_id, "Profile 候选对应的会话已退出");
        return;
    };
    let update = HostProfileUpdate::new(generation, tx);
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        let profile = &update.tx.candidate_profile;
        let cursor_change_requested = ctx
            .subordinate_runners
            .cursor_requested_mode_changed(profile.cursor_mode);
        let current_prefer_hw_pref = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
        let prefer_hw = resolve_runtime_hardware_encoder_preference(
            current_prefer_hw_pref,
            ctx.deps.encoder_override.is_some(),
        );
        let next_clipboard_sync = profile.clipboard_sync;
        let prev_saved_hw_format = *ctx
            .saved_hw_format
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let next_saved_hw_format = if prefer_hw {
            None
        } else if profile.preferred_codec != VideoCodecKind::H264
            || profile.chroma != ChromaSubsampling::Yuv420
            || profile.color_depth != ColorDepth::Bit8
        {
            Some((profile.preferred_codec, profile.chroma, profile.color_depth))
        } else {
            prev_saved_hw_format
        };

        // 若硬/软编偏好在事务安装与获取 `runner_op_lock` 之间发生变化，按当前权威偏好重算候选协商，
        // 避免并发交叠后残留旧偏好钳制；若候选 revision 已过期则保留原快照由后续围栏拦截。
        let mut clamped = if current_prefer_hw_pref != update.tx.candidate_prefer_hardware_codec {
            ctx.orchestrator
                .recompute_candidate_profile_negotiation_if_current(
                    ctx.session_id,
                    update.generation,
                    update.tx.candidate_revision,
                    &update.tx.candidate_previous_profile,
                    profile,
                )
                .unwrap_or_else(|| update.tx.candidate_negotiation.clone())
        } else {
            update.tx.candidate_negotiation.clone()
        };
        enforce_software_codec_clamp(&mut clamped, prefer_hw);
        let displays = ctx.orchestrator.displays();

        let prev_audio = ctx.audio_enabled.load(Ordering::Relaxed);
        let next_audio = clamped.audio_enabled && ctx.deps.enable_audio_capture;
        let clamped_profile = build_clamped_stream_profile(profile, &clamped);

        let (sample, _) = ctx.webrtc_slot.sample_abr_inputs(&ctx.peer_ctrl, false);
        let relay_cap_policy = (ctx.relay_cap_policy_provider)();
        let (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr) = {
            let mut next_abr = ctx
                .abr_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            next_abr.set_relay_cap_policy(relay_cap_policy);
            ctx.peer_ctrl.set_video_relay_cap_policy(relay_cap_policy);
            let (bitrate_kbps, fps) = reconfigure_hot_profile_abr(
                &mut next_abr,
                &clamped_profile,
                sample.stats.path_kind,
                sample.stats.rtt_ms,
            );
            let cfg_guard = ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            let prev_chroma = cfg_guard.chroma;
            let prev_depth = cfg_guard.color_depth;
            let mut next_cfg = cfg_guard.clone();
            next_cfg.target_fps = fps.min(clamped.target_fps.max(1));
            next_cfg.bitrate_kbps = bitrate_kbps;
            next_cfg.chroma = clamped.chroma;
            next_cfg.color_depth = clamped.color_depth;
            let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
            (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr)
        };

        let prev_runner_hw_allowed = ctx.active_runner_hw_allowed.load(Ordering::Acquire);
        // 仅依据运行器启动边界真实采用的硬编准入值裁决恢复资格，避免文案（如自动恢复提示）误阻塞重测恢复；
        // 已实际尝试硬编并失败回退的运行器 `prev_runner_hw_allowed == true`，不会因码率微调反复重试。
        let hw_recovery_needed = prefer_hw && !prev_runner_hw_allowed;
        let color_format_changed =
            clamped.chroma != prev_chroma || clamped.color_depth != prev_depth;
        if clamped.selected_codec != prev_codec || hw_recovery_needed || color_format_changed {
            match rebuild_desktop_media_runner(
                &ctx,
                clamped.selected_codec,
                next_cfg.clone(),
                clamped.display_id,
                cursor_change_requested.then_some(profile.cursor_mode),
                Some(update.clone()),
                false,
            )
            .await
            {
                Ok(effective_neg) => {
                    if cursor_change_requested {
                        ctx.subordinate_runners
                            .set_cursor_requested_mode(profile.cursor_mode);
                        ctx.subordinate_runners.apply_cursor_capture_modes().await;
                    }
                    commit_profile_non_runner_state(
                        &ctx,
                        next_clipboard_sync,
                        next_saved_hw_format,
                        next_audio,
                        prev_audio,
                        next_abr,
                    );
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
                                prefer_hw,
                            },
                        )
                        .await;
                    info!(
                        session_id = %ctx.session_id,
                        from = ?prev_codec,
                        to = ?effective_neg.selected_codec,
                        "被控端热切编码器完成，回发最新 NegotiateStream"
                    );
                    let _ = ctx
                        .webrtc_slot
                        .send_control_prefer_p2p(
                            &ctx.peer_ctrl,
                            &ControlMessage::NegotiateStream(effective_neg),
                        )
                        .await;
                }
                Err(err) => {
                    warn!(session_id = %ctx.session_id, "热切编码器失败，保留原运行器且回滚未提交配置：{err}");
                    rollback_failed_profile_update(&ctx, &update).await;
                }
            }
            return;
        }

        let committed = match commit_profile_negotiation(
            &ctx.orchestrator,
            ctx.session_id,
            &update,
            clamped.clone(),
        ) {
            Ok(committed) => committed,
            Err(err) => {
                warn!(session_id = %ctx.session_id, "桌面被控端同编码热更新提交失败：{err}");
                rollback_failed_profile_update(&ctx, &update).await;
                return;
            }
        };
        if cursor_change_requested {
            ctx.subordinate_runners
                .set_cursor_requested_mode(profile.cursor_mode);
            ctx.subordinate_runners.apply_cursor_capture_modes().await;
        }
        commit_profile_non_runner_state(
            &ctx,
            next_clipboard_sync,
            next_saved_hw_format,
            next_audio,
            prev_audio,
            next_abr,
        );
        *ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = next_cfg.clone();

        if let Some(runner) = ctx
            .runner_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && (clamped.chroma != prev_chroma || clamped.color_depth != prev_depth)
        {
            runner.request_idr();
        }
        ctx.subordinate_runners
            .sync_all_runners(
                &ctx.deps,
                &ctx.peer_ctrl,
                &ctx.cancel_ctrl,
                SyncSubordinatesRequest {
                    codec: committed.selected_codec,
                    base_cfg: &next_cfg,
                    peer_caps: &ctx.peer_capabilities,
                    displays: &displays,
                    prefer_hw,
                },
            )
            .await;
        let _ = ctx
            .webrtc_slot
            .send_control_prefer_p2p(&ctx.peer_ctrl, &ControlMessage::NegotiateStream(committed))
            .await;
    });
}

/// 重建时只给主屏单流份额，避免与仍在运行的副屏争用整条连接。
async fn rebuild_desktop_media_runner(
    ctx: &Arc<ControlRxContext>,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_application::StreamNegotiation, AppError> {
    let prefer_hw = resolve_runtime_hardware_encoder_preference(
        ctx.prefer_hardware_codec.load(Ordering::SeqCst),
        ctx.deps.encoder_override.is_some(),
    );
    let request = EncoderSelectionRequest::new(
        codec,
        next_cfg,
        prefer_hw,
        ctx.peer_capabilities.supported_codecs.clone(),
        resolve_h264_profile_hint(&ctx.peer_capabilities),
    );
    rebuild_desktop_media_runner_with_request(
        ctx,
        request,
        display_id,
        false,
        cursor_mode,
        profile_fence,
        require_hardware_admission,
    )
    .await
}

/// 异步回收未提交成功的候选运行器，确保先释放新 DXGI 租约再尝试恢复旧运行器。
async fn shutdown_candidate_runner(mut runner: nndesk_media::HostMediaRunner) {
    let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    let _ = tokio::task::spawn_blocking(move || {
        let _ = runner.shutdown(stop_deadline);
    })
    .await;
}

/// 在暂停失败或候选回滚后异步恢复旧采集租约；若恢复失败则显式告警，交由旧运行器 `fatal_exit` 上报终态。
async fn resume_old_capture_lease(
    old_lease: Option<nndesk_media::HostCaptureLeaseHandle>,
    session_id: nndesk_domain::SessionId,
) {
    let Some(lease) = old_lease else {
        return;
    };
    match tokio::task::spawn_blocking(move || lease.resume_capture_lease(Duration::from_secs(2)))
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            error!(
                session_id = %session_id,
                error = %err,
                "热重建回滚后恢复旧采集租约失败，媒体线程将通过 fatal_exit 终止会话"
            );
        }
        Err(join_err) => {
            error!(
                session_id = %session_id,
                error = %join_err,
                "热重建回滚后恢复旧采集租约任务异常终止"
            );
        }
    }
}

/// 按分阶段采集租约交接协议重建桌面主屏运行器，并提交实际生效配置作为唯一协商真值：
/// Stage 1 先构造候选编码器 -> 暂停旧运行器采集租约 -> Stage 3 打开新采集句柄 -> 提交后零 `.await` 切换 -> 关闭旧实例。
/// 任意后续阶段失败都会先关闭候选运行器释放独占租约，再恢复旧采集租约。
async fn rebuild_desktop_media_runner_with_request(
    ctx: &Arc<ControlRxContext>,
    mut request: EncoderSelectionRequest,
    display_id: u16,
    runtime_recovered: bool,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_application::StreamNegotiation, AppError> {
    if ctx.cancel_ctrl.is_cancelled() {
        return Err(AppError::Cancelled(
            "会话已断开，取消媒体管线热重建".to_owned(),
        ));
    }
    let fallback_record = ctx
        .orchestrator
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == ctx.session_id)
        .ok_or_else(|| AppError::NotFound(format!("未找到会话 {}", ctx.session_id)))?;
    // 硬件切换与运行期恢复必须在启动前固定已提交 Profile，pending B 不得被提升。
    let expected_committed_profile = ctx
        .orchestrator
        .committed_host_media_profile(ctx.session_id)
        .map(|snapshot| snapshot.profile)
        .ok_or_else(|| AppError::NotFound(format!("未找到会话 {}", ctx.session_id)))?;
    let expected_session_generation = fallback_record.session_generation;
    if let Some(update) = &profile_fence
        && fallback_record.session_generation != update.generation
    {
        return Err(AppError::Conflict("重建前会话代次已变化".to_owned()));
    }
    if !ctx
        .subordinate_runners
        .can_attach_primary_runner(display_id)
    {
        return Err(AppError::Conflict(
            "主屏光标初始呈现槽仍被上一替换占用，拒绝提前暂停当前运行器".to_owned(),
        ));
    }

    let requested_codec = request.codec;
    let requested_chroma = request.config.chroma;
    let requested_depth = request.config.color_depth;
    let connection_cfg = request.config.clone();
    let (effective_deps, prefer_hw) =
        apply_effective_hardware_encoder_deps(&ctx.deps, request.prefer_hardware);
    request.prefer_hardware = prefer_hw;
    request.config = ctx.subordinate_runners.primary_config(request.config);
    let target_fps = request.config.target_fps;
    let cursor_capture_mode = cursor_mode.map_or_else(
        || ctx.subordinate_runners.primary_cursor_capture_mode(),
        |mode| ctx.subordinate_runners.plan_primary_cursor_mode_for(mode),
    );

    // Stage 1：先完成候选编码器构造，失败时旧运行器从未暂停、零画面抖动。
    let prepared =
        prepare_host_media_encoder(&effective_deps, request, require_hardware_admission).await?;
    if ctx.cancel_ctrl.is_cancelled() {
        return Err(AppError::Cancelled(
            "会话已断开，取消媒体管线热重建".to_owned(),
        ));
    }
    if !ctx
        .subordinate_runners
        .can_attach_primary_runner(display_id)
    {
        return Err(AppError::Conflict(
            "主屏光标初始呈现槽仍被上一替换占用，拒绝提前暂停当前运行器".to_owned(),
        ));
    }

    // Stage 2：仅对持有独占 DXGI 租约的运行器暂停采集租约，避免对 GDI/SCK/PipeWire 或阻塞态非 DXGI 采集器做无效等待。
    let old_lease = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|runner| runner.capture_backend_label() == Some("DXGI"))
        .map(nndesk_media::HostMediaRunner::capture_lease_handle);
    if let Some(lease) = old_lease.clone() {
        let suspend_result = tokio::task::spawn_blocking(move || {
            lease.suspend_capture_lease(Duration::from_secs(2))
        })
        .await;
        match suspend_result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                // 暂停超时或错误后不能假设旧线程仍处于活跃采集态，必须显式尝试恢复。
                resume_old_capture_lease(old_lease, ctx.session_id).await;
                return Err(err);
            }
            Err(join_err) => {
                resume_old_capture_lease(old_lease, ctx.session_id).await;
                return Err(AppError::Internal(format!(
                    "暂停旧采集租约任务异常终止：{join_err}"
                )));
            }
        }
    }

    let carry_seq = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or(1, nndesk_media::HostMediaRunner::next_frame_seq);
    let media_config = HostMediaConfig {
        initial_display_id: display_id,
        target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    }
    .with_initial_frame_seq(carry_seq)
    .with_cursor_capture_mode(cursor_capture_mode)
    .with_backpressure_token(ctx.peer_ctrl.video_send_backpressure_token(display_id))
    .with_still_refinement_flag(
        ctx.subordinate_runners.still_refinement_enabled_flag(),
        crate::host_service::build_still_refinement_link_probe(
            Arc::clone(&ctx.peer_ctrl),
            display_id,
            ctx.subordinate_runners.active_enc_cfg_arc(),
        ),
    );
    #[cfg(target_os = "macos")]
    let media_config = media_config.with_mac_capture_capabilities(
        &ctx.orchestrator.host_capabilities(),
        &ctx.peer_capabilities,
    );
    let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);

    // Stage 3：消费 Stage 1 编码器并打开独占采集句柄；失败即恢复旧租约。
    let started = match spawn_prepared_host_media_runner(
        &effective_deps,
        prepared,
        media_config,
        pool,
        false,
    )
    .await
    {
        Ok(started) => started,
        Err(err) => {
            resume_old_capture_lease(old_lease, ctx.session_id).await;
            return Err(err);
        }
    };

    if ctx.cancel_ctrl.is_cancelled() {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        return Err(AppError::Cancelled(
            "会话已断开，回收刚创建的媒体管线".to_owned(),
        ));
    }
    // 显式开启硬编时必须在提交新运行器与权威偏好前核验最终启动边界准入：
    // 若首次检查后策略/能力翻转导致运行器实际未获硬编准入，先销毁候选再恢复旧租约。
    if require_hardware_admission && !started.effective_hw_allowed {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        let reason = nndesk_media::hardware_codec_block_reason().unwrap_or_else(|| {
            "被控端硬件编码准入在启动边界已失效，已保留原有编码配置".to_string()
        });
        return Err(AppError::Media(reason));
    }
    // 在任何共享 runner、Profile 或 cursor 状态变化前提交权威流配置；失败先关闭候选再恢复旧租约。
    let record = if profile_fence.is_some() {
        // Profile 候选必须基于自己派遣时的协商快照，不能读取后到候选 C 的状态。
        fallback_record.clone()
    } else {
        ctx.orchestrator
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == ctx.session_id)
            .unwrap_or(fallback_record)
    };
    if record.session_generation != expected_session_generation {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        return Err(AppError::Conflict("重建期间会话代次已变化".to_owned()));
    }
    if !ctx
        .subordinate_runners
        .can_attach_primary_runner(display_id)
    {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        return Err(AppError::Conflict(
            "主屏光标初始呈现槽仍被上一替换占用，拒绝提前提交替换配置".to_owned(),
        ));
    }
    let effective = started.effective;
    let negotiation = nndesk_media::apply_effective_format_to_negotiation(
        &record.negotiated,
        requested_codec,
        requested_chroma,
        requested_depth,
        &effective,
        runtime_recovered,
    );
    let commit_result = match profile_fence.as_ref() {
        Some(update) => {
            commit_profile_negotiation(&ctx.orchestrator, ctx.session_id, update, negotiation)
        }
        None => commit_recovery_negotiation(
            &ctx.orchestrator,
            ctx.session_id,
            expected_session_generation,
            &expected_committed_profile,
            negotiation,
        ),
    };
    let negotiation = match commit_result {
        Ok(committed) => committed,
        Err(err) => {
            shutdown_candidate_runner(started.runner).await;
            resume_old_capture_lease(old_lease, ctx.session_id).await;
            return Err(err);
        }
    };
    let Some(primary_generation) = ctx
        .subordinate_runners
        .attach_primary_runner(&started.runner, display_id)
    else {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        return Err(AppError::Conflict("主屏 runner 在提交时已过期".to_owned()));
    };
    // 权威提交后零 `.await` 立即完成共享运行器与接收槽替换。
    if let Some(mode) = cursor_mode {
        ctx.subordinate_runners.set_cursor_requested_mode(mode);
    }
    drop(crate::host_pumps::spawn_host_media_fatal_watcher(
        started.runner.fatal_exit_receiver(),
        Arc::clone(&ctx.peer_ctrl),
        Arc::clone(&ctx.orchestrator),
        ctx.session_id,
        ctx.cancel_ctrl.clone(),
    ));
    let recovery_rx = started.runner.encoder_recovery_receiver();
    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = effective.codec;
    let mut committed_cfg = started.encoder_config.clone();
    committed_cfg.bitrate_kbps = connection_cfg.bitrate_kbps;
    *ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = committed_cfg;
    ctx.active_hw_encode
        .store(effective.hw_accelerated, Ordering::Release);
    ctx.active_runner_hw_allowed
        .store(started.effective_hw_allowed, Ordering::Release);
    *ctx.active_capture_backend
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = started.capture_backend;
    started.runner.request_idr();
    let old_runner = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    let encoded_receiver = started.runner.encoded_receiver().clone();
    *ctx.runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
    *ctx.encoded_rx_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = (encoded_receiver, primary_generation);
    drop(old_lease);
    ctx.subordinate_runners
        .reconcile_cursor_capture_modes()
        .await;
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    ctx.request_video_capabilities_publish(true);
    drop(
        ctx.subordinate_runners
            .spawn_primary_cursor_pump(&ctx.cancel_ctrl),
    );
    ctx.subordinate_runners.invalidate_primary_applied();
    let generation = primary_generation;
    ctx.primary_recovery_exhausted
        .store(false, std::sync::atomic::Ordering::Release);
    drop(spawn_primary_encoder_recovery_watcher(
        Arc::clone(ctx),
        recovery_rx,
        generation,
    ));

    Ok(negotiation)
}

/// 由当前运行态还原桌面主屏权威生效格式，供运行期故障恢复跳过已失败候选。
fn current_effective_format(ctx: &ControlRxContext) -> EffectiveVideoFormat {
    let codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
    let cfg = ctx
        .cfg_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut effective = EffectiveVideoFormat::baseline_for(codec, &cfg);
    effective.hw_accelerated = ctx.active_hw_encode.load(Ordering::Acquire);
    effective
}

/// 监听主屏媒体线程持续编码/重配失败，按候选链自动降级重建且不修改用户硬编偏好。
pub(crate) fn spawn_primary_encoder_recovery_watcher(
    ctx: Arc<ControlRxContext>,
    mut rx: HostEncoderRecoveryReceiver,
    generation: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if ctx.cancel_ctrl.is_cancelled() {
                break;
            }
            let failure = if let Some(failure) = rx.borrow_and_update().clone() {
                failure
            } else {
                tokio::select! {
                    biased;
                    _ = ctx.cancel_ctrl.cancelled() => break,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        continue;
                    }
                }
            };
            let _guard = ctx.runner_op_lock.lock().await;
            if ctx.cancel_ctrl.is_cancelled()
                || ctx.primary_runner_generation.load(Ordering::Acquire) != generation
            {
                break;
            }
            let current = current_effective_format(&ctx);
            let cfg = ctx
                .cfg_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let prefer_hw = resolve_runtime_hardware_encoder_preference(
                ctx.prefer_hardware_codec.load(Ordering::SeqCst),
                ctx.deps.encoder_override.is_some(),
            );
            let request = EncoderSelectionRequest {
                codec: current.codec,
                config: cfg,
                prefer_hardware: prefer_hw,
                peer_supported_codecs: ctx.peer_capabilities.supported_codecs.clone(),
                h264_profile_hint: resolve_h264_profile_hint(&ctx.peer_capabilities),
                resume_after: Some(current),
            };
            let display_id = ctx
                .orchestrator
                .active_sessions()
                .into_iter()
                .find(|r| r.session_id == ctx.session_id)
                .map_or(0, |r| r.negotiated.display_id);
            warn!(
                session_id = %ctx.session_id,
                codec = ?failure.codec,
                kind = failure.kind.as_str(),
                "主屏编码器持续失败，按候选链尝试下一编码器恢复会话"
            );
            let mut last_err = None;
            let mut recovered = None;
            for attempt in 0..3u8 {
                if ctx.cancel_ctrl.is_cancelled()
                    || ctx.primary_runner_generation.load(Ordering::Acquire) != generation
                {
                    break;
                }
                match rebuild_desktop_media_runner_with_request(
                    &ctx,
                    request.clone(),
                    display_id,
                    true,
                    None,
                    None,
                    false,
                )
                .await
                {
                    Ok(negotiation) => {
                        recovered = Some(negotiation);
                        break;
                    }
                    Err(err) => {
                        warn!(session_id = %ctx.session_id, attempt, "运行期编码器恢复失败：{err}");
                        last_err = Some(err);
                        if attempt + 1 < 3 {
                            tokio::select! {
                                _ = ctx.cancel_ctrl.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                            }
                        }
                    }
                }
            }
            if let Some(negotiation) = recovered {
                let _ = ctx
                    .webrtc_slot
                    .send_control_prefer_p2p(
                        &ctx.peer_ctrl,
                        &ControlMessage::NegotiateStream(negotiation),
                    )
                    .await;
            } else if last_err.is_some() {
                ctx.primary_recovery_exhausted
                    .store(true, Ordering::Release);
                warn!(session_id = %ctx.session_id, "主屏恢复候选重试耗尽，恢复任务干净终止");
            }
            break;
        }
    })
}

#[cfg(test)]
#[path = "../tests/units/capture_lease_handoff.rs"]
mod capture_lease_handoff_tests;
#[cfg(test)]
#[path = "../tests/units/hot_profile_relay.rs"]
mod hot_profile_relay_tests;
