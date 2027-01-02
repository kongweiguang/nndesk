//! macOS 零拷贝采集与静帧保活主循环（拆离自 `mac_vram_host.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_core::ports::media::{CursorInfo, EncodedFrame, EncoderConfig, ScreenCapturer};
use nndesk_proto::VideoCodecKind;
use tokio::sync::watch;
use tracing::error;

use super::{
    commands::drain_mac_commands,
    encode_worker::{PendingZeroCopySlot, StillZeroCopyCache, ZeroCopyEncodeMailbox},
    loop_state::MacCaptureLoopState,
};
use crate::{
    capture::mac_sck::{MacSckScreenCapturer, MacZeroCopyOutcome},
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        cursor_mailbox::{CursorMailbox, CursorModeControl, dispatch_cursor_observation},
        host_runner::{
            EncoderPipelineShape, HostBudgetGate, HostMediaConfig, HostPipelineCommand,
            sleep_for_frame_pacing,
        },
        still_keepalive::{HostMediaCore, SharedHostCounters},
        still_refinement::STILL_REFINEMENT_VRAM_COOLDOWN,
    },
};

pub(super) struct MacCaptureLoopCtx {
    pub(super) codec: VideoCodecKind,
    pub(super) capturer: MacSckScreenCapturer,
    pub(super) initial_encoder_cfg: EncoderConfig,
    pub(super) raw_requested_dims: (u32, u32),
    pub(super) config: HostMediaConfig,
    pub(super) fallback_pool: FrameBufferPool,
    pub(super) mailbox: Arc<ZeroCopyEncodeMailbox>,
    pub(super) cmd_rx: Receiver<HostPipelineCommand>,
    pub(super) encoded_tx: Sender<EncodedFrame>,
    pub(super) cursor_tx: Sender<CursorInfo>,
    pub(super) cursor_mailbox: Arc<CursorMailbox>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) pending_idr: Arc<AtomicBool>,
    pub(super) budget_paused: Arc<AtomicBool>,
    pub(super) budget_gate: HostBudgetGate,
    pub(super) active_display_id: Arc<AtomicU16>,
    pub(super) counters: Arc<SharedHostCounters>,
    pub(super) downstream_needs_idr: Arc<AtomicBool>,
    pub(super) encode_disconnected: Arc<AtomicBool>,
    pub(super) fatal_exit: watch::Sender<Option<String>>,
}

/// 采集与静帧保活循环：预算暂停时仍处理命令并清空待编单槽，恢复后强制 IDR。
/// 暂停保留真实桌面静帧；切屏候选只改局部意图，真实零拷贝帧才发布实际显示器 ID。
pub(super) fn run_mac_capture_loop(mut ctx: MacCaptureLoopCtx) {
    let core = HostMediaCore::new(
        ctx.config.target_fps,
        ctx.config.keepalive_interval,
        STILL_REFINEMENT_VRAM_COOLDOWN,
        ctx.cursor_mode.revision(),
        Instant::now(),
    )
    .with_initial_shape(EncoderPipelineShape::from_config(&ctx.initial_encoder_cfg));
    let mut st = MacCaptureLoopState {
        active_cfg: ctx.initial_encoder_cfg.clone(),
        active_display_id: ctx.config.initial_display_id,
        pending_display_switch: None,
        raw_requested_dims: ctx.raw_requested_dims,
        cursor_tracker: CursorStateTracker::new(),
        core,
        still_cache: None,
        init_scratch: Vec::new(),
    };
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) && !ctx.encode_disconnected.load(Ordering::Acquire)
    {
        if st.rollback_expired_display_switch(&mut ctx) {
            continue;
        }
        if ctx.downstream_needs_idr.swap(false, Ordering::AcqRel) {
            st.core.arm_idr();
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            st.core.arm_idr();
            ctx.mailbox.request_idr();
        }
        if !drain_mac_commands(&mut ctx, &mut st) {
            return;
        }
        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                st.core.still_pacing.on_reset();
                st.core.arm_idr();
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                ctx.mailbox.clear_pending_and_reset();
            }
            was_budget_paused = true;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_budget_paused {
            st.core.arm_idr();
            ctx.mailbox.request_idr();
        }
        was_budget_paused = false;
        let tick_start = Instant::now();
        let capture_result = ctx
            .capturer
            .capture_zero_copy(ctx.config.capture_timeout_ms);
        if st.rollback_expired_display_switch(&mut ctx) {
            continue;
        }
        if ctx.capturer.take_cursor_recovery_confirmation() {
            // 恢复/替换确认先于本帧标记处理：同形态也必须清缓存并等待全新 epoch 的编码帧。
            let next_frame_seq = ctx.counters.next_frame_seq.load(Ordering::Acquire).max(1);
            let epoch = ctx
                .cursor_mode
                .commit_forced_transition(ctx.capturer.cursor_capture_mode(), next_frame_seq);
            st.begin_cursor_epoch(&ctx, epoch);
        }
        match capture_result {
            Ok(MacZeroCopyOutcome::Unchanged) => {
                ctx.counters.record_capture_healthy();
                ctx.counters.unchanged_polls.fetch_add(1, Ordering::Relaxed);
                if let Some(cursor) = ctx.capturer.take_pending_cursor() {
                    let (width, height) = st.core.captured_dimensions.unwrap_or_else(|| {
                        st.core
                            .last_pipeline_shape
                            .map_or((1, 1), |shape| (shape.width, shape.height))
                    });
                    dispatch_cursor_observation(
                        &ctx.cursor_mailbox,
                        &mut st.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        width,
                        height,
                        ctx.cursor_mode.mode(),
                    );
                }
                st.handle_unchanged_tick(&ctx);
            }
            Ok(MacZeroCopyOutcome::AccessLost) => {
                ctx.counters.record_capture_access_lost();
                st.core.reset_display_switch(Instant::now());
                ctx.counters.clear_captured_dimensions();
                st.still_cache = None;
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                ctx.cursor_mailbox.reset();
                ctx.mailbox.clear_pending_and_reset();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(MacZeroCopyOutcome::Frame(frame)) => {
                if !st.complete_confirmed_display_switch(&mut ctx, frame.display_id) {
                    continue;
                }
                let frame_epoch = st.core.cursor_capture_epoch;
                let display_changed = st.active_display_id != frame.display_id;
                st.active_display_id = frame.display_id;
                ctx.active_display_id
                    .store(frame.display_id, Ordering::Release);
                if display_changed {
                    st.reset_display_switch_state(&ctx);
                }
                ctx.counters.record_capture_healthy();
                let (w, h) = ctx
                    .capturer
                    .source_dimensions()
                    .unwrap_or((frame.width, frame.height));
                ctx.counters.set_captured_dimensions(frame.display_id, w, h);
                if st.core.observe_dimensions(frame.width, frame.height) {
                    st.still_cache = None;
                    ctx.mailbox.request_idr();
                }
                if let Some(cursor) = frame.cursor.clone() {
                    dispatch_cursor_observation(
                        &ctx.cursor_mailbox,
                        &mut st.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        frame.width,
                        frame.height,
                        ctx.cursor_mode.mode(),
                    );
                }
                let ts = st
                    .core
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                if st.core.pending_idr_reencode {
                    ctx.mailbox.request_idr();
                    st.core.pending_idr_reencode = false;
                }
                // 静帧缓存覆写时旧 `StillZeroCopyCache` 自动析构 `CFRelease`，全管线仅保留最新 1 帧缓存副本。
                st.still_cache = Some(StillZeroCopyCache {
                    pixel_buffer: frame.pixel_buffer.clone(),
                    display_id: frame.display_id,
                    cursor_capture_epoch: frame_epoch,
                });
                let encode_budget_gen = ctx.budget_gate.generation();
                if !ctx.budget_gate.is_paused() {
                    ctx.mailbox.submit_latest(PendingZeroCopySlot {
                        pixel_buffer: frame.pixel_buffer,
                        display_id: frame.display_id,
                        capture_timestamp_us: ts,
                        is_keepalive: false,
                        encode_budget_gen,
                        cursor_capture_epoch: frame_epoch,
                    });
                }
                st.core.on_motion_frame(Instant::now());
                sleep_for_frame_pacing(
                    tick_start,
                    st.core.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                error!(error = %err, "macOS 零拷贝采集发生不可恢复错误，终止媒体线程");
                let _ = ctx.fatal_exit.send(Some(
                    "被控端屏幕采集发生不可恢复错误，无法继续共享画面，请重新连接；若问题持续，请检查屏幕录制权限或系统显示状态"
                        .to_owned(),
                ));
                break;
            }
        }
    }
}
