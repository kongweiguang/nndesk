//! 桌面内嵌被控端两阶段租约交接媒体运行器重建（拆离自 `host_control_media.rs`）。
//
//! @author kongweiguang

use super::*;

/// 重建时只给主屏单流份额，避免与仍在运行的副屏争用整条连接。
pub(super) async fn rebuild_desktop_media_runner(
    ctx: &Arc<ControlRxContext>,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_session_core::StreamNegotiation, AppError> {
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

/// 按分阶段采集租约交接协议重建桌面主屏运行器，并提交实际生效配置作为唯一协商真值：
/// Stage 1 先构造候选编码器 -> 暂停旧运行器采集租约 -> Stage 3 打开新采集句柄 -> 提交后零 `.await` 切换 -> 关闭旧实例。
/// 任意后续阶段失败都会先关闭候选运行器释放独占租约，再恢复旧采集租约。
pub(super) async fn rebuild_desktop_media_runner_with_request(
    ctx: &Arc<ControlRxContext>,
    mut request: EncoderSelectionRequest,
    display_id: u16,
    runtime_recovered: bool,
    cursor_mode: Option<CursorMode>,
    profile_fence: Option<HostProfileUpdate>,
    require_hardware_admission: bool,
) -> Result<nndesk_session_core::StreamNegotiation, AppError> {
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
    let recovery_handle =
        spawn_primary_encoder_recovery_watcher(Arc::clone(ctx), recovery_rx, generation);
    *ctx.recovery_watcher
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(
        nndesk_host_runtime::session_control::AbortOnDrop(recovery_handle),
    );

    Ok(negotiation)
}
