//! 无头主屏媒体运行器分阶段采集租约交接热重建（`session_media_reconfig` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_media::{EncoderSelectionRequest, FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_proto::{CursorMode, VideoCodecKind};
use nndesk_session_core::{
    AppError, ShutdownDeadline, ports::media::EncoderConfig, resolve_h264_profile_hint,
};
use tracing::error;

use super::{
    HostProfileUpdate, commit_profile_negotiation, commit_recovery_negotiation,
    recovery::spawn_primary_encoder_recovery_watcher,
};
use crate::{
    session_control::ControlContext,
    session_pumps::{
        prepare_host_media_encoder, spawn_prepared_host_media_runner, spawn_runner_bridges,
    },
};

/// 重建时只给主屏单流份额，避免与仍在运行的副屏争用整条连接。
pub(super) async fn rebuild_media_runner(
    ctx: &Arc<ControlContext>,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_session_core::StreamNegotiation, AppError> {
    let prefer_hw = ctx
        .control_state
        .prefer_hardware_codec
        .load(Ordering::SeqCst);
    let request = EncoderSelectionRequest::new(
        codec,
        next_cfg,
        prefer_hw,
        ctx.peer_capabilities.supported_codecs.clone(),
        resolve_h264_profile_hint(&ctx.peer_capabilities),
    );
    rebuild_media_runner_with_request(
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
async fn shutdown_candidate_runner(mut runner: HostMediaRunner) {
    let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    let _ = tokio::task::spawn_blocking(move || {
        let _ = runner.shutdown(stop_deadline);
    })
    .await;
}

/// 在暂停失败或候选回滚后异步恢复旧采集租约；若恢复失败则显式告警，交由旧运行器 `fatal_exit` 上报终态。
async fn resume_old_capture_lease(
    old_lease: Option<nndesk_media::HostCaptureLeaseHandle>,
    session_id: nndesk_proto::SessionId,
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

/// 按分阶段采集租约交接协议重建无头主屏运行器，并提交实际生效配置作为唯一协商真值：
/// Stage 1 先构造候选编码器 -> 暂停旧运行器采集租约 -> Stage 3 打开新采集句柄 -> 提交后零 `.await` 切换 -> 关闭旧实例。
pub(super) async fn rebuild_media_runner_with_request(
    ctx: &Arc<ControlContext>,
    mut request: EncoderSelectionRequest,
    display_id: u16,
    runtime_recovered: bool,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_session_core::StreamNegotiation, AppError> {
    if ctx.cancel.is_cancelled() {
        return Err(AppError::Cancelled("会话已断开".to_owned()));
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
    let prefer_hw = request.prefer_hardware;
    let connection_cfg = request.config.clone();
    let mut effective_deps = ctx.deps.clone();
    effective_deps.prefer_hardware_encoder = prefer_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;
    request.config = ctx.subordinate_runners.primary_config(request.config);
    let target_fps = request.config.target_fps;
    let cursor_capture_mode = cursor_mode.map_or_else(
        || ctx.subordinate_runners.primary_cursor_capture_mode(),
        |mode| ctx.subordinate_runners.plan_primary_cursor_mode_for(mode),
    );

    // Stage 1：先完成候选编码器构造，失败时旧运行器从未暂停。
    let prepared =
        prepare_host_media_encoder(&effective_deps, request, require_hardware_admission).await?;
    if ctx.cancel.is_cancelled() {
        return Err(AppError::Cancelled("会话已断开".to_owned()));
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
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|runner| runner.capture_backend_label() == Some("DXGI"))
        .map(HostMediaRunner::capture_lease_handle);
    if let Some(lease) = old_lease.clone() {
        let suspend_result = tokio::task::spawn_blocking(move || {
            lease.suspend_capture_lease(Duration::from_secs(2))
        })
        .await;
        match suspend_result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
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
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or(1, HostMediaRunner::next_frame_seq);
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
    .with_backpressure_token(ctx.peer.video_send_backpressure_token(display_id))
    .with_still_refinement_flag(
        ctx.subordinate_runners.still_refinement_enabled_flag(),
        crate::session_pumps::build_still_refinement_link_probe(
            Arc::clone(&ctx.peer),
            display_id,
            ctx.subordinate_runners.active_enc_cfg_arc(),
        ),
    );
    #[cfg(target_os = "macos")]
    let media_config = media_config.with_mac_capture_capabilities(
        &ctx.orchestrator.host_capabilities(),
        &ctx.peer_capabilities,
    );
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);

    // Stage 3：消费 Stage 1 编码器并打开独占采集句柄；失败即恢复旧租约。
    let started =
        match spawn_prepared_host_media_runner(&effective_deps, prepared, media_config, pool).await
        {
            Ok(started) => started,
            Err(err) => {
                resume_old_capture_lease(old_lease, ctx.session_id).await;
                return Err(err);
            }
        };

    if ctx.cancel.is_cancelled() {
        shutdown_candidate_runner(started.runner).await;
        resume_old_capture_lease(old_lease, ctx.session_id).await;
        return Err(AppError::Cancelled("会话已断开".to_owned()));
    }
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
    // 权威提交后零 `.await` 立即完成桥接切换与共享运行器替换。
    if let Some(mode) = cursor_mode {
        ctx.subordinate_runners.set_cursor_requested_mode(mode);
    }
    let fatal_handle = crate::session_pumps::spawn_host_media_fatal_watcher(
        started.runner.fatal_exit_receiver(),
        Arc::clone(&ctx.peer),
        Arc::clone(&ctx.orchestrator),
        ctx.session_id,
        ctx.cancel.clone(),
    );
    *ctx.fatal_watcher.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(crate::session_control::AbortOnDrop(fatal_handle));
    let recovery_rx = started.runner.encoder_recovery_receiver();
    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = effective.codec;
    let mut committed_cfg = started.encoder_config.clone();
    committed_cfg.bitrate_kbps = connection_cfg.bitrate_kbps;
    *ctx.active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = committed_cfg;
    ctx.active_hw_encode
        .store(effective.hw_accelerated, Ordering::Release);
    ctx.active_runner_hw_allowed
        .store(started.effective_hw_allowed, Ordering::Release);
    *ctx.active_capture_backend
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = started.capture_backend;
    started.runner.request_idr();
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
    *ctx.media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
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
    let active_bridge_cancel = ctx
        .runner_bridge_cancel
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let video_bridge = {
        let runner_guard = ctx.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(runner) = runner_guard.as_ref() else {
            return Err(AppError::InvalidState(
                "热重配后的主媒体运行器已被并发替换".to_owned(),
            ));
        };
        spawn_runner_bridges(
            runner,
            Arc::clone(&ctx.peer),
            ctx.subordinate_runners.clone(),
            active_bridge_cancel.clone(),
            primary_generation,
        )
    };
    drop(video_bridge);
    drop(
        ctx.subordinate_runners
            .spawn_primary_cursor_pump(&active_bridge_cancel),
    );
    ctx.subordinate_runners.invalidate_primary_applied();
    let generation = primary_generation;
    ctx.primary_recovery_exhausted
        .store(false, Ordering::Release);
    let recovery_handle =
        spawn_primary_encoder_recovery_watcher(Arc::clone(ctx), recovery_rx, generation);
    *ctx.recovery_watcher
        .lock()
        .unwrap_or_else(|p| p.into_inner()) =
        Some(crate::session_control::AbortOnDrop(recovery_handle));

    Ok(negotiation)
}
