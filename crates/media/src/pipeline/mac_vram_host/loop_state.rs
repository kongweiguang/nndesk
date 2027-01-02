//! macOS 零拷贝采集循环状态机（复用 `HostMediaCore` 统一帧间隔、静帧保活、IDR 武装与代次状态）。
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_proto::CursorCaptureMode;
use nndesk_session_core::{
    AppError,
    ports::media::{EncoderConfig, ScreenCapturer},
};
use tracing::warn;

use super::{
    encode_worker::{PendingZeroCopySlot, StillZeroCopyCache, build_bootstrap_snapshot_buffer},
    loop_main::MacCaptureLoopCtx,
};
use crate::{
    capture::mac_sck::MacSckScreenCapturer,
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_runner::capturer_display_confirmed,
        is_pending_display_switch_expired,
        still_keepalive::{
            HostMediaCore, LosslessStillDispatchInput, UnchangedEncodeAction,
            dispatch_lossless_still_packet, synthesize_initial_bgra_snapshot,
        },
        still_refinement::{encode_frame_to_lossless_still_png, should_bypass_still_refinement},
    },
};

pub(super) struct MacCaptureLoopState {
    pub(super) active_cfg: EncoderConfig,
    /// 局部采集意图；共享实际 ID 只由真实零拷贝帧确认，避免 SCK 静默回退时误报目标屏。
    pub(super) active_display_id: u16,
    pub(super) pending_display_switch: Option<PendingDisplaySwitch>,
    pub(super) raw_requested_dims: (u32, u32),
    pub(super) cursor_tracker: CursorStateTracker,
    pub(super) core: HostMediaCore,
    pub(super) still_cache: Option<StillZeroCopyCache>,
    pub(super) init_scratch: Vec<u8>,
}

/// 在具体 SCK 适配器上应用模式，并把原生恢复确认转换为强制 runner epoch。
/// 泛型 `ScreenCapturer` 无法表达“同形态但已恢复”，因此这里不能复用通用提交辅助函数。
pub(super) fn apply_mac_cursor_capture_mode(
    capturer: &mut MacSckScreenCapturer,
    tracker: &mut CursorStateTracker,
    mailbox: &CursorMailbox,
    control: &CursorModeControl,
    requested: CursorCaptureMode,
    effective_frame_seq: u64,
) -> Result<(CursorCaptureMode, CursorCaptureMode, u64, bool), AppError> {
    let previous = control.mode();
    let actual = capturer.set_cursor_capture_mode(requested)?;
    let recovering = capturer.take_cursor_recovery_confirmation();
    let (previous, revision) = if recovering {
        (
            previous,
            control.commit_forced_transition(actual, effective_frame_seq),
        )
    } else {
        control.commit_command(requested, actual, effective_frame_seq)
    };
    if actual != previous || requested != actual || recovering {
        tracker.reset();
        mailbox.reset();
    }
    Ok((previous, actual, revision, recovering))
}

impl MacCaptureLoopState {
    /// 进入新 epoch 时释放旧 IOSurface 缓存和待编槽，并重置编码会话与静帧节拍。
    pub(super) fn begin_cursor_epoch(
        &mut self,
        ctx: &MacCaptureLoopCtx,
        cursor_capture_epoch: u64,
    ) {
        self.core
            .begin_cursor_epoch(cursor_capture_epoch, Instant::now());
        self.still_cache = None;
        ctx.counters.in_keepalive.store(false, Ordering::Release);
        ctx.mailbox.clear_pending_and_reset();
    }

    /// 复位切屏涉及的旧尺寸、IOSurface 缓存、光标与 IDR 状态。
    pub(super) fn reset_display_switch_state(&mut self, ctx: &MacCaptureLoopCtx) {
        self.core.reset_display_switch(Instant::now());
        ctx.counters.clear_captured_dimensions();
        self.still_cache = None;
        ctx.counters.in_keepalive.store(false, Ordering::Release);
        self.cursor_tracker.reset();
        ctx.cursor_mailbox.reset();
        ctx.mailbox.clear_pending_and_reset();
    }

    /// 确认 SCK 切屏并复位旧显示器状态，共享实际 ID 仍只由后续真实零拷贝帧发布。
    pub(super) fn confirm_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        display_id: u16,
    ) -> Result<u16, AppError> {
        ctx.capturer.select_display(display_id)?;
        if !capturer_display_confirmed(&ctx.capturer, display_id)? {
            return Err(AppError::InvalidState(format!(
                "macOS 采集器未确认显示器 #{display_id}，保留原实际 ID"
            )));
        }
        self.active_display_id = display_id;
        self.reset_display_switch_state(ctx);
        Ok(self.active_display_id)
    }

    /// 受确认切屏不依赖可能滞后的拓扑枚举；只选择并复位，实际 ID 留待首个真实零拷贝帧确认。
    pub(super) fn prepare_confirmed_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        display_id: u16,
    ) -> Result<u16, AppError> {
        ctx.capturer.select_display(display_id)?;
        self.reset_display_switch_state(ctx);
        Ok(display_id)
    }

    /// 超时或回复失败时恢复上次确认显示器，并清除所有可能属于晚到显示器的待编状态。
    fn rollback_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        pending: PendingDisplaySwitch,
        notify_caller: bool,
    ) {
        let previous_display_id = pending.previous_display_id;
        if let Err(err) = ctx.capturer.select_display(previous_display_id) {
            warn!(
                display_id = previous_display_id,
                error = %err,
                "macOS 确认切屏回滚时恢复旧采集显示器失败"
            );
        }
        self.active_display_id = previous_display_id;
        ctx.active_display_id
            .store(previous_display_id, Ordering::Release);
        self.reset_display_switch_state(ctx);
        if notify_caller {
            let _ = pending.reply.try_send((
                pending.command_id,
                Err(AppError::Timeout(format!(
                    "确认切屏超时，已恢复显示器 #{previous_display_id}"
                ))),
            ));
        }
    }

    /// 每轮迭代检查取消与期限，过期时恢复旧显示器并跳过本轮采集。
    pub(super) fn rollback_expired_display_switch(&mut self, ctx: &mut MacCaptureLoopCtx) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return false;
        };
        if !is_pending_display_switch_expired(&pending) {
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.rollback_display_switch(ctx, pending, true);
        true
    }

    /// 真实帧提交前再次检查终态；只有回复成功才允许该帧进入编码邮箱。
    pub(super) fn complete_confirmed_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        actual_display_id: u16,
    ) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(ctx, pending, true);
            return false;
        }
        self.active_display_id = actual_display_id;
        ctx.counters
            .clear_runtime_display_recovery_and_store_active_display(
                &ctx.active_display_id,
                actual_display_id,
            );
        self.reset_display_switch_state(ctx);
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(ctx, pending, false);
            return false;
        }
        true
    }

    /// 处理静态画面周期：按 `StillPacingTracker` 决策触发首帧初始快照 IDR、立即缓存 IDR、30fps 细化或 1~2fps 保活。
    pub(super) fn handle_unchanged_tick(&mut self, ctx: &MacCaptureLoopCtx) {
        if self.core.awaiting_cursor_epoch_frame {
            return;
        }
        if self
            .still_cache
            .as_ref()
            .is_some_and(|cached| cached.cursor_capture_epoch != self.core.cursor_capture_epoch)
        {
            let epoch = self.core.cursor_capture_epoch;
            self.begin_cursor_epoch(ctx, epoch);
            return;
        }
        let action = self.core.still_pacing.poll_unchanged_action(
            self.core.pending_idr_reencode,
            self.still_cache.is_some(),
            Instant::now(),
        );
        if ctx.budget_gate.is_paused() {
            return;
        }
        let encode_budget_gen = ctx.budget_gate.generation();
        match action {
            UnchangedEncodeAction::IdleNoop => {
                self.maybe_emit_still_refinement(ctx);
            }
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                let snap = synthesize_initial_bgra_snapshot(
                    &ctx.capturer,
                    self.active_display_id,
                    self.active_cfg.width.max(1280),
                    self.active_cfg.height.max(720),
                    Some(&ctx.fallback_pool),
                );
                if let Some(send_pb) = build_bootstrap_snapshot_buffer(
                    &snap,
                    ctx.codec,
                    &self.active_cfg,
                    &mut self.init_scratch,
                ) {
                    let ts = self
                        .core
                        .still_pacing
                        .next_monotonic_timestamp_us(snap.capture_timestamp_us);
                    let _ = self.core.observe_dimensions(snap.width, snap.height);
                    ctx.mailbox.request_idr();
                    ctx.mailbox.submit_latest(PendingZeroCopySlot {
                        pixel_buffer: send_pb.clone(),
                        display_id: snap.display_id,
                        capture_timestamp_us: ts,
                        is_keepalive: false,
                        encode_budget_gen,
                        cursor_capture_epoch: self.core.cursor_capture_epoch,
                    });
                    self.still_cache = Some(StillZeroCopyCache {
                        pixel_buffer: send_pb,
                        display_id: snap.display_id,
                        cursor_capture_epoch: self.core.cursor_capture_epoch,
                    });
                    self.core.pending_idr_reencode = false;
                    self.core
                        .still_pacing
                        .complete_idr_dispatch(true, Instant::now());
                    self.core.still_refinement.on_motion_frame(Instant::now());
                }
                ctx.fallback_pool.recycle(snap.data);
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, true, false, encode_budget_gen);
                    self.core.pending_idr_reencode = false;
                    self.core
                        .still_pacing
                        .complete_idr_dispatch(false, Instant::now());
                }
            }
            UnchangedEncodeAction::RefinementPFrame => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, false, false, encode_budget_gen);
                    self.core
                        .still_pacing
                        .complete_refinement(usize::MAX, Instant::now());
                }
            }
            UnchangedEncodeAction::KeepalivePFrame => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, false, true, encode_budget_gen);
                    self.core.still_pacing.complete_keepalive(Instant::now());
                }
            }
        }
        ctx.counters
            .in_keepalive
            .store(self.core.still_pacing.is_in_keepalive(), Ordering::Release);
    }

    /// macOS VRAM 静止 400ms 无损补帧（带 1.2s 冷却）：按需执行单次 `CGDisplayCreateImage` `32BGRA`。
    fn maybe_emit_still_refinement(&mut self, ctx: &MacCaptureLoopCtx) {
        if self.core.pending_idr_reencode
            || ctx.pending_idr.load(Ordering::Acquire)
            || ctx.downstream_needs_idr.load(Ordering::Acquire)
            || ctx.budget_gate.is_paused()
            || !ctx.cmd_rx.is_empty()
        {
            return;
        }
        if should_bypass_still_refinement(
            ctx.config.is_still_refinement_enabled(),
            self.active_cfg.chroma,
            self.active_cfg.color_depth,
            ctx.config.still_refinement_link_probe.as_ref(),
        ) {
            return;
        }
        // `CGDisplayCreateImage` 无法按 SCK 过滤防窥窗也无法按模式剥离光标，命中时直接旁路避免黑屏自锁或双光标。
        if ctx.capturer.has_excluded_windows()
            || ctx.cursor_mode.mode() == CursorCaptureMode::Embedded
        {
            return;
        }
        let now = Instant::now();
        if !self.core.still_refinement.should_fire(now) {
            return;
        }
        let frame_epoch = self.core.cursor_capture_epoch;
        let encode_budget_gen = ctx.budget_gate.generation();
        let display_id = self.active_display_id;
        let cg_display_id = ctx.capturer.selected_cg_display_id();
        let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
        let encoded = crate::pipeline::still_refinement_platform::capture_cg_display_bgra(
            cg_display_id,
            display_id,
            ts,
        )
        .and_then(|frame| encode_frame_to_lossless_still_png(&frame));
        self.core.still_refinement.mark_fired(Instant::now());
        let Some(payload) = encoded else {
            return;
        };
        if !ctx.cmd_rx.is_empty()
            || ctx.pending_idr.load(Ordering::Acquire)
            || ctx.downstream_needs_idr.load(Ordering::Acquire)
            || self.core.pending_idr_reencode
            || self.core.cursor_capture_epoch != frame_epoch
            || ctx.budget_gate.is_paused()
            || should_bypass_still_refinement(
                ctx.config.is_still_refinement_enabled(),
                self.active_cfg.chroma,
                self.active_cfg.color_depth,
                ctx.config.still_refinement_link_probe.as_ref(),
            )
        {
            return;
        }
        let _ = ctx.budget_gate.commit_if_generation(encode_budget_gen, || {
            dispatch_lossless_still_packet(LosslessStillDispatchInput {
                codec: ctx.codec,
                display_id,
                capture_timestamp_us: ts,
                payload,
                cursor_capture_epoch: frame_epoch,
                cursor_mode: Some(ctx.cursor_mode.as_ref()),
                encoded_tx: &ctx.encoded_tx,
                counters: &ctx.counters,
            })
        });
    }
}
