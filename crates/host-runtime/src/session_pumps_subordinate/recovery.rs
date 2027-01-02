//! 从属副屏编码器故障恢复监听与订阅/同步请求结构。
//!
//! @author kongweiguang

use super::*;

impl SubordinateDisplayMap {
    pub(super) fn spawn_subordinate_recovery_watcher(
        &self,
        display_id: u16,
        generation: u64,
        entry_cancel: CancellationToken,
        runtime: SubordinateRecoveryRuntime,
        mut rx: HostEncoderRecoveryReceiver,
    ) {
        let map = self.clone();
        tokio::spawn(async move {
            let session_cancel = runtime.session_cancel.clone();
            let mut pending_failure = rx.borrow_and_update().clone();
            let mut pending_claim_config_generation = None;
            let mut recovery_retry_attempts = 0u32;
            loop {
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    break;
                }
                let claim_config_generation = pending_claim_config_generation.take();
                let failure = match pending_failure.take() {
                    Some(failure) => failure,
                    None => tokio::select! {
                        biased;
                        _ = entry_cancel.cancelled() => break,
                        _ = session_cancel.cancelled() => break,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            recovery_retry_attempts = 0;
                            match rx.borrow_and_update().clone() {
                                Some(failure) => failure,
                                None => continue,
                            }
                        }
                    },
                };
                let (snapshot, task_id) =
                    match map.claim_recovery(display_id, generation, claim_config_generation) {
                        RecoveryClaim::Acquired(snapshot, task_id) => (snapshot, task_id),
                        RecoveryClaim::Busy => {
                            recovery_retry_attempts = 0;
                            continue;
                        }
                        RecoveryClaim::StaleConfig => {
                            recovery_retry_attempts = 0;
                            continue;
                        }
                        RecoveryClaim::Stale => break,
                    };
                let expected_config_generation = snapshot.config_generation;
                let requested_chroma = snapshot
                    .pending_sync
                    .as_ref()
                    .map_or(snapshot.requested_chroma, |pending| pending.enc_cfg.chroma);
                let requested_color_depth = snapshot
                    .pending_sync
                    .as_ref()
                    .map_or(snapshot.requested_color_depth, |pending| {
                        pending.enc_cfg.color_depth
                    });
                let target = snapshot
                    .pending_sync
                    .clone()
                    .unwrap_or_else(|| {
                        PendingSubordinateSync::new(
                            snapshot.requested_codec,
                            snapshot.prefer_hw,
                            snapshot.enc_cfg.clone(),
                            snapshot.peer_caps.clone(),
                            snapshot.displays.clone(),
                        )
                    })
                    .with_requires_rebuild(true);
                tracing::warn!(
                    display_id,
                    codec = ?failure.codec,
                    kind = failure.kind.as_str(),
                    "副屏编码器持续失败，按候选链尝试下一编码器恢复该屏"
                );
                let request = recovery_selection_request(
                    snapshot.as_ref(),
                    &target,
                    recovery_retry_attempts > 0,
                );
                let media_config = map.subordinate_media_config(
                    display_id,
                    target.enc_cfg.target_fps,
                    &runtime.peer,
                );
                #[cfg(target_os = "macos")]
                let media_config = media_config.with_mac_capture_capabilities(
                    &runtime.deps.orchestrator.host_capabilities(),
                    &target.peer_caps,
                );
                let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
                let mut effective_deps = runtime.deps.clone();
                effective_deps.prefer_hardware_encoder = target.prefer_hw;
                effective_deps.prefer_vram_zero_copy =
                    effective_deps.prefer_vram_zero_copy && target.prefer_hw;
                let new_generation = map.next_generation.fetch_add(1, Ordering::AcqRel);
                let mut started = None;
                let mut last_err = None;
                for _attempt in 0..3u8 {
                    if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                        break;
                    }
                    match map
                        .prepare_suspend_and_spawn_subordinate(SubordinateHandoffRequest {
                            display_id,
                            expected_runner_generation: generation,
                            expected_config_generation,
                            task_id,
                            deps: &effective_deps,
                            request: request.clone(),
                            media_config: media_config.clone(),
                            pool: pool.clone(),
                        })
                        .await
                    {
                        Ok(value) => {
                            started = Some(value);
                            break;
                        }
                        Err(err) => {
                            let aborted = matches!(err, AppError::Cancelled(_));
                            tracing::warn!(display_id, %err, "副屏运行期恢复失败，重试候选");
                            last_err = Some(err);
                            if aborted {
                                break;
                            }
                        }
                    }
                }
                let Some((mut started, suspended_old_lease)) = started else {
                    recovery_retry_attempts = recovery_retry_attempts.saturating_add(1);
                    let action = map.complete_recovery_exhaustion(
                        display_id,
                        generation,
                        expected_config_generation,
                        task_id,
                        recovery_retry_attempts,
                    );
                    tracing::warn!(display_id, err = ?last_err, "副屏恢复候选构造耗尽，按双代次安排后续恢复");
                    match action {
                        RecoveryExhaustionAction::Exit => break,
                        RecoveryExhaustionAction::WaitForChange => {
                            recovery_retry_attempts = 0;
                            map.rebalance();
                            continue;
                        }
                        RecoveryExhaustionAction::Retry(backoff) => {
                            tokio::select! {
                                biased;
                                _ = entry_cancel.cancelled() => break,
                                _ = session_cancel.cancelled() => break,
                                changed = rx.changed() => {
                                    if changed.is_err() {
                                        break;
                                    }
                                    recovery_retry_attempts = 0;
                                    pending_failure = rx.borrow_and_update().clone();
                                    pending_claim_config_generation = None;
                                },
                                _ = map.wait_recovery_backoff(backoff) => {
                                    pending_failure = Some(failure);
                                    pending_claim_config_generation = Some(expected_config_generation);
                                }
                            }
                            continue;
                        }
                    }
                };
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = started.runner.shutdown(deadline);
                    })
                    .await;
                    map.resume_subordinate_lease_if_current(
                        display_id,
                        generation,
                        suspended_old_lease,
                    )
                    .await;
                    map.clear_rebuild_owner(display_id, task_id);
                    break;
                }
                let new_cancel = session_cancel.child_token();
                started.runner.set_budget_paused(true);
                let new_recovery_rx = started.runner.encoder_recovery_receiver();
                let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
                let bridge_task = map.spawn_entry_bridge(
                    display_id,
                    new_generation,
                    &started.runner,
                    Arc::clone(&runtime.peer),
                    new_cancel.clone(),
                    reg_rx,
                );
                let new_effective = started.effective;
                let replacement = Some(SubordinateEntry {
                    runner: started.runner,
                    requested_codec: target.codec,
                    requested_chroma,
                    requested_color_depth,
                    codec: new_effective.codec,
                    effective: new_effective,
                    prefer_hw: target.prefer_hw,
                    enc_cfg: started.encoder_config,
                    pending_sync: None,
                    generation: new_generation,
                    config_generation: expected_config_generation,
                    active_rebuild_owner: None,
                    rebuild_retry_in_flight: false,
                    next_rebuild_retry_at: None,
                    rebuild_retry_attempts: 0,
                    peer_caps: target.peer_caps,
                    displays: target.displays,
                    cancel: new_cancel.clone(),
                    tasks: vec![bridge_task],
                });
                let outcome = map
                    .submit_candidate(CandidateSubmission {
                        display_id,
                        expected_runner_generation: generation,
                        expected_config_generation,
                        task_id,
                        replacement,
                        new_cancel,
                        reg_tx,
                        runtime: runtime.clone(),
                        recovery_rx: new_recovery_rx,
                        suspended_old_lease,
                    })
                    .await;
                match outcome {
                    CandidateCommitOutcome::StaleConfigOnly => {
                        recovery_retry_attempts = 0;
                        continue;
                    }
                    CandidateCommitOutcome::Committed => {
                        tracing::info!(
                            display_id,
                            codec = ?new_effective.codec,
                            hw = new_effective.hw_accelerated,
                            "副屏运行期编码器恢复成功"
                        );
                        break;
                    }
                    CandidateCommitOutcome::SupersededOrRemoved => break,
                }
            }
        });
    }
}

/// 单连接从属副屏订阅请求参数包。
pub(crate) struct SubscribeDisplayRequest<'a> {
    pub display_id: u16,
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

/// 主会话画质或软硬编解码偏好变更时同步全量从属副屏运行器的参数包。
pub(crate) struct SyncSubordinatesRequest<'a> {
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

