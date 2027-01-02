//! 被控端媒体循环编码派发、静帧保活与无损补帧（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::Receiver;
use nndesk_application::{AppError, ports::media::CapturedFrame};
use tracing::{debug, warn};

use super::{HostPipelineCommand, loop_state::HostLoopState};
use crate::pipeline::{
    still_keepalive::{
        LosslessStillDispatchInput, PacketDispatchInput, PacketDispatchOutcome,
        UnchangedEncodeAction, dispatch_encoded_packet, dispatch_lossless_still_packet,
        synthesize_initial_bgra_snapshot,
    },
    still_refinement::{encode_frame_to_lossless_still_png, should_bypass_still_refinement},
};

impl HostLoopState {
    /// 编码前记录代次，再由 commit_if_generation 原子完成检查、序号预留和 try_send。
    /// 旧 epoch 采样在编码入口直接丢弃；payload 在短锁外准备，跨暂停边界重新武装 IDR。
    pub(super) fn encode_and_dispatch(
        &mut self,
        frame: &CapturedFrame,
        is_keepalive: bool,
        cursor_capture_epoch: u64,
    ) -> bool {
        if cursor_capture_epoch != self.core.cursor_capture_epoch || self.budget_gate.is_paused() {
            return false;
        }
        let encode_budget_gen = self.budget_gate.generation();
        let encode_result = self.encoder.encode(frame, &mut self.encoded_scratch);
        if encode_result.is_ok()
            && (self.budget_gate.is_paused() || self.budget_gate.generation() != encode_budget_gen)
        {
            self.encoded_scratch.clear();
            self.arm_idr_reencode();
            return false;
        }
        match encode_result {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                if self.startup_gate.is_some() {
                    if !crate::codec::annex_b::is_complete_random_access_unit(
                        self.encoder.kind(),
                        &self.encoded_scratch,
                    ) {
                        self.startup_failures = self.startup_failures.saturating_add(1);
                        if self.startup_failures >= 3 {
                            if let Some(gate) = self.startup_gate.take() {
                                let _ = gate.ready_tx.send(Err(AppError::Media(
                                    "新编码器首个访问单元缺少完整参数集或 IDR，未通过独立解码验证"
                                        .to_owned(),
                                )));
                            }
                            return true;
                        }
                        self.arm_idr_reencode();
                        return false;
                    }
                    if let Some(gate) = self.startup_gate.take() {
                        let _ = gate.ready_tx.send(Ok(gate.backend_label));
                    }
                }
                self.encoder_failure_tracker.on_encode_success();
                self.output_starved_since = None;
                self.accepted_without_output = 0;
                let mut frame_seq = self.frame_seq;
                let mut pending_idr_reencode = self.core.pending_idr_reencode;
                let mut non_kf_attempts = self.core.idr_non_keyframe_attempts;
                let encoded_tx = self.encoded_tx.clone();
                let counters = Arc::clone(&self.counters);
                let encoded_cap = self.encoded_scratch.len().max(64 * 1024);
                let payload =
                    std::mem::replace(&mut self.encoded_scratch, Vec::with_capacity(encoded_cap));
                let input = PacketDispatchInput {
                    codec: self.encoder.kind(),
                    display_id: frame.display_id,
                    capture_timestamp_us: frame.capture_timestamp_us,
                    meta,
                    is_keepalive,
                    payload,
                    cursor_capture_epoch,
                    cursor_mode: Some(self.cursor_mode.as_ref()),
                    encoded_tx: &encoded_tx,
                    counters: &counters,
                };
                let budget_gate = self.budget_gate.clone();
                let outcome = budget_gate.commit_if_generation(encode_budget_gen, || {
                    dispatch_encoded_packet(
                        &mut frame_seq,
                        &mut pending_idr_reencode,
                        &mut non_kf_attempts,
                        input,
                    )
                });
                self.frame_seq = frame_seq;
                self.core.pending_idr_reencode = pending_idr_reencode;
                self.core.idr_non_keyframe_attempts = non_kf_attempts;
                let Some(outcome) = outcome else {
                    self.encoded_scratch.clear();
                    self.arm_idr_reencode();
                    return false;
                };
                match outcome {
                    PacketDispatchOutcome::Sent => false,
                    PacketDispatchOutcome::StaleEpochNeedsIdr
                    | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        false
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("被控端编码输出通道已关闭，主动结束媒体线程");
                        true
                    }
                }
            }
            Ok(_) => {
                // MF 异步输出超时可能持续返回 Ok 空包；以接受输入后的有界耗时识别静默饥饿。
                self.accepted_without_output = self.accepted_without_output.saturating_add(1);
                let started = *self.output_starved_since.get_or_insert_with(Instant::now);
                if self.accepted_without_output >= 3
                    && started.elapsed() >= Duration::from_millis(1500)
                {
                    let codec = self.encoder.kind();
                    if let Some(failure) = self
                        .encoder_failure_tracker
                        .on_encode_failure(codec, Instant::now())
                    {
                        warn!(
                            ?codec,
                            accepted = self.accepted_without_output,
                            "被控端编码器持续接受输入但无可用输出，上报恢复事件"
                        );
                        let _ = self.encoder_recovery.send_replace(Some(failure));
                    }
                    self.accepted_without_output = 0;
                    self.output_starved_since = Some(Instant::now());
                }
                false
            }
            Err(err) => {
                warn!("被控端单帧编码失败：{err}");
                if self.startup_gate.is_some() {
                    self.startup_failures = self.startup_failures.saturating_add(1);
                    if self.startup_failures >= 3 {
                        if let Some(gate) = self.startup_gate.take() {
                            let _ = gate.ready_tx.send(Err(AppError::Media(format!(
                                "新编码器在产生首个可解码访问单元前连续失败：{err}"
                            ))));
                        }
                        return true;
                    }
                }
                let codec = self.encoder.kind();
                if let Some(failure) = self
                    .encoder_failure_tracker
                    .on_encode_failure(codec, Instant::now())
                {
                    warn!(
                        ?codec,
                        failures = failure.consecutive_failures,
                        kind = failure.kind.as_str(),
                        "被控端编码器持续失败，上报可恢复事件交由组合根切换编码候选"
                    );
                    let _ = self.encoder_recovery.send_replace(Some(failure));
                }
                self.arm_idr_reencode();
                false
            }
        }
    }

    /// 静止轮询在等待新 epoch 真实帧时完全空转，禁止初始快照、缓存补编和保活旁路该门禁。
    pub(super) fn handle_unchanged_tick(
        &mut self,
        cmd_rx: &Receiver<HostPipelineCommand>,
        pending_idr: &AtomicBool,
    ) -> bool {
        if self.core.awaiting_cursor_epoch_frame {
            return false;
        }
        if self.still_frame.is_some()
            && self.still_frame_cursor_epoch != self.core.cursor_capture_epoch
        {
            let epoch = self.core.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let action = self.core.still_pacing.poll_unchanged_action(
            self.core.pending_idr_reencode,
            self.still_frame.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => {
                self.maybe_emit_still_refinement(cmd_rx, pending_idr)
            }
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                let (fw, fh) = self
                    .core
                    .last_pipeline_shape
                    .map_or((1280, 720), |s| (s.width, s.height));
                let mut snapshot = synthesize_initial_bgra_snapshot(
                    self.capturer.as_ref(),
                    self.active_display_id,
                    fw,
                    fh,
                    self.recycle_pool.as_ref(),
                );
                snapshot.capture_timestamp_us = self
                    .core
                    .still_pacing
                    .next_monotonic_timestamp_us(snapshot.capture_timestamp_us);
                let _ = self
                    .core
                    .observe_dimensions(snapshot.width, snapshot.height);
                self.encoder.request_keyframe();
                let disc =
                    self.encode_and_dispatch(&snapshot, false, self.core.cursor_capture_epoch);
                self.core
                    .still_pacing
                    .complete_idr_dispatch(true, Instant::now());
                self.core.still_refinement.on_motion_frame(Instant::now());
                if !disc {
                    self.still_frame_cursor_epoch = self.core.cursor_capture_epoch;
                    self.still_frame = Some(snapshot);
                } else if let Some(pool) = &self.recycle_pool {
                    pool.recycle(snapshot.data);
                }
                disc
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_frame(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_frame(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_frame(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.core.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    /// 静止满 400ms 且满足双端协商与链路健康门控时，对 `still_frame` 编码并发送一次无损 RGB24 Fast PNG 补帧。
    fn maybe_emit_still_refinement(
        &mut self,
        cmd_rx: &Receiver<HostPipelineCommand>,
        pending_idr: &AtomicBool,
    ) -> bool {
        if self.core.pending_idr_reencode
            || pending_idr.load(Ordering::Acquire)
            || self.budget_gate.is_paused()
            || !cmd_rx.is_empty()
        {
            return false;
        }
        let (chroma, color_depth) = self.core.last_pipeline_shape.map_or(
            (
                nndesk_domain::ChromaSubsampling::Yuv420,
                nndesk_domain::ColorDepth::Bit8,
            ),
            |shape| (shape.chroma, shape.color_depth),
        );
        let enabled = self.still_refinement_enabled.load(Ordering::Acquire);
        if should_bypass_still_refinement(
            enabled,
            chroma,
            color_depth,
            self.still_refinement_link_probe.as_ref(),
        ) {
            return false;
        }
        let now = Instant::now();
        if !self.core.still_refinement.should_fire(now) {
            return false;
        }
        let Some(cached) = self.still_frame.as_ref() else {
            return false;
        };
        let frame_epoch = self.still_frame_cursor_epoch;
        if frame_epoch != self.core.cursor_capture_epoch {
            return false;
        }
        let display_id = cached.display_id;
        let encode_budget_gen = self.budget_gate.generation();
        let encoded = encode_frame_to_lossless_still_png(cached);
        // 即使编码体积超限也锁存本次尝试，避免静止期每 16ms 重复压缩高噪壁纸。
        self.core.still_refinement.mark_fired(Instant::now());
        let Some(payload) = encoded else {
            return false;
        };
        if !cmd_rx.is_empty()
            || pending_idr.load(Ordering::Acquire)
            || self.core.pending_idr_reencode
            || self.core.cursor_capture_epoch != frame_epoch
            || self.budget_gate.is_paused()
            || should_bypass_still_refinement(
                self.still_refinement_enabled.load(Ordering::Acquire),
                chroma,
                color_depth,
                self.still_refinement_link_probe.as_ref(),
            )
        {
            return false;
        }
        let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
        let codec = self.encoder.kind();
        let encoded_tx = self.encoded_tx.clone();
        let counters = Arc::clone(&self.counters);
        let cursor_mode = Arc::clone(&self.cursor_mode);
        let outcome = self
            .budget_gate
            .commit_if_generation(encode_budget_gen, || {
                dispatch_lossless_still_packet(LosslessStillDispatchInput {
                    codec,
                    display_id,
                    capture_timestamp_us: ts,
                    payload,
                    cursor_capture_epoch: frame_epoch,
                    cursor_mode: Some(cursor_mode.as_ref()),
                    encoded_tx: &encoded_tx,
                    counters: &counters,
                })
            });
        matches!(outcome, Some(PacketDispatchOutcome::Disconnected))
    }

    /// 只重编与当前 epoch 相同的真实静帧；发现旧缓存时回收并重新等待新采集帧。
    fn reencode_cached_frame(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(mut cached) = self.still_frame.take() else {
            return false;
        };
        let cached_epoch = self.still_frame_cursor_epoch;
        if cached_epoch != self.core.cursor_capture_epoch {
            if let Some(pool) = &self.recycle_pool {
                pool.recycle(cached.data);
            }
            self.still_frame_cursor_epoch = 0;
            self.core.awaiting_cursor_epoch_frame = true;
            self.arm_idr_reencode();
            return false;
        }
        cached.capture_timestamp_us = self.core.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let disc = self.encode_and_dispatch(&cached, is_keepalive, cached_epoch);
        let bytes = self.encoded_scratch.len();
        let now = Instant::now();
        if force_idr {
            self.core.still_pacing.complete_idr_dispatch(false, now);
        } else if is_keepalive {
            self.core.still_pacing.complete_keepalive(now);
        } else {
            self.core.still_pacing.complete_refinement(bytes, now);
        }
        if !disc {
            self.still_frame_cursor_epoch = cached_epoch;
            self.still_frame = Some(cached);
        } else if let Some(pool) = &self.recycle_pool {
            pool.recycle(cached.data);
            self.still_frame_cursor_epoch = 0;
        }
        disc
    }
}
