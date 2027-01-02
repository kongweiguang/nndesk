//! 从属副屏租约交接、候选提交与平滑热重建实现。
//!
//! @author kongweiguang

use super::*;

impl SubordinateDisplayMap {
    /// 仅清理由指定 task_id 拥有的重建标记，旧任务不得清理新所有者。
    pub(super) fn clear_rebuild_owner(&self, display_id: u16, task_id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.get_mut(&display_id)
            && entry.active_rebuild_owner == Some(task_id)
        {
            entry.active_rebuild_owner = None;
            entry.rebuild_retry_in_flight = false;
            entry.next_rebuild_retry_at = None;
        }
    }

    /// 构建失败只在所有权仍属于该任务时清理；配置过期不得覆写或暂停较新的健康 runner。
    pub(super) fn fail_rebuild_owner(
        &self,
        display_id: u16,
        task_id: u64,
        expected_config_generation: u64,
        pending: PendingSubordinateSync,
    ) {
        let cleaned = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard.get_mut(&display_id)
                && entry.active_rebuild_owner == Some(task_id)
            {
                if entry.config_generation == expected_config_generation {
                    entry.pending_sync = Some(pending);
                    entry.rebuild_retry_attempts = entry.rebuild_retry_attempts.saturating_add(1);
                    entry.next_rebuild_retry_at =
                        Some(Instant::now() + rebuild_retry_backoff(entry.rebuild_retry_attempts));
                    entry.runner.set_budget_paused(true);
                }
                entry.active_rebuild_owner = None;
                entry.rebuild_retry_in_flight = false;
                true
            } else {
                false
            }
        };
        if cleaned {
            // 锁外按最新配置重新发布预算；过期失败只释放所有权，不反向静音新 runner。
            self.rebalance();
        }
    }

    /// 仅当目标副屏仍在映射内且代次匹配时恢复其被暂停的采集租约，避免唤醒已移除或已被替代的旧运行器。
    pub(super) async fn resume_subordinate_lease_if_current(
        &self,
        display_id: u16,
        expected_runner_generation: u64,
        old_lease: Option<nndesk_media::HostCaptureLeaseHandle>,
    ) {
        let Some(lease) = old_lease else {
            return;
        };
        let still_current = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| entry.generation == expected_runner_generation);
        if !still_current {
            return;
        }
        match tokio::task::spawn_blocking(move || {
            lease.resume_capture_lease(Duration::from_secs(2))
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::error!(
                    display_id,
                    error = %err,
                    "副屏重建回滚后恢复旧采集租约失败，媒体线程将通过 fatal_exit 退出"
                );
            }
            Err(join_err) => {
                tracing::error!(
                    display_id,
                    error = %join_err,
                    "副屏重建回滚后恢复旧采集租约任务异常终止"
                );
            }
        }
    }

    /// 统一执行副屏两阶段租约交接启动：Stage 1 预构造编码器 -> 校验 owner 后暂停旧租约 -> Stage 3 打开新采集句柄。
    pub(super) async fn prepare_suspend_and_spawn_subordinate(
        &self,
        handoff: SubordinateHandoffRequest<'_>,
    ) -> Result<
        (
            super::super::media::StartedHostMedia,
            Option<nndesk_media::HostCaptureLeaseHandle>,
        ),
        AppError,
    > {
        let SubordinateHandoffRequest {
            display_id,
            expected_runner_generation,
            expected_config_generation,
            task_id,
            deps,
            request,
            media_config,
            pool,
        } = handoff;
        let prepared = prepare_host_media_encoder(deps, request, false).await?;
        let old_lease = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let Some(entry) = guard.get(&display_id) else {
                return Err(AppError::Cancelled("副屏在重建期间已移除".to_owned()));
            };
            if entry.generation != expected_runner_generation
                || entry.config_generation != expected_config_generation
                || entry.active_rebuild_owner != Some(task_id)
            {
                return Err(AppError::Cancelled(
                    "副屏重建所有权或配置代次已变更".to_owned(),
                ));
            }
            // 仅对持有独占 DXGI 租约的副屏暂停采集租约，避免非 DXGI 阻塞采集器或满命令队列阻止恢复重建。
            (entry.runner.capture_backend_label() == Some("DXGI"))
                .then(|| entry.runner.capture_lease_handle())
        };
        if let Some(lease) = old_lease.clone() {
            let suspend_res = tokio::task::spawn_blocking(move || {
                lease.suspend_capture_lease(Duration::from_secs(2))
            })
            .await;
            match suspend_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    self.resume_subordinate_lease_if_current(
                        display_id,
                        expected_runner_generation,
                        old_lease,
                    )
                    .await;
                    return Err(err);
                }
                Err(join_err) => {
                    self.resume_subordinate_lease_if_current(
                        display_id,
                        expected_runner_generation,
                        old_lease,
                    )
                    .await;
                    return Err(AppError::Internal(format!(
                        "暂停副屏旧采集租约任务异常终止：{join_err}"
                    )));
                }
            }
        }
        match spawn_prepared_host_media_runner(deps, prepared, media_config, pool).await {
            Ok(started) => Ok((started, old_lease)),
            Err(err) => {
                self.resume_subordinate_lease_if_current(
                    display_id,
                    expected_runner_generation,
                    old_lease,
                )
                .await;
                Err(err)
            }
        }
    }

    /// 三路重建唯一的候选提交入口，按 runner、配置和任务所有权三元组返回明确结果。
    /// 提交成功先串行 rebalance 再放行注册屏障；过期候选先销毁再按代次核对是否恢复旧副屏租约。
    pub(super) async fn submit_candidate(
        &self,
        submission: CandidateSubmission,
    ) -> CandidateCommitOutcome {
        let CandidateSubmission {
            display_id,
            expected_runner_generation,
            expected_config_generation,
            task_id,
            mut replacement,
            new_cancel,
            reg_tx,
            runtime,
            recovery_rx,
            suspended_old_lease,
        } = submission;
        let new_generation = replacement.as_ref().map_or(0, |entry| entry.generation);
        let cursor_snapshot = replacement
            .as_ref()
            .map(|entry| runner_cursor_snapshot(&entry.runner));
        let (outcome, old, rebuild_jobs) = {
            let rebalance_guard = self
                .rebalance_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut old = None;
            let outcome = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                match guard.get_mut(&display_id) {
                    None => CandidateCommitOutcome::SupersededOrRemoved,
                    Some(existing) if existing.generation != expected_runner_generation => {
                        CandidateCommitOutcome::SupersededOrRemoved
                    }
                    Some(existing)
                        if existing.config_generation != expected_config_generation
                            || existing.active_rebuild_owner != Some(task_id) =>
                    {
                        if existing.active_rebuild_owner == Some(task_id) {
                            existing.active_rebuild_owner = None;
                            existing.rebuild_retry_in_flight = false;
                        }
                        CandidateCommitOutcome::StaleConfigOnly
                    }
                    Some(_) => {
                        if let Some(snapshot) = cursor_snapshot.clone()
                            && !self.attach_subordinate_runner(display_id, new_generation, snapshot)
                        {
                            CandidateCommitOutcome::SupersededOrRemoved
                        } else if let Some(next_entry) = replacement.take() {
                            old = guard.insert(display_id, next_entry);
                            CandidateCommitOutcome::Committed
                        } else {
                            CandidateCommitOutcome::SupersededOrRemoved
                        }
                    }
                }
            };
            let mut rebuild_jobs: Vec<SubordinateRebuildJob> = Vec::new();
            if outcome == CandidateCommitOutcome::Committed {
                rebuild_jobs = self.rebalance_inner_locked(
                    Some(runtime.peer.as_ref()),
                    None,
                    &rebalance_guard,
                );
                // 预算发布与 bridge 放行处于同一写锁临界区，避免中间插进另一份旧快照。
                let _ = reg_tx.send(true);
            }
            (outcome, old, rebuild_jobs)
        };
        for job in rebuild_jobs {
            self.spawn_rebuild_retry(job);
        }
        if outcome == CandidateCommitOutcome::Committed {
            if cursor_snapshot.is_some() {
                let pump = self.spawn_subordinate_cursor_pump(display_id, new_cancel.clone());
                if let Some(pump) = pump
                    && let Some(entry) = self
                        .inner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(&display_id)
                {
                    entry.tasks.push(pump);
                }
            }
            self.spawn_subordinate_recovery_watcher(
                display_id,
                new_generation,
                new_cancel,
                runtime,
                recovery_rx,
            );
            if let Some(old) = old {
                stop_entry(old, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
            }
        } else {
            new_cancel.cancel();
            let _ = reg_tx.send(false);
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            if let Some(mut new_entry) = replacement {
                let _ =
                    tokio::task::spawn_blocking(move || new_entry.runner.shutdown(deadline)).await;
            }
            self.resume_subordinate_lease_if_current(
                display_id,
                expected_runner_generation,
                suspended_old_lease,
            )
            .await;
        }
        outcome
    }

    /// 执行一次 Codec/HW 重建，并在提交锁内同时核对 runner 与用户配置代次。
    /// 成功复用标准注册屏障并先 rebalance 后放行 bridge；过期候选只销毁，不写任何新状态。
    pub(super) async fn rebuild_and_replace(
        &self,
        job: SubordinateRebuildJob,
    ) -> Result<CandidateCommitOutcome, AppError> {
        let SubordinateRebuildJob {
            display_id,
            previous_generation,
            expected_config_generation,
            task_id,
            pending: target,
            runtime: rebuild_runtime,
            peer,
            entry_cancel,
        } = job;
        let SubordinateRebuildRuntime {
            deps,
            session_cancel,
            ..
        } = rebuild_runtime;
        let runtime = SubordinateRecoveryRuntime {
            deps,
            peer,
            session_cancel,
        };
        if entry_cancel.is_cancelled() || runtime.session_cancel.is_cancelled() {
            self.clear_rebuild_owner(display_id, task_id);
            return Ok(CandidateCommitOutcome::SupersededOrRemoved);
        }
        let mut effective_deps = runtime.deps.clone();
        effective_deps.prefer_hardware_encoder = target.prefer_hw;
        effective_deps.prefer_vram_zero_copy =
            effective_deps.prefer_vram_zero_copy && target.prefer_hw;
        let request = EncoderSelectionRequest::new(
            target.codec,
            target.enc_cfg.clone(),
            target.prefer_hw,
            target.peer_caps.supported_codecs.clone(),
            resolve_h264_profile_hint(&target.peer_caps),
        );
        let media_config =
            self.subordinate_media_config(display_id, target.enc_cfg.target_fps, &runtime.peer);
        #[cfg(target_os = "macos")]
        let media_config = media_config.with_mac_capture_capabilities(
            &runtime.deps.orchestrator.host_capabilities(),
            &target.peer_caps,
        );
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let (started, suspended_old_lease) = match self
            .prepare_suspend_and_spawn_subordinate(SubordinateHandoffRequest {
                display_id,
                expected_runner_generation: previous_generation,
                expected_config_generation,
                task_id,
                deps: &effective_deps,
                request,
                media_config,
                pool,
            })
            .await
        {
            Ok(started) => started,
            Err(err) => {
                self.fail_rebuild_owner(
                    display_id,
                    task_id,
                    expected_config_generation,
                    target.clone(),
                );
                return Err(err);
            }
        };
        if entry_cancel.is_cancelled() || runtime.session_cancel.is_cancelled() {
            let mut runner = started.runner;
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || runner.shutdown(deadline)).await;
            self.resume_subordinate_lease_if_current(
                display_id,
                previous_generation,
                suspended_old_lease,
            )
            .await;
            self.clear_rebuild_owner(display_id, task_id);
            return Ok(CandidateCommitOutcome::SupersededOrRemoved);
        }

        started.runner.set_budget_paused(true);
        let new_generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let new_cancel = runtime.session_cancel.child_token();
        let new_recovery_rx = started.runner.encoder_recovery_receiver();
        let new_effective = started.effective;
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge_task = self.spawn_entry_bridge(
            display_id,
            new_generation,
            &started.runner,
            Arc::clone(&runtime.peer),
            new_cancel.clone(),
            reg_rx,
        );
        let replacement = Some(SubordinateEntry {
            runner: started.runner,
            requested_codec: target.codec,
            requested_chroma: target.enc_cfg.chroma,
            requested_color_depth: target.enc_cfg.color_depth,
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
        Ok(self
            .submit_candidate(CandidateSubmission {
                display_id,
                expected_runner_generation: previous_generation,
                expected_config_generation,
                task_id,
                replacement,
                new_cancel,
                reg_tx,
                runtime,
                recovery_rx: new_recovery_rx,
                suspended_old_lease,
            })
            .await)
    }
}
