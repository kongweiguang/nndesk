//! 从属副屏订阅、全量同步、拓扑裁剪、退订与停机回收。
//!
//! @author kongweiguang

use super::*;

impl SubordinateDisplayMap {
    pub(crate) async fn subscribe_display(
        &self,
        deps: &SessionPumpDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        self.subscribe_display_with_ops(ops_from_session_deps(deps), peer, session_cancel, req)
            .await
    }

    /// 供桌面内嵌宿主与无头服务宿主复用的统一副屏订阅入口。
    pub async fn subscribe_display_with_ops(
        &self,
        ops: Arc<dyn SubordinateHostOps>,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        let SubscribeDisplayRequest {
            display_id,
            codec,
            base_cfg,
            peer_caps,
            displays,
            prefer_hw,
        } = req;
        self.bind_rebuild_runtime(&ops, peer, session_cancel);
        if self.request_idr_for(display_id) {
            return Ok(());
        }
        // 直接调用订阅入口同样受事务保护，媒体启动失败或取消时回滚未挂载临时绑定。
        let mut cursor_registration = self.provisional_cursor_guard(display_id);

        let (disp_w, disp_h) = displays
            .iter()
            .find(|d| d.id == display_id)
            .map_or((base_cfg.width, base_cfg.height), |d| (d.width, d.height));
        let mut enc_cfg = base_cfg.clone();
        enc_cfg.width = disp_w.min(peer_caps.max_width).max(64);
        enc_cfg.height = disp_h.min(peer_caps.max_height).max(64);
        let streams = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 2;
        self.budget.apply_share(&mut enc_cfg, streams);

        let effective_prefer_hw = ops.resolve_effective_prefer_hw(prefer_hw);
        let media_config = self.subordinate_media_config(display_id, enc_cfg.target_fps, peer);
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        // 异步构建前先保留唯一代次，任何后续订阅/退订都能以代次拒绝过期发布者。
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let started = ops
            .start_with_meta(
                effective_prefer_hw,
                codec,
                enc_cfg.clone(),
                peer_caps.clone(),
                media_config,
                pool,
            )
            .await?;
        if session_cancel.is_cancelled() {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let mut runner = started.runner;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            })
            .await;
            return Err(AppError::Cancelled("会话已断开，取消副屏订阅".to_owned()));
        }
        let effective_codec = started.effective.codec;
        let effective = started.effective;
        let effective_cfg = started.encoder_config;
        let runner = started.runner;
        let cursor_snapshot = runner_cursor_snapshot(&runner);
        runner.request_idr();
        let recovery_rx = runner.encoder_recovery_receiver();
        let sub_cancel = session_cancel.child_token();
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge_task = self.spawn_entry_bridge(
            display_id,
            generation,
            &runner,
            Arc::clone(peer),
            sub_cancel.clone(),
            reg_rx,
        );

        let entry = SubordinateEntry {
            runner,
            requested_codec: codec,
            requested_chroma: base_cfg.chroma,
            requested_color_depth: base_cfg.color_depth,
            codec: effective_codec,
            effective,
            prefer_hw: effective_prefer_hw,
            enc_cfg: effective_cfg,
            pending_sync: None,
            generation,
            config_generation: 1,
            active_rebuild_owner: None,
            rebuild_retry_in_flight: false,
            next_rebuild_retry_at: None,
            rebuild_retry_attempts: 0,
            peer_caps: peer_caps.clone(),
            displays: displays.to_vec(),
            cancel: sub_cancel.clone(),
            tasks: vec![bridge_task],
        };
        let duplicate = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if sub_cancel.is_cancelled() {
                Some(entry)
            } else if let Some(existing) = guard.get(&display_id) {
                existing.runner.request_idr();
                Some(entry)
            } else if self.attach_subordinate_runner(display_id, generation, cursor_snapshot) {
                guard.insert(display_id, entry);
                None
            } else {
                Some(entry)
            }
        };
        let committed = duplicate.is_none();
        self.rebalance();
        let _ = reg_tx.send(committed);
        if committed {
            let pump = self.spawn_subordinate_cursor_pump(display_id, sub_cancel.clone());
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
        if let Some(dup) = duplicate {
            stop_entry(dup, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
        } else {
            self.spawn_subordinate_recovery_watcher(
                display_id,
                generation,
                sub_cancel,
                SubordinateRecoveryRuntime {
                    ops: Arc::clone(&ops),
                    peer: Arc::clone(peer),
                    session_cancel: session_cancel.clone(),
                },
                recovery_rx,
            );
        }
        cursor_registration.commit();
        Ok(())
    }

    /// 主会话执行 `UpdateProfile` 或 `SetHardwareCodec` 时同步热更新或重建全部活跃从属副屏运行器。
    /// 原地重配与重建统一使用权威 plan 的 secondary 码率/帧率；暂停流使用 64 kbps 仅作为静默待命配置。
    /// 所有副屏都同步 Codec/HW/色彩/分辨率，暂停重建先置 paused，最终仍由权威 rebalance 决定活跃集合。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &SessionPumpDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        self.sync_all_runners_with_ops(ops_from_session_deps(deps), peer, session_cancel, req)
            .await
    }

    /// 供桌面内嵌宿主与无头服务宿主复用的统一副屏全量同步入口。
    pub async fn sync_all_runners_with_ops(
        &self,
        ops: Arc<dyn SubordinateHostOps>,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        self.bind_rebuild_runtime(&ops, peer, session_cancel);
        let mut display_ids: Vec<u16> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        display_ids.sort_unstable();
        let plan = nndesk_proto::domain::stream::plan_display_budgets(
            req.base_cfg.bitrate_kbps,
            display_ids.len() + 1,
            req.base_cfg.target_fps,
        );
        // 整批副屏共用同一次宿主实时准入快照，避免多屏同步途中发生主副屏硬编分叉。
        let sync_prefer_hw = ops.resolve_effective_prefer_hw(req.prefer_hw);
        for (index, display_id) in display_ids.into_iter().enumerate() {
            let active_secondary = index < plan.active_secondary_count;
            // 显式用户请求是唯一目标来源；旧 pending 只允许后台重试，不得覆写本次 req。
            let sync_codec = req.codec;
            let sync_peer_caps = req.peer_caps.clone();
            let sync_displays = req.displays.to_vec();
            let mut next_cfg = req.base_cfg.clone();
            let (disp_w, disp_h) = sync_displays
                .iter()
                .find(|display| display.id == display_id)
                .map_or((next_cfg.width, next_cfg.height), |display| {
                    (display.width, display.height)
                });
            next_cfg.bitrate_kbps = secondary_sync_bitrate(active_secondary, &plan);
            next_cfg.target_fps = plan.secondary_fps;
            next_cfg.width = disp_w.min(sync_peer_caps.max_width).max(64);
            next_cfg.height = disp_h.min(sync_peer_caps.max_height).max(64);

            let (reconfigured_in_place, previous_generation, expected_config_generation, task_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = guard.get_mut(&display_id) {
                    let generation = entry.generation;
                    entry.config_generation += 1;
                    let expected_config_generation = entry.config_generation;
                    entry.pending_sync = None;
                    reset_rebuild_retry(entry);
                    if entry.requested_codec == sync_codec && entry.prefer_hw == sync_prefer_hw {
                        tracing::trace!(
                            display_id,
                            effective_codec = ?entry.codec,
                            "副屏预算同步保留当前生效编码"
                        );
                        let mut inplace = next_cfg.clone();
                        let explicit_color_change = entry.requested_chroma != next_cfg.chroma
                            || entry.requested_color_depth != next_cfg.color_depth;
                        if !explicit_color_change {
                            // 例行预算同步保留本屏实际已降级的色彩，不把不可用格式重新算回请求值。
                            inplace.chroma = entry.enc_cfg.chroma;
                            inplace.color_depth = entry.enc_cfg.color_depth;
                        }
                        let format_changed = entry.enc_cfg.chroma != inplace.chroma
                            || entry.enc_cfg.color_depth != inplace.color_depth;
                        let already_satisfied = entry.enc_cfg == inplace
                            && entry.requested_chroma == inplace.chroma
                            && entry.requested_color_depth == inplace.color_depth;
                        if already_satisfied {
                            entry.peer_caps = sync_peer_caps.clone();
                            entry.displays = sync_displays.clone();
                        } else {
                            if !active_secondary {
                                entry.runner.set_budget_paused(true);
                            }
                            match entry.runner.reconfigure(inplace.clone()) {
                                Ok(()) => {
                                    if explicit_color_change {
                                        entry.requested_chroma = inplace.chroma;
                                        entry.requested_color_depth = inplace.color_depth;
                                        entry.effective.chroma = inplace.chroma;
                                        entry.effective.color_depth = inplace.color_depth;
                                    }
                                    entry.peer_caps = sync_peer_caps.clone();
                                    entry.displays = sync_displays.clone();
                                    entry.enc_cfg = inplace;
                                    entry.pending_sync = None;
                                    reset_rebuild_retry(entry);
                                    if format_changed && active_secondary {
                                        entry.runner.request_idr();
                                    }
                                }
                                Err(err) => {
                                    entry.pending_sync = Some(PendingSubordinateSync::new(
                                        sync_codec,
                                        sync_prefer_hw,
                                        inplace.clone(),
                                        sync_peer_caps.clone(),
                                        sync_displays.clone(),
                                    ));
                                    entry.rebuild_retry_attempts = 1;
                                    entry.next_rebuild_retry_at =
                                        Some(Instant::now() + rebuild_retry_backoff(1));
                                    tracing::warn!(%err, display_id, "副屏重配失败，完整目标已保存待恢复重试");
                                }
                            }
                        }
                        (
                            true,
                            Some(generation),
                            Some(expected_config_generation),
                            None,
                        )
                    } else {
                        let desired = PendingSubordinateSync::new(
                            sync_codec,
                            sync_prefer_hw,
                            next_cfg.clone(),
                            sync_peer_caps.clone(),
                            sync_displays.clone(),
                        )
                        .with_requires_rebuild(true);
                        entry.pending_sync = Some(desired);
                        let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
                        entry.active_rebuild_owner = Some(task_id);
                        entry.rebuild_retry_in_flight = true;
                        entry.runner.set_budget_paused(true);
                        (
                            false,
                            Some(generation),
                            Some(expected_config_generation),
                            Some(task_id),
                        )
                    }
                } else {
                    (true, None, None, None)
                }
            };
            if reconfigured_in_place {
                continue;
            }
            let Some(previous_generation) = previous_generation else {
                continue;
            };
            let Some(expected_config_generation) = expected_config_generation else {
                continue;
            };
            let Some(task_id) = task_id else {
                continue;
            };
            // 显式编码/软硬偏好变更时先构建替代运行器，失败则完整保留原健康副屏，
            // 不再先退订破坏既有画面；成功后再原子切换并回收旧实例。
            let request = EncoderSelectionRequest::new(
                sync_codec,
                next_cfg.clone(),
                sync_prefer_hw,
                sync_peer_caps.supported_codecs.clone(),
                resolve_h264_profile_hint(&sync_peer_caps),
            );
            let media_config = self.subordinate_media_config(display_id, next_cfg.target_fps, peer);
            #[cfg(target_os = "macos")]
            let media_config = media_config
                .with_mac_capture_capabilities(&ops.host_capabilities(), &sync_peer_caps);
            let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
            match self
                .prepare_suspend_and_spawn_subordinate(SubordinateHandoffRequest {
                    display_id,
                    expected_runner_generation: previous_generation,
                    expected_config_generation,
                    task_id,
                    ops: ops.as_ref(),
                    effective_prefer_hw: sync_prefer_hw,
                    request,
                    media_config,
                    pool,
                })
                .await
            {
                Ok((started, suspended_old_lease)) => {
                    started.runner.set_budget_paused(true);
                    let new_generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
                    let new_cancel = session_cancel.child_token();
                    let new_rx = started.runner.encoder_recovery_receiver();
                    let new_effective = started.effective;
                    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
                    let bridge_task = self.spawn_entry_bridge(
                        display_id,
                        new_generation,
                        &started.runner,
                        Arc::clone(peer),
                        new_cancel.clone(),
                        reg_rx,
                    );
                    let replacement = Some(SubordinateEntry {
                        runner: started.runner,
                        requested_codec: sync_codec,
                        requested_chroma: next_cfg.chroma,
                        requested_color_depth: next_cfg.color_depth,
                        codec: new_effective.codec,
                        effective: new_effective,
                        prefer_hw: sync_prefer_hw,
                        enc_cfg: started.encoder_config,
                        pending_sync: None,
                        generation: new_generation,
                        config_generation: expected_config_generation,
                        active_rebuild_owner: None,
                        rebuild_retry_in_flight: false,
                        next_rebuild_retry_at: None,
                        rebuild_retry_attempts: 0,
                        peer_caps: sync_peer_caps.clone(),
                        displays: sync_displays.clone(),
                        cancel: new_cancel.clone(),
                        tasks: vec![bridge_task],
                    });
                    self.submit_candidate(CandidateSubmission {
                        display_id,
                        expected_runner_generation: previous_generation,
                        expected_config_generation,
                        task_id,
                        replacement,
                        new_cancel,
                        reg_tx,
                        runtime: SubordinateRecoveryRuntime {
                            ops: Arc::clone(&ops),
                            peer: Arc::clone(peer),
                            session_cancel: session_cancel.clone(),
                        },
                        recovery_rx: new_rx,
                        suspended_old_lease,
                    })
                    .await;
                }
                Err(err) => {
                    self.fail_rebuild_owner(
                        display_id,
                        task_id,
                        expected_config_generation,
                        PendingSubordinateSync::new(
                            sync_codec,
                            sync_prefer_hw,
                            next_cfg.clone(),
                            sync_peer_caps.clone(),
                            sync_displays.clone(),
                        )
                        .with_requires_rebuild(true),
                    );
                    tracing::warn!(%err, display_id, "副屏重建失败，完整目标已保存并保留原运行中编码器");
                }
            }
        }
        self.rebalance();
    }
}
