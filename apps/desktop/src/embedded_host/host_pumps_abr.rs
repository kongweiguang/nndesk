//! 桌面内嵌被控端 250ms 静止感知 ABR 自适应码率调节循环（拆离自 `host_pumps_aux.rs`）。
//!
//! @author kongweiguang

use super::*;

/// 桌面内嵌被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(crate) struct AbrLoopArgs {
    pub peer_abr: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: crate::host_pumps::subordinate::SubordinateDisplayMap,
    pub runner_abr: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub cfg_abr: Arc<Mutex<EncoderConfig>>,
    pub runner_op_lock: Arc<tokio::sync::Mutex<()>>,
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub cancel_abr: CancellationToken,
}

/// 250ms 静止感知 ABR 调节循环与运行期采集分辨率漂移自愈同步：
/// 保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复，拓扑消息发送失败独立重试。
///
/// 设计约束：启动、切屏及每拍重配都直接读取真实主屏，并把 `StreamBudget` 返回的
/// 同一份权威分配快照同步到传输层，避免编码端与发送端分别推算暂停集合。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(crate) fn spawn_abr_loop_task(args: AbrLoopArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrLoopArgs {
            peer_abr,
            webrtc_slot,
            streams,
            runner_abr,
            abr,
            relay_cap_policy_provider,
            cfg_abr,
            runner_op_lock,
            session_id,
            orchestrator,
            injector,
            cancel_abr,
        } = args;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut last_abr_log_key: Option<(
            RelayCapPolicy,
            TransportPathKind,
            AbrAdjustmentReason,
            CongestionLevel,
        )> = None;
        let mut last_abr_log_at: Option<Instant> = None;
        let mut sync_state = SessionTopologySyncState::for_startup();
        let mut last_active_display = orchestrator.active_display_id(session_id);
        streams.bind_peer(&peer_abr);
        let initial_primary_id = effective_primary_display_id(&runner_abr, || {
            orchestrator.active_display_id(session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer_abr);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        let mut pending_recovery_negotiation: Option<PendingRecoveryNegotiation> = None;
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 先对账按设备名透明恢复产生的合法重编号事件，避免后续 ABR 同步环误将其当作漂移切回旧数字 ID。
                    let _ = run_locked_runtime_display_recovery_reconcile(
                        RuntimeDisplayRecoveryReconcileArgs {
                            runner_op_lock: &runner_op_lock,
                            orchestrator: &orchestrator,
                            session_id,
                            media_runner: &runner_abr,
                            streams: &streams,
                            webrtc_slot: &webrtc_slot,
                            peer: &peer_abr,
                            sync_state: &mut sync_state,
                            injector: &injector,
                            allow_live_enumerate: true,
                            cancel: &cancel_abr,
                            pending_recovery_negotiation: &mut pending_recovery_negotiation,
                        },
                        &mut last_active_display,
                        &mut pending_display_switch,
                        &mut display_switch_retries,
                    )
                    .await;
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = orchestrator.active_display_id(session_id);
                    if current_active != last_active_display {
                        last_active_display = current_active;
                        if pending_display_switch != current_active {
                            pending_display_switch = current_active;
                        }
                    }
                    let mut switch_to_confirm = None;
                    let mut confirmed_display_to_publish = None;
                    let mut rollback_target = None;
                    let mut observed_recovery_generation = 0u64;
                    let (is_deferred_recovery, captured_dims, effective_primary_id) = {
                        let runner_guard = runner_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let (current_runner, has_pending_runtime_recovery) =
                            runner_guard.as_ref().map_or((None, false), |runner| {
                                let (event, recovery_gen, live_active_display_id) =
                                    runner.snapshot_runtime_display_recovery();
                                observed_recovery_generation = recovery_gen;
                                (
                                    Some((runner.instance_id(), live_active_display_id)),
                                    event.is_some(),
                                )
                            });
                        if !has_pending_runtime_recovery {
                            sync_runner_switch_state(
                                &mut last_runner_instance_id,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                                current_runner,
                                current_active,
                            );
                            let cursor_route_diverged = current_active.is_some_and(|target| {
                                streams.primary_cursor_route_needs_recovery(target)
                            });
                            if cursor_route_diverged
                                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                && pending_display_switch.is_none()
                                && let Some(target) = current_active
                            {
                                pending_display_switch = Some(target);
                            }
                            if let Some(target_display) = pending_display_switch
                                && let (Some((runner_instance_id, live_active_display_id)), Some(runner)) =
                                    (current_runner, runner_guard.as_ref())
                            {
                                let action = if cursor_route_diverged
                                    && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                {
                                    // 真实采集已到目标但光标仍绑定旧屏时必须重新确认并建立新待办，
                                    // 不能按 display_switch_action 的 Confirmed 分支只请求 IDR 后清待办。
                                    DisplaySwitchAction::Send
                                } else {
                                    display_switch_action(
                                        live_active_display_id,
                                        target_display,
                                        display_switch_retries,
                                    )
                                };
                                match action {
                                    DisplaySwitchAction::Confirmed => {
                                        runner.request_idr();
                                        confirmed_display_to_publish =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Exhausted => {
                                        rollback_target =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Send => {
                                        switch_to_confirm = Some(target_display);
                                    }
                                }
                                settle_display_switch(
                                    action,
                                    &mut pending_display_switch,
                                    &mut display_switch_retries,
                                );
                            }
                        }
                        if request_primary_idr_next_tick {
                            if let Some(runner) = runner_guard.as_ref() {
                                runner.request_idr();
                            }
                            request_primary_idr_next_tick = false;
                        }
                        let effective_primary_id = current_runner.map_or_else(
                            || current_active.unwrap_or(0),
                            |(_, live_active_display_id)| live_active_display_id,
                        );
                        let (is_deferred_recovery, captured_dims) = runner_guard
                            .as_ref()
                            .map_or((false, None), |runner| {
                                (
                                    runner.is_in_deferred_recovery(),
                                    runner.captured_display_dimensions(),
                                )
                            });
                        (is_deferred_recovery, captured_dims, effective_primary_id)
                    };
                    if let Some((confirmed_display, observed_runner_instance_id)) =
                        confirmed_display_to_publish
                    {
                        let _ = run_locked_abr_display_switch_confirmed(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            confirmed_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    if let Some((target_display, observed_runner_instance_id)) = rollback_target {
                        let settlement = run_locked_abr_display_switch_exhausted(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            target_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                        apply_abr_exhausted_settlement(
                            settlement,
                            target_display,
                            &mut pending_display_switch,
                        );
                    }
                    if let Some(target_display) = switch_to_confirm {
                        run_locked_abr_display_switch_confirm(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            target_display,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    let resync_requested = injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) = orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if sync_state.should_probe_drift(
                        now,
                        Duration::from_secs(1),
                        resync_requested,
                        drifted.is_some(),
                    ) {
                        sync_state.mark_probed(now);
                        // 与显示控制共用注入的枚举依赖，避免验收场景下的漂移探测把模拟拓扑覆写回真实桌面。
                        let injected = orchestrator.display_enumerator();
                        let refreshed = tokio::task::spawn_blocking(move || match injected {
                            Some(enumerate) => enumerate(),
                            None => CaptureFactory::enumerate_displays().unwrap_or_default(),
                        })
                        .await
                        .unwrap_or_default();
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel_abr.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &orchestrator,
                                session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some(pending) = sync_state.pending_delivery(&orchestrator, session_id) {
                        let cur_gen = pending.generation;
                        let descriptors = pending.displays;
                        if pending.sync_injector {
                            let mut applied_injector = false;
                            {
                                let mut guard = injector.lock().unwrap_or_else(|p| p.into_inner());
                                if !cancel_abr.is_cancelled()
                                    && orchestrator.session_has_topology(session_id, cur_gen)
                                {
                                    let infos = descriptors_to_display_infos(&descriptors);
                                    if pending.reset_injector_topology {
                                        guard.reset_display_topology(infos);
                                    } else {
                                        guard.update_displays(infos);
                                    }
                                    applied_injector = true;
                                }
                            }
                            if applied_injector
                                && !cancel_abr.is_cancelled()
                                && orchestrator.session_has_topology(session_id, cur_gen)
                            {
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel_abr.is_cancelled()
                            && orchestrator.session_has_topology(session_id, cur_gen)
                            && webrtc_slot
                                .send_control_prefer_p2p(
                                    &peer_abr,
                                    &ControlMessage::DisplayTopology(descriptors),
                                )
                                .await
                                .is_ok()
                        {
                            sync_state.mark_delivered(cur_gen);
                        }
                    }
                    if is_deferred_recovery {
                        // 锁屏/息屏延迟恢复期没有真实采集帧，暂停 ABR 采样避免把过渡态零吞吐误判为拥塞降码率。
                        streams.rebalance_with_peer(effective_primary_id, &peer_abr);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer_abr, is_keepalive);
                    let relay_cap_policy = relay_cap_policy_provider();
                    let (decision, effective_cap_kbps, smoothed_jitter_ms) = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.set_relay_cap_policy(relay_cap_policy);
                        peer_abr.set_video_relay_cap_policy(relay_cap_policy);
                        let decision = guard.observe_with_activity(&sample, activity);
                        let effective_rtt_u32 = activity
                            .rtt_ms_f32
                            .map(|ms| {
                                if ms <= 0.0 {
                                    0
                                } else {
                                    ms.ceil().max(1.0) as u32
                                }
                            })
                            .unwrap_or(sample.stats.rtt_ms);
                        let cap_kbps = guard
                            .effective_bitrate_cap_for(sample.stats.path_kind, effective_rtt_u32);
                        (decision, cap_kbps, guard.smoothed_jitter_ms())
                    };
                    let log_key = (
                        relay_cap_policy,
                        sample.stats.path_kind,
                        decision.reason,
                        decision.congestion_level,
                    );
                    let is_relay_like = matches!(
                        sample.stats.path_kind,
                        TransportPathKind::Relay | TransportPathKind::Connecting
                    );
                    let should_log = last_abr_log_key != Some(log_key)
                        || (is_relay_like
                            && last_abr_log_at
                                .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(2)));
                    if should_log {
                        last_abr_log_key = Some(log_key);
                        last_abr_log_at = Some(Instant::now());
                        debug!(
                            session_id = %session_id,
                            path = ?sample.stats.path_kind,
                            relay_cap_policy = ?relay_cap_policy,
                            effective_cap_kbps,
                            target_kbps = decision.recommended_bitrate_kbps,
                            fps = decision.recommended_fps,
                            reason = ?decision.reason,
                            congestion = ?decision.congestion_level,
                            smoothed_jitter_ms,
                            dropped_frames = sample.dropped_video_frames,
                            stream_resets = activity.delta_stream_resets,
                            "ABR 调度遥测"
                        );
                    }
                    {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        // 低码率下限由 250 降至 64 kbps，小幅上调持续累积直到跨过阈值；降码率永远立即生效。
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(64, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps
                            || diff >= min_diff
                            || cfg.target_fps != decision.recommended_fps
                        {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                        }
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance_with_peer(effective_primary_id, &peer_abr);
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        request_primary_idr_next_tick = true;
                    }
                }
            }
        }
    })
}
