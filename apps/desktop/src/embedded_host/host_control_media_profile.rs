//! 桌面内嵌被控端热重配 Profile 与主屏编码器恢复监听（拆离自 `host_control_media.rs`）。
//
//! @author kongweiguang

use super::{rebuild_ops::rebuild_desktop_media_runner_with_request, *};

/// 异步串行执行 `UpdateProfile` 能力交集钳制热重配，严格遵守软编偏好并同步主/副屏运行器与权威 `NegotiateStream`。
///
/// 事务边界：ABR 上下限/当前码率、音频、剪贴板与保存的硬编格式均先在本地快照上计算，
/// 仅当同编码热切无需重建或替代运行器构造并通过启动验证后才提交；任何失败均保持旧值不变。
pub(in crate::embedded_host::host_control) fn spawn_hot_profile_update_op(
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

/// 由当前运行态还原桌面主屏权威生效格式，供运行期故障恢复跳过已失败候选。
pub(super) fn current_effective_format(ctx: &ControlRxContext) -> EffectiveVideoFormat {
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
