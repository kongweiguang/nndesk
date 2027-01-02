//! 无头被控端 `UpdateProfile` 事务化热重配与 ABR 路径绑定（`session_media_reconfig` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_proto::{
    ChromaSubsampling, ColorDepth, StreamProfile, TransportPathKind, VideoCodecKind,
};
use nndesk_session_core::{ControlMessage, HostMediaProfileTransaction};
use tracing::warn;

use super::{
    HostProfileUpdate, commit_profile_negotiation, rebuild::rebuild_media_runner,
    rollback_profile_update,
};
use crate::{
    session_control::{ControlContext, enforce_software_codec_clamp},
    session_pumps::SyncSubordinatesRequest,
};

/// 将热切换 Profile 与真实活跃媒体路径绑定到同一 ABR 状态机，返回编码器应提交的码率与帧率。
///
/// 设计原因：WebRTC 桥活跃时真实媒体路径由 `sample_abr_inputs` 给出（可能为 Direct），
/// 而 Iroh 路径可能仍为 Relay；必须复用 ABR 泵同一采样源并调用 `reconfigure_for_path`，
/// 确保 ABR 当前值与编码器配置完全一致且路径切换会清理旧基线，保持无头与桌面宿主语义一致。
pub(super) fn reconfigure_hot_profile_abr(
    abr: &mut nndesk_net::AbrController,
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> (u32, u16) {
    abr.reconfigure_for_path(profile, path, rtt_ms);
    (abr.current_bitrate_kbps(), abr.current_fps())
}

/// 提交已通过替代运行器验证的非运行器共享配置；失败路径绝不会调用本函数。
fn commit_profile_non_runner_state(
    ctx: &ControlContext,
    clipboard_sync: bool,
    saved_hw_format: Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>,
    audio_enabled: bool,
    prev_audio: bool,
    abr: nndesk_net::AbrController,
) {
    *ctx.abr.lock().unwrap_or_else(|p| p.into_inner()) = abr;
    ctx.peer
        .set_video_relay_cap_policy((ctx.deps.relay_cap_policy_provider)());
    ctx.clipboard_sync_enabled
        .store(clipboard_sync, Ordering::SeqCst);
    *ctx.control_state
        .saved_hw_format
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = saved_hw_format;
    if !clipboard_sync {
        ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
    }
    ctx.audio_enabled.store(audio_enabled, Ordering::SeqCst);
    if prev_audio != audio_enabled {
        ctx.audio_notify.notify_waiters();
    }
}

/// 按候选前完整快照回滚，同时恢复 effective_fallback、协商和保留光标呈现。
async fn rollback_failed_profile_update(ctx: &ControlContext, update: &HostProfileUpdate) {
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
            .send_control_prefer_p2p(&ctx.peer, &ControlMessage::NegotiateStream(restored))
            .await;
        // 协商恢复后才重发保留呈现；发布器已直发的消息不会在这里重复发送。
        for message in ctx.subordinate_runners.reannounce_cursor_presentations() {
            let _ = ctx
                .webrtc_slot
                .send_control_prefer_p2p(&ctx.peer, &message)
                .await;
        }
    }
    ctx.subordinate_runners.apply_cursor_capture_modes().await;
}

/// 异步串行执行 `UpdateProfile` 能力交集热重配并始终回发权威 `NegotiateStream`。
/// 事务边界：ABR/音频/剪贴板/保存格式先本地暂存，替代运行器验证成功后才提交，失败零局部变更。
pub(crate) fn spawn_hot_profile_update_op(
    ctx: Arc<ControlContext>,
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
        if ctx.cancel.is_cancelled() {
            return;
        }
        apply_hot_profile_update(&ctx, &update).await;
    });
}

/// 连接配置仅保存总量，由同步路径统一下发单屏参数。
pub(super) async fn apply_hot_profile_update(
    ctx: &Arc<ControlContext>,
    update: &HostProfileUpdate,
) {
    let profile = &update.tx.candidate_profile;
    let cursor_change_requested = ctx
        .subordinate_runners
        .cursor_requested_mode_changed(profile.cursor_mode);
    let next_clipboard_sync = profile.clipboard_sync;
    let prefer_hw = ctx
        .control_state
        .prefer_hardware_codec
        .load(Ordering::SeqCst);
    let prev_saved_hw_format = *ctx
        .control_state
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
    let mut clamped = if prefer_hw != update.tx.candidate_prefer_hardware_codec {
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

    let next_audio = clamped.audio_enabled && ctx.deps.enable_audio_capture;
    let prev_audio = ctx.audio_enabled.load(Ordering::SeqCst);

    let mut clamped_profile =
        crate::session_pumps::build_negotiated_stream_profile(profile, &clamped);
    clamped_profile.audio_enabled = next_audio;

    let (sample, _) = ctx.webrtc_slot.sample_abr_inputs(&ctx.peer, false);
    let relay_cap_policy = (ctx.deps.relay_cap_policy_provider)();
    let (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr) = {
        let mut next_abr = ctx.abr.lock().unwrap_or_else(|p| p.into_inner()).clone();
        next_abr.set_relay_cap_policy(relay_cap_policy);
        ctx.peer.set_video_relay_cap_policy(relay_cap_policy);
        let (bitrate_kbps, fps) = reconfigure_hot_profile_abr(
            &mut next_abr,
            &clamped_profile,
            sample.stats.path_kind,
            sample.stats.rtt_ms,
        );
        let cfg = ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
        let prev_chroma = cfg.chroma;
        let prev_depth = cfg.color_depth;
        let mut next_cfg = cfg.clone();
        // 同编码热更新保留当前运行器实时采集分辨率，避免覆盖已生效的显示模式或动态缩放尺寸（P3-4）。
        next_cfg.target_fps = fps.min(clamped.target_fps.max(1));
        next_cfg.bitrate_kbps = bitrate_kbps;
        next_cfg.chroma = clamped.chroma;
        next_cfg.color_depth = clamped.color_depth;
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        (prev_codec, prev_chroma, prev_depth, next_cfg, next_abr)
    };

    let prev_runner_hw_allowed = ctx.active_runner_hw_allowed.load(Ordering::Acquire);
    let hw_recovery_needed = prefer_hw && !prev_runner_hw_allowed;
    let color_format_changed = clamped.chroma != prev_chroma || clamped.color_depth != prev_depth;
    if clamped.selected_codec != prev_codec || hw_recovery_needed || color_format_changed {
        match rebuild_media_runner(
            ctx,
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
                    ctx,
                    next_clipboard_sync,
                    next_saved_hw_format,
                    next_audio,
                    prev_audio,
                    next_abr,
                );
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
                            codec: effective_neg.selected_codec,
                            base_cfg: &effective_cfg,
                            peer_caps: &ctx.peer_capabilities,
                            displays: &displays,
                            prefer_hw,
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
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, "无头被控端热切编码器失败，保留原运行器且回滚未提交配置：{err}");
                rollback_failed_profile_update(ctx, update).await;
            }
        }
        return;
    }

    let committed = match commit_profile_negotiation(
        &ctx.orchestrator,
        ctx.session_id,
        update,
        clamped.clone(),
    ) {
        Ok(committed) => committed,
        Err(err) => {
            warn!(session_id = %ctx.session_id, "无头被控端同编码热更新提交失败：{err}");
            rollback_failed_profile_update(ctx, update).await;
            return;
        }
    };
    if cursor_change_requested {
        ctx.subordinate_runners
            .set_cursor_requested_mode(profile.cursor_mode);
        ctx.subordinate_runners.apply_cursor_capture_modes().await;
    }
    commit_profile_non_runner_state(
        ctx,
        next_clipboard_sync,
        next_saved_hw_format,
        next_audio,
        prev_audio,
        next_abr,
    );
    *ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = next_cfg.clone();

    if let Some(r) = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        && (clamped.chroma != prev_chroma || clamped.color_depth != prev_depth)
    {
        r.request_idr();
    }
    ctx.subordinate_runners
        .sync_all_runners(
            &ctx.deps,
            &ctx.peer,
            &ctx.cancel,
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
        .send_control_prefer_p2p(&ctx.peer, &ControlMessage::NegotiateStream(committed))
        .await;
}
