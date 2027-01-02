//! 被控端通用采集编码主循环（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use nndesk_session_core::{AppError, ports::media::CaptureOutcome};
use tracing::error;

use super::{
    HostBudgetGate, HostLoopContext, LeaseWaitOutcome, loop_state::HostLoopState,
    sleep_for_frame_pacing, wait_while_lease_suspended,
};
#[cfg(windows)]
use super::{MISSING_DISPLAY_TRANSITION_POLL, should_retry_missing_display_transition};
use crate::{
    input::CursorStateTracker,
    pipeline::{
        cursor_mailbox::dispatch_cursor_observation,
        host_recovery::EncoderFailureTracker,
        still_keepalive::{HostMediaCore, frames_visually_identical},
    },
};

/// 运行通用采集编码主循环；预算暂停时仍排空命令但跳过采集、静帧补编与保活，恢复后强制 IDR。
pub(crate) fn run_host_loop(ctx: HostLoopContext) {
    #[cfg(windows)]
    let initial_device_name = ctx.capturer.active_display_device_name().map(str::to_owned);
    let mut core = HostMediaCore::new(
        ctx.config.target_fps,
        ctx.config.keepalive_interval,
        Duration::ZERO,
        ctx.cursor_mode.revision(),
        Instant::now(),
    );
    core.awaiting_cursor_epoch_frame = ctx.require_fresh_cursor_frame;
    let mut state = HostLoopState {
        startup_gate: ctx.startup_gate,
        startup_failures: 0,
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        recycle_pool: ctx.recycle_pool,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        #[cfg(windows)]
        capture_backend_label: ctx.capture_backend_label,
        active_display_id: ctx.config.initial_display_id,
        #[cfg(windows)]
        active_display_device_name: initial_device_name,
        shared_active_display_id: ctx.active_display_id,
        pending_display_switch: ctx.pending_display_switch,
        budget_gate: HostBudgetGate {
            paused: Arc::clone(&ctx.budget_paused),
            generation: Arc::clone(&ctx.budget_generation),
            min_active_seq: Arc::clone(&ctx.min_active_seq),
        },
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::clone(&ctx.cursor_mailbox),
        cursor_mode: Arc::clone(&ctx.cursor_mode),
        core,
        still_frame: None,
        still_frame_cursor_epoch: 0,
        still_refinement_enabled: Arc::clone(&ctx.config.still_refinement_enabled),
        still_refinement_link_probe: ctx.config.still_refinement_link_probe.clone(),
        encoder_recovery: ctx.encoder_recovery,
        encoder_failure_tracker: EncoderFailureTracker::new(),
        output_starved_since: None,
        accepted_without_output: 0,
        #[cfg(windows)]
        missing_display_retries: 0,
        #[cfg(windows)]
        missing_display_retry_since: None,
        #[cfg(windows)]
        missing_display_fallback_used: false,
        #[cfg(windows)]
        pending_switch_rollback_capturer: None,
        capture_lease_suspended: false,
        capture_suspended_after_rollback_failure: false,
    };
    // 新会话首帧必须为 IDR，即使外部启动补发请求在调度前丢失或首帧恰逢静止。
    state.arm_idr_reencode();
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.rollback_expired_display_switch() {
            continue;
        }
        if let Some(gate) = &state.startup_gate
            && Instant::now() >= gate.deadline
        {
            if let Some(gate) = state.startup_gate.take() {
                let _ = gate.ready_tx.send(Err(AppError::Media(
                    "新编码器在有限启动预算内未产生可独立解码的首个访问单元".to_owned(),
                )));
            }
            break;
        }
        if state.drain_commands(&ctx.cmd_rx, &ctx.fatal_exit) {
            break;
        }
        if state.capture_lease_suspended {
            let outcome = {
                let HostLoopState {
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
        let capture_result = state.capturer.capture_next(ctx.config.capture_timeout_ms);
        if state.rollback_expired_display_switch() {
            if let Ok(CaptureOutcome::Frame(frame)) = capture_result
                && let Some(pool) = &state.recycle_pool
            {
                pool.recycle(frame.data);
            }
            continue;
        }
        let physical_size = match &capture_result {
            Ok(CaptureOutcome::Frame(frame)) => Some((frame.width, frame.height)),
            _ => None,
        };
        #[cfg(target_os = "macos")]
        let capture_result = capture_result.and_then(|mut outcome| {
            if let Some(limit) = ctx.config.mac_capture_limit
                && let CaptureOutcome::Frame(frame) = &mut outcome
            {
                crate::pipeline::mac_frame_limit::fit_frame(
                    frame,
                    limit,
                    state.recycle_pool.as_ref(),
                )?;
            }
            Ok(outcome)
        });
        match capture_result {
            Ok(CaptureOutcome::Unchanged) => {
                #[cfg(windows)]
                {
                    state.missing_display_retries = 0;
                    state.missing_display_retry_since = None;
                    state.missing_display_fallback_used = false;
                }
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                state.counters.record_capture_healthy();
                if let Some(cursor) = state.capturer.take_pending_cursor() {
                    let (width, height) = state.core.captured_dimensions.unwrap_or_else(|| {
                        state
                            .core
                            .last_pipeline_shape
                            .map_or((1, 1), |shape| (shape.width, shape.height))
                    });
                    #[cfg(target_os = "macos")]
                    let cursor = if ctx.config.mac_capture_limit.is_some()
                        && let Some((id, src_w, src_h)) = state.counters.captured_dimensions()
                        && id == state.active_display_id
                    {
                        crate::codec::mac_vt_policy::scale_cursor_info_for_frame(
                            cursor, src_w, src_h, width, height,
                        )
                    } else {
                        cursor
                    };
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        width,
                        height,
                        state.cursor_mode.mode(),
                    );
                }
                if state.handle_unchanged_tick(&ctx.cmd_rx, &ctx.pending_idr) {
                    break;
                }
            }
            Ok(CaptureOutcome::AccessLost) => {
                state.counters.record_capture_access_lost();
                state.core.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_frame();
                state.cursor_mailbox.reset();
                state.arm_idr_reencode();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(CaptureOutcome::Frame(mut frame)) => {
                #[cfg(windows)]
                {
                    state.missing_display_retries = 0;
                    state.missing_display_retry_since = None;
                    state.missing_display_fallback_used = false;
                }
                let had_pending_switch = state.pending_display_switch.is_some();
                let previous_display_id = state.active_display_id;
                if !state.complete_confirmed_display_switch(frame.display_id) {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    continue;
                }
                let was_awaiting_cursor_epoch = state.core.awaiting_cursor_epoch_frame;
                state.core.awaiting_cursor_epoch_frame = false;
                let frame_epoch = state.core.cursor_capture_epoch;
                let display_changed = state.active_display_id != frame.display_id;
                state.active_display_id = frame.display_id;
                #[cfg(windows)]
                {
                    let current_device_name = state
                        .capturer
                        .active_display_device_name()
                        .map(str::to_owned);
                    let _ = crate::pipeline::publish_frame_display_transition(
                        &state.counters,
                        &state.shared_active_display_id,
                        previous_display_id,
                        frame.display_id,
                        had_pending_switch,
                        state.active_display_device_name.as_deref(),
                        current_device_name.as_deref(),
                    );
                    state.active_display_device_name = current_device_name;
                }
                #[cfg(not(windows))]
                {
                    let _ = crate::pipeline::publish_frame_display_transition(
                        &state.counters,
                        &state.shared_active_display_id,
                        previous_display_id,
                        frame.display_id,
                        had_pending_switch,
                        None,
                        None,
                    );
                }
                if display_changed {
                    state.reset_display_switch_state();
                }
                state.counters.record_capture_healthy();
                let (width, height) = physical_size.unwrap_or((frame.width, frame.height));
                state
                    .counters
                    .set_captured_dimensions(frame.display_id, width, height);
                let dim_changed = state.core.observe_dimensions(frame.width, frame.height);
                if dim_changed {
                    state.clear_still_frame();
                    state.arm_idr_reencode();
                }
                frame.capture_timestamp_us = state
                    .core
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                if let Some(cursor) = frame.cursor.clone() {
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        frame.width,
                        frame.height,
                        state.cursor_mode.mode(),
                    );
                }
                let can_dedup_still = !had_pending_switch
                    && !display_changed
                    && !dim_changed
                    && !was_awaiting_cursor_epoch
                    && !state.core.pending_idr_reencode
                    && state.still_frame_cursor_epoch == frame_epoch
                    && state
                        .still_frame
                        .as_ref()
                        .is_some_and(|prev| frames_visually_identical(prev, &frame));
                if can_dedup_still {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    state
                        .counters
                        .unchanged_polls
                        .fetch_add(1, Ordering::Relaxed);
                    if state.handle_unchanged_tick(&ctx.cmd_rx, &ctx.pending_idr) {
                        break;
                    }
                    sleep_for_frame_pacing(
                        tick_start,
                        state.core.frame_interval,
                        &ctx.stop_flag,
                        &ctx.cmd_rx,
                    );
                    continue;
                }
                state.counters.in_keepalive.store(false, Ordering::Release);
                let disconnected = state.encode_and_dispatch(&frame, false, frame_epoch);
                state.clear_still_frame();
                if disconnected {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    break;
                }
                state.core.on_motion_frame(Instant::now());
                state.counters.in_keepalive.store(false, Ordering::Release);
                state.still_frame_cursor_epoch = frame_epoch;
                state.still_frame = Some(frame);
                sleep_for_frame_pacing(
                    tick_start,
                    state.core.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                #[cfg(windows)]
                if state.capturer.backend_label() == Some("DXGI") {
                    state.clear_still_frame();
                    if should_retry_missing_display_transition(
                        &err,
                        &mut state.missing_display_retries,
                        &mut state.missing_display_retry_since,
                        Instant::now(),
                    ) {
                        if state.drain_commands(&ctx.cmd_rx, &ctx.fatal_exit) {
                            break;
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
                }
                if state.recover_capture_failure_to_gdi(&err) {
                    continue;
                }
                if let Some(gate) = state.startup_gate.take() {
                    let _ = gate.ready_tx.send(Err(AppError::Media(err.to_string())));
                }
                error!(error = %err, "被控端屏幕采集发生不可恢复错误，终止媒体线程");
                let _ = ctx.fatal_exit.send(Some(
                    "被控端屏幕采集发生不可恢复错误，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                        .to_owned(),
                ));
                break;
            }
        }
    }
    if let Some(gate) = state.startup_gate.take() {
        let _ = gate.ready_tx.send(Err(AppError::Cancelled(
            "新编码器启动验证已取消".to_owned(),
        )));
    }
    state.clear_still_frame();
}
