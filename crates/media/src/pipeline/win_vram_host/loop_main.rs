//! Windows VRAM 零拷贝被控端主循环与 CPU GDI 交接（拆离自 `win_vram_host.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use nndesk_session_core::{AppError, ports::media::ScreenCapturer};

use super::{
    VramHostLoopContext,
    fallback::{
        build_gdi_fallback_for_vram_error, build_vram_exact_gdi_with,
        resolve_vram_runtime_gdi_target, try_degrade_vram_capture_failure,
    },
    handoff::{VramHandoffCtx, handoff_vram_to_cpu_gdi},
    loop_state::{StillFrameCache, VramDrainOutcome, VramLoopState},
    publish_vram_gdi_handoff_display_state,
};
use crate::{
    capture::win_dxgi_gpu::GpuCaptureOutcome,
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        host_runner::{
            HostBudgetGate, LeaseWaitOutcome, MISSING_DISPLAY_TRANSITION_POLL,
            should_retry_missing_display_transition, sleep_for_frame_pacing,
            wait_while_lease_suspended,
        },
        still_keepalive::HostMediaCore,
        still_refinement::STILL_REFINEMENT_VRAM_COOLDOWN,
    },
};

/// Windows VRAM 零拷贝被控端主循环：串接 4 槽环形纹理采集、背压抑制、静帧保活与硬编输出。
/// 每轮命令只改变局部采集意图，共享实际 ID 仅在真实 `GpuCaptureOutcome::Frame` 分支更新。
pub(super) fn run_vram_host_loop(ctx: VramHostLoopContext) {
    let initial_device_name = ctx.capturer.active_display_device_name().map(str::to_owned);
    let core = HostMediaCore::new(
        ctx.config.target_fps,
        ctx.config.keepalive_interval,
        STILL_REFINEMENT_VRAM_COOLDOWN,
        ctx.cursor_mode.revision(),
        Instant::now(),
    );
    let mut state = VramLoopState {
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        active_display_id: Arc::clone(&ctx.active_display_id),
        active_display_device_name: initial_device_name,
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::clone(&ctx.cursor_mailbox),
        cursor_mode: Arc::clone(&ctx.cursor_mode),
        pending_display_switch: None,
        core,
        budget_gate: HostBudgetGate {
            paused: Arc::clone(&ctx.budget_paused),
            generation: Arc::clone(&ctx.budget_generation),
            min_active_seq: Arc::clone(&ctx.min_active_seq),
        },
        still_cache: None,
        still_refinement_enabled: Arc::clone(&ctx.config.still_refinement_enabled),
        still_refinement_link_probe: ctx.config.still_refinement_link_probe.clone(),
        consecutive_encode_errors: 0,
        encoder_recovery: ctx.encoder_recovery.clone(),
        hardware_reset_used: false,
        output_starved_since: None,
        accepted_without_output: 0,
        missing_display_retries: 0,
        missing_display_retry_since: None,
        missing_display_fallback_used: false,
        capture_lease_suspended: false,
        capture_suspended_after_rollback_failure: false,
    };
    let ctx = VramHandoffCtx {
        config: ctx.config,
        cmd_rx: ctx.cmd_rx,
        cursor_tx: ctx.cursor_tx,
        cursor_mailbox: ctx.cursor_mailbox,
        cursor_mode: ctx.cursor_mode,
        stop_flag: ctx.stop_flag,
        pending_idr: ctx.pending_idr,
        budget_paused: ctx.budget_paused,
        budget_generation: ctx.budget_generation,
        min_active_seq: ctx.min_active_seq,
        active_display_id: ctx.active_display_id,
        capture_backend_label: ctx.capture_backend_label,
        fatal_exit: ctx.fatal_exit,
        encoder_recovery: ctx.encoder_recovery,
    };
    // 新会话首帧必须为 IDR，确保即使首个外部 RequestIdr 丢失或首帧静止也立即出画。
    state.arm_idr_reencode();
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.rollback_expired_display_switch() {
            continue;
        }
        match state.drain_commands(&ctx.cmd_rx, &ctx.fatal_exit) {
            VramDrainOutcome::Continue => {}
            VramDrainOutcome::Stop => break,
            VramDrainOutcome::HandoffToCpuGdi(handoff) => {
                let initial_display_id = if handoff.pending_display_switch.is_some() {
                    handoff.previous_display_id
                } else {
                    handoff.target_display_id
                };
                handoff_vram_to_cpu_gdi(
                    ctx,
                    state,
                    handoff.gdi,
                    handoff.pool,
                    initial_display_id,
                    handoff.pending_display_switch,
                );
                return;
            }
        }
        if state.capture_lease_suspended {
            let outcome = {
                let VramLoopState {
                    capturer,
                    encoder,
                    core,
                    ..
                } = &mut state;
                wait_while_lease_suspended(
                    &ctx.cmd_rx,
                    &ctx.stop_flag,
                    &ctx.fatal_exit,
                    &ctx.pending_idr,
                    || capturer.resume_capture_lease(),
                    || {
                        encoder.request_keyframe();
                        core.arm_idr();
                    },
                )
            };
            match outcome {
                LeaseWaitOutcome::Resumed => {
                    state.capture_lease_suspended = false;
                    continue;
                }
                LeaseWaitOutcome::Stop | LeaseWaitOutcome::ResumeFailed => break,
            }
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            state.arm_idr_reencode();
        }
        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                state.clear_still_cache();
                state.arm_idr_reencode();
            }
            was_budget_paused = true;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_budget_paused {
            state.arm_idr_reencode();
        }
        was_budget_paused = false;
        if state.capture_suspended_after_rollback_failure {
            state.counters.record_capture_access_lost();
            sleep_for_frame_pacing(
                Instant::now(),
                Duration::from_millis(25),
                &ctx.stop_flag,
                &ctx.cmd_rx,
            );
            continue;
        }
        let tick_start = Instant::now();
        let backpressured = ctx.config.is_backpressured();
        let capture_result = state
            .capturer
            .capture_gpu_frame(ctx.config.capture_timeout_ms);
        if state.rollback_expired_display_switch() {
            continue;
        }
        match capture_result {
            Ok(GpuCaptureOutcome::Unchanged) => {
                state.missing_display_retries = 0;
                state.missing_display_retry_since = None;
                state.missing_display_fallback_used = false;
                state.counters.record_capture_healthy();
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                let pending_cursor = state.capturer.take_pending_cursor();
                let (width, height) = state.cursor_frame_dimensions();
                state.emit_cursor(pending_cursor, &ctx.cursor_tx, width, height);
                if state.handle_unchanged_tick(
                    &ctx.cursor_tx,
                    backpressured,
                    &ctx.cmd_rx,
                    &ctx.pending_idr,
                ) {
                    break;
                }
            }
            Ok(GpuCaptureOutcome::AccessLost) => {
                state.counters.record_capture_access_lost();
                state.core.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_cache();
                state.cursor_mailbox.reset();
                state.arm_idr_reencode();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(GpuCaptureOutcome::Frame(frame)) => {
                state.missing_display_retries = 0;
                state.missing_display_retry_since = None;
                state.missing_display_fallback_used = false;
                let had_pending_switch = state.pending_display_switch.is_some();
                let previous_display_id = ctx.active_display_id.load(Ordering::Acquire);
                if !state.complete_confirmed_display_switch(frame.display_id) {
                    continue;
                }
                let frame_epoch = state.core.cursor_capture_epoch;
                let current_device_name = state
                    .capturer
                    .active_display_device_name()
                    .map(str::to_owned);
                let _ = crate::pipeline::publish_frame_display_transition(
                    &state.counters,
                    ctx.active_display_id.as_ref(),
                    previous_display_id,
                    frame.display_id,
                    had_pending_switch,
                    state.active_display_device_name.as_deref(),
                    current_device_name.as_deref(),
                );
                state.active_display_device_name = current_device_name;
                state.counters.record_capture_healthy();
                state
                    .counters
                    .set_captured_dimensions(frame.display_id, frame.width, frame.height);
                if state.core.observe_dimensions(frame.width, frame.height) {
                    state.clear_still_cache();
                    state.arm_idr_reencode();
                }
                state.emit_cursor(
                    frame.cursor.clone(),
                    &ctx.cursor_tx,
                    frame.width,
                    frame.height,
                );
                if backpressured && !state.core.pending_idr_reencode && state.still_cache.is_some()
                {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                        cursor_capture_epoch: frame_epoch,
                    });
                    state.core.on_motion_frame(Instant::now());
                    sleep_for_frame_pacing(
                        tick_start,
                        state.core.frame_interval,
                        &ctx.stop_flag,
                        &ctx.cmd_rx,
                    );
                    continue;
                }
                let ts = state
                    .core
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                state.counters.in_keepalive.store(false, Ordering::Release);
                let (disconnected, device_changed, _bytes) = state.encode_and_dispatch(
                    &frame.texture,
                    frame.display_id,
                    ts,
                    false,
                    frame_epoch,
                );
                if device_changed {
                    state.clear_still_cache();
                } else {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                        cursor_capture_epoch: frame_epoch,
                    });
                    state.core.on_motion_frame(Instant::now());
                }
                if disconnected {
                    break;
                }
                sleep_for_frame_pacing(
                    tick_start,
                    state.core.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                state.clear_still_cache();
                if should_retry_missing_display_transition(
                    &err,
                    &mut state.missing_display_retries,
                    &mut state.missing_display_retry_since,
                    Instant::now(),
                ) {
                    match state.drain_commands(&ctx.cmd_rx, &ctx.fatal_exit) {
                        VramDrainOutcome::Continue => {}
                        VramDrainOutcome::Stop => break,
                        VramDrainOutcome::HandoffToCpuGdi(handoff) => {
                            let initial_display_id = if handoff.pending_display_switch.is_some() {
                                handoff.previous_display_id
                            } else {
                                handoff.target_display_id
                            };
                            handoff_vram_to_cpu_gdi(
                                ctx,
                                state,
                                handoff.gdi,
                                handoff.pool,
                                initial_display_id,
                                handoff.pending_display_switch,
                            );
                            return;
                        }
                    }
                    if state.capture_lease_suspended {
                        continue;
                    }
                    state.arm_idr_reencode();
                    sleep_for_frame_pacing(
                        Instant::now(),
                        MISSING_DISPLAY_TRANSITION_POLL,
                        &ctx.stop_flag,
                        &ctx.cmd_rx,
                    );
                    continue;
                }
                let published_display_id = ctx.active_display_id.load(Ordering::Acquire);
                let display_id = state.capturer.selected_display_info().id;
                if matches!(err, AppError::NotFound(_))
                    && !state.missing_display_fallback_used
                    && state.pending_display_switch.is_none()
                    && let Ok(displays) = state.capturer.displays()
                    && let Some(fallback) = displays
                        .iter()
                        .find(|d| d.is_primary)
                        .or_else(|| displays.first())
                    && state.capturer.select_display(fallback.id).is_ok()
                {
                    state.missing_display_retries = 0;
                    state.missing_display_retry_since = None;
                    state.missing_display_fallback_used = true;
                    state.reset_display_switch_state();
                    continue;
                }
                let has_pending_switch = state.pending_display_switch.is_some();
                let is_gdi_only_target = crate::capture::is_dxgi_gdi_only_target_error(&err);
                let current_device_name = state
                    .capturer
                    .active_display_device_name()
                    .map(str::to_owned);
                let pending_target = state
                    .pending_display_switch
                    .as_ref()
                    .map(|p| (p.target_display_id, p.target_device_name.as_deref()));
                let (target_display_id, target_device_name) = resolve_vram_runtime_gdi_target(
                    pending_target,
                    display_id,
                    current_device_name.as_deref(),
                    crate::capture::win_dxgi_enum::resolve_canonical_device_name_for_id,
                );
                let pool = FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES);
                let gdi = try_degrade_vram_capture_failure(
                    &err,
                    target_display_id,
                    &ctx.capture_backend_label,
                    &ctx.fatal_exit,
                    |id| {
                        build_gdi_fallback_for_vram_error(
                            id,
                            has_pending_switch,
                            is_gdi_only_target,
                            |exact_id| {
                                build_vram_exact_gdi_with(
                                    exact_id,
                                    target_device_name.as_deref(),
                                    has_pending_switch,
                                    is_gdi_only_target,
                                    |dev_id, name| {
                                        crate::capture::win_gdi::WinGdiScreenCapturer::new_for_device(
                                            dev_id,
                                            name,
                                            pool.clone(),
                                        )
                                    },
                                    |by_id| {
                                        crate::capture::win_gdi::WinGdiScreenCapturer::new(
                                            Some(by_id),
                                            pool.clone(),
                                        )
                                    },
                                )
                            },
                            || {
                                crate::capture::win_gdi::WinGdiScreenCapturer::new(
                                    None,
                                    pool.clone(),
                                )
                            },
                        )
                    },
                );
                let Some(gdi) = gdi else {
                    if let Some(pending) = state.pending_display_switch.take() {
                        let _ = pending.reply.try_send((pending.command_id, Err(err)));
                    }
                    break;
                };
                let gdi_display_id = gdi.selected_display_id();
                let pending = state.pending_display_switch.take();
                if pending.is_none() {
                    let _ = publish_vram_gdi_handoff_display_state(
                        &state.counters,
                        ctx.active_display_id.as_ref(),
                        published_display_id,
                        gdi_display_id,
                        state
                            .active_display_device_name
                            .as_deref()
                            .or(target_device_name.as_deref()),
                        gdi.active_display_device_name(),
                    );
                }
                let initial_display_id = pending
                    .as_ref()
                    .map_or(gdi_display_id, |p| p.previous_display_id);
                handoff_vram_to_cpu_gdi(ctx, state, gdi, pool, initial_display_id, pending);
                return;
            }
        }
    }
}
