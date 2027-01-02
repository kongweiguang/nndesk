//! 无头被控端 250ms 静止感知 ABR 循环与运行期拓扑漂移同步（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_media::{CaptureFactory, capture::is_display_resolution_drifted};
use nndesk_net::{AbrAdjustmentReason, CongestionLevel, RelayCapPolicy};
use nndesk_proto::TransportPathKind;
use nndesk_session_core::{ControlMessage, SessionTopologySyncState};
use tokio::task::JoinHandle;
use tracing::debug;

use super::{
    abr_types::{
        AbrTaskArgs, DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, descriptors_to_display_infos,
        display_switch_action, effective_primary_display_id, settle_display_switch,
        sync_runner_switch_state,
    },
    recovery_reconcile::{
        PendingRecoveryNegotiation, RuntimeDisplayRecoveryReconcileArgs,
        run_locked_runtime_display_recovery_reconcile,
    },
    switch_confirm::{
        AbrSwitchConfirmArgs, apply_abr_exhausted_settlement,
        run_locked_abr_display_switch_confirm, run_locked_abr_display_switch_confirmed,
        run_locked_abr_display_switch_exhausted,
    },
};

/// 复用 250ms ABR 循环重试拓扑探测，保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复。
///
/// 设计约束：启动、切屏及每次码率决策落地后，均通过 `rebalance_with_peer` 将编码端
/// 本轮权威分配快照同步到传输层，不再另用旧主屏约定独立调整发送槽位。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(in crate::session_pumps) fn spawn_abr_task(args: AbrTaskArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrTaskArgs {
            peer,
            webrtc_slot,
            streams,
            media_runner,
            abr,
            relay_cap_policy_provider,
            active_enc_cfg,
            runner_op_lock,
            drift_sync,
            cancel,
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
        let mut last_active_display = drift_sync
            .orchestrator
            .active_display_id(drift_sync.session_id);
        streams.bind_peer(&peer);
        let initial_primary_id = effective_primary_display_id(&media_runner, || {
            drift_sync
                .orchestrator
                .active_display_id(drift_sync.session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        let mut pending_recovery_negotiation: Option<PendingRecoveryNegotiation> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 先对账按设备名透明恢复产生的合法重编号事件，避免后续 ABR 同步环误将其当作漂移切回旧数字 ID。
                    let _ = run_locked_runtime_display_recovery_reconcile(
                        RuntimeDisplayRecoveryReconcileArgs {
                            runner_op_lock: &runner_op_lock,
                            orchestrator: &drift_sync.orchestrator,
                            session_id: drift_sync.session_id,
                            media_runner: &media_runner,
                            streams: &streams,
                            webrtc_slot: &webrtc_slot,
                            peer: &peer,
                            sync_state: &mut sync_state,
                            injector: &drift_sync.injector,
                            allow_live_enumerate: drift_sync.allow_live_enumerate,
                            cancel: &cancel,
                            pending_recovery_negotiation: &mut pending_recovery_negotiation,
                        },
                        &mut last_active_display,
                        &mut pending_display_switch,
                        &mut display_switch_retries,
                    )
                    .await;
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = drift_sync
                        .orchestrator
                        .active_display_id(drift_sync.session_id);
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
                        let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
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
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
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
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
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
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
                            },
                            target_display,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    let resync_requested = drift_sync
                        .injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) =
                        drift_sync.orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if drift_sync.allow_live_enumerate
                        && sync_state.should_probe_drift(
                            now,
                            Duration::from_secs(1),
                            resync_requested,
                            drifted.is_some(),
                        )
                    {
                        sync_state.mark_probed(now);
                        let refreshed = if let Some(enumerate) =
                            drift_sync.orchestrator.display_enumerator()
                        {
                            tokio::task::spawn_blocking(move || enumerate())
                                .await
                                .unwrap_or_default()
                        } else {
                            tokio::task::spawn_blocking(|| {
                                CaptureFactory::enumerate_displays().unwrap_or_default()
                            })
                            .await
                            .unwrap_or_default()
                        };
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &drift_sync.orchestrator,
                                drift_sync.session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some(pending) =
                        sync_state.pending_delivery(&drift_sync.orchestrator, drift_sync.session_id)
                    {
                        let cur_gen = pending.generation;
                        let descriptors = pending.displays;
                        if pending.sync_injector {
                            let mut applied_injector = false;
                            {
                                let mut injector = drift_sync.injector.lock().unwrap_or_else(|p| p.into_inner());
                                if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) {
                                    let infos = descriptors_to_display_infos(&descriptors);
                                    if pending.reset_injector_topology {
                                        injector.reset_display_topology(infos);
                                    } else {
                                        injector.update_displays(infos);
                                    }
                                    applied_injector = true;
                                }
                            }
                            if applied_injector
                                && !cancel.is_cancelled()
                                && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen)
                            {
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) && webrtc_slot
                            .send_control_prefer_p2p(
                                &peer,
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
                        streams.rebalance_with_peer(effective_primary_id, &peer);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer, is_keepalive);
                    let relay_cap_policy = relay_cap_policy_provider();
                    let (decision, effective_cap_kbps, smoothed_jitter_ms) = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.set_relay_cap_policy(relay_cap_policy);
                        peer.set_video_relay_cap_policy(relay_cap_policy);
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
                            session_id = %drift_sync.session_id,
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
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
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
                    streams.rebalance_with_peer(effective_primary_id, &peer);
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
