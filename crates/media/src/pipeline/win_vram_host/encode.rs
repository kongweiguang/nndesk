//! Windows VRAM 零拷贝编码派发、静帧缓存重编与无损补帧（拆离自 `win_vram_host_state.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::ports::media::CursorInfo;
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
    core::Interface,
};

use super::loop_state::{StillFrameCache, VramLoopState};
use crate::pipeline::{
    host_recovery::{EncoderFailureKind, HostEncoderFailure},
    host_runner::HostPipelineCommand,
    still_keepalive::{
        LosslessStillDispatchInput, PacketDispatchInput, PacketDispatchOutcome,
        UnchangedEncodeAction, dispatch_encoded_packet, dispatch_lossless_still_packet,
    },
    still_refinement::{encode_frame_to_lossless_still_png, should_bypass_still_refinement},
};

const VRAM_ENCODE_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 返回可选 `ID3D11Device` COM 指针地址数值，用于轻量判定设备实例是否发生重建。
pub(super) fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}

impl VramLoopState {
    /// 检测编码器底层 `ID3D11Device` 是否更换，若变更则同步重绑 DXGI 采集共享设备。
    pub(crate) fn sync_device_change(&mut self, prev_dev_raw: usize) -> bool {
        let changed = device_raw_addr(self.encoder.d3d11_device()) != prev_dev_raw;
        if changed
            && let Err(err) = self
                .capturer
                .rebind_shared_device(self.encoder.d3d11_device().cloned())
        {
            warn!("编码器设备变更后重绑 DXGI 共享设备失败：{err}");
        }
        changed
    }

    /// GPU 产物准备在短锁外完成，提交时由 commit_if_generation 原子核对代次、预留序号并 try_send。
    /// 跨暂停恢复边界的产物不递增帧序号、不进入输出队列，并重新武装 IDR。
    pub(crate) fn encode_and_dispatch(
        &mut self,
        texture: &ID3D11Texture2D,
        display_id: u16,
        capture_timestamp_us: u64,
        is_keepalive: bool,
        cursor_capture_epoch: u64,
    ) -> (bool, bool, usize) {
        if cursor_capture_epoch != self.core.cursor_capture_epoch || self.budget_gate.is_paused() {
            return (false, false, 0);
        }
        let encode_budget_gen = self.budget_gate.generation();
        let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
        let encode_res = self.encoder.encode_d3d11_texture(
            texture,
            capture_timestamp_us,
            &mut self.encoded_scratch,
        );
        if encode_res.is_ok()
            && (self.budget_gate.is_paused() || self.budget_gate.generation() != encode_budget_gen)
        {
            self.encoded_scratch.clear();
            self.arm_idr_reencode();
            return (false, false, 0);
        }
        let device_changed = self.sync_device_change(prev_dev_raw);

        match encode_res {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                self.consecutive_encode_errors = 0;
                self.hardware_reset_used = false;
                let mut frame_seq = self.frame_seq;
                let mut pending_idr_reencode = self.core.pending_idr_reencode;
                let mut non_kf_attempts = self.core.idr_non_keyframe_attempts;
                let encoded_tx = self.encoded_tx.clone();
                let counters = Arc::clone(&self.counters);
                let encoded_bytes = self.encoded_scratch.len();
                let payload = std::mem::replace(
                    &mut self.encoded_scratch,
                    Vec::with_capacity(encoded_bytes.max(64 * 1024)),
                );
                let input = PacketDispatchInput {
                    codec: self.encoder.kind(),
                    display_id,
                    capture_timestamp_us,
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
                    return (false, device_changed, 0);
                };
                self.output_starved_since = None;
                self.accepted_without_output = 0;
                match outcome {
                    PacketDispatchOutcome::Sent => (false, device_changed, encoded_bytes),
                    PacketDispatchOutcome::StaleEpochNeedsIdr
                    | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        (false, device_changed, encoded_bytes)
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("VRAM 编码输出通道已关闭，结束媒体线程");
                        (true, device_changed, encoded_bytes)
                    }
                }
            }
            Ok(_) => {
                self.accepted_without_output = self.accepted_without_output.saturating_add(1);
                let started = *self.output_starved_since.get_or_insert_with(Instant::now);
                if self.accepted_without_output >= 3
                    && started.elapsed() >= Duration::from_millis(1500)
                {
                    let failure = HostEncoderFailure {
                        codec: self.encoder.kind(),
                        consecutive_failures: self.accepted_without_output,
                        kind: EncoderFailureKind::EncodeFailed,
                    };
                    warn!("VRAM 编码器持续接受输入但无可用输出，上报饥饿恢复事件");
                    let _ = self.encoder_recovery.send_replace(Some(failure));
                    self.accepted_without_output = 0;
                    self.output_starved_since = Some(Instant::now());
                }
                (false, device_changed, 0)
            }
            Err(err) => {
                self.consecutive_encode_errors = self.consecutive_encode_errors.saturating_add(1);
                warn!(
                    errors = self.consecutive_encode_errors,
                    "VRAM 单帧编码失败：{err}"
                );
                let mut rebuilt_dev_changed = device_changed;
                if self.consecutive_encode_errors >= VRAM_ENCODE_REBUILD_ERROR_THRESHOLD {
                    let before_dev = device_raw_addr(self.encoder.d3d11_device());
                    let failure_count = self.consecutive_encode_errors;
                    self.consecutive_encode_errors = 0;
                    let mut report_recovery = self.hardware_reset_used;
                    if !self.hardware_reset_used {
                        self.hardware_reset_used = true;
                        match self.encoder.reset_session() {
                            Ok(()) => {
                                rebuilt_dev_changed |= self.sync_device_change(before_dev);
                                self.clear_still_cache();
                                warn!("连续 VRAM 编码失败达阈值，已重建硬件编码会话");
                            }
                            Err(reset_err) => {
                                warn!("重建 VRAM 硬件编码会话失败：{reset_err}");
                                report_recovery = true;
                            }
                        }
                    }
                    if report_recovery {
                        let failure = HostEncoderFailure {
                            codec: self.encoder.kind(),
                            consecutive_failures: failure_count.max(1),
                            kind: EncoderFailureKind::EncodeFailed,
                        };
                        warn!(
                            codec = ?failure.codec,
                            "VRAM 编码器持续失败且原地重置未恢复，上报可恢复事件切换候选"
                        );
                        let _ = self.encoder_recovery.send_replace(Some(failure));
                    }
                }
                self.arm_idr_reencode();
                (false, rebuilt_dev_changed, 0)
            }
        }
    }

    /// 处理桌面无变化（`WAIT_TIMEOUT`）轮询：驱动首帧初始快照、IDR 回补、动转静细化、保活脉冲与无损补帧。
    pub(crate) fn handle_unchanged_tick(
        &mut self,
        cursor_tx: &Sender<CursorInfo>,
        backpressured: bool,
        cmd_rx: &Receiver<HostPipelineCommand>,
        pending_idr: &AtomicBool,
    ) -> bool {
        if self.core.awaiting_cursor_epoch_frame {
            return false;
        }
        if self
            .still_cache
            .as_ref()
            .is_some_and(|cached| cached.cursor_capture_epoch != self.core.cursor_capture_epoch)
        {
            let epoch = self.core.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let action = self.core.still_pacing.poll_unchanged_action(
            self.core.pending_idr_reencode,
            self.still_cache.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => {
                if backpressured {
                    false
                } else {
                    self.maybe_emit_still_refinement(cmd_rx, pending_idr)
                }
            }
            UnchangedEncodeAction::RefinementPFrame | UnchangedEncodeAction::KeepalivePFrame
                if backpressured =>
            {
                false
            }
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                match self.capturer.capture_initial_gpu_snapshot() {
                    Ok(snap) => {
                        let ts = self
                            .core
                            .still_pacing
                            .next_monotonic_timestamp_us(snap.capture_timestamp_us);
                        let _ = self.core.observe_dimensions(snap.width, snap.height);
                        self.emit_cursor(snap.cursor, cursor_tx, snap.width, snap.height);
                        self.encoder.request_keyframe();
                        let (disc, dev_changed, _bytes) = self.encode_and_dispatch(
                            &snap.texture,
                            snap.display_id,
                            ts,
                            false,
                            self.core.cursor_capture_epoch,
                        );
                        if dev_changed {
                            self.clear_still_cache();
                        } else {
                            self.still_cache = Some(StillFrameCache {
                                texture: snap.texture,
                                display_id: snap.display_id,
                                cursor_capture_epoch: self.core.cursor_capture_epoch,
                            });
                            self.core
                                .still_pacing
                                .complete_idr_dispatch(true, Instant::now());
                            self.core.still_refinement.on_motion_frame(Instant::now());
                        }
                        disc
                    }
                    Err(err) => {
                        warn!("合成 DXGI 初始桌面 GPU 快照失败：{err}");
                        false
                    }
                }
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_vram(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_vram(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_vram(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.core.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    /// Windows VRAM 静止 400ms 无损补帧（带 1.2s 冷却）：按需对编码前真 `BGRA8` 纹理执行单次 Staging 读回。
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
        if should_bypass_still_refinement(
            self.still_refinement_enabled.load(Ordering::Acquire),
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
        let Some(cached) = self.still_cache.as_ref() else {
            return false;
        };
        let frame_epoch = cached.cursor_capture_epoch;
        if frame_epoch != self.core.cursor_capture_epoch {
            return false;
        }
        let display_id = cached.display_id;
        let texture = cached.texture.clone();
        let encode_budget_gen = self.budget_gate.generation();
        let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
        let encoded = crate::pipeline::still_refinement_platform::readback_d3d11_texture_bgra(
            &texture, display_id, ts,
        )
        .and_then(|frame| encode_frame_to_lossless_still_png(&frame));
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

    /// 复用最近一帧已采集的显存纹理重新编码（用于静帧 IDR 回补、QP 细化或保活帧）。
    fn reencode_cached_vram(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(cached) = self.still_cache.as_ref() else {
            return false;
        };
        let (texture, display_id, cached_epoch) = (
            cached.texture.clone(),
            cached.display_id,
            cached.cursor_capture_epoch,
        );
        if cached_epoch != self.core.cursor_capture_epoch {
            let epoch = self.core.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let ts = self.core.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let (disc, dev_changed, bytes) =
            self.encode_and_dispatch(&texture, display_id, ts, is_keepalive, cached_epoch);
        if dev_changed {
            self.clear_still_cache();
        } else {
            let now = Instant::now();
            if force_idr {
                self.core.still_pacing.complete_idr_dispatch(false, now);
            } else if is_keepalive {
                self.core.still_pacing.complete_keepalive(now);
            } else {
                self.core.still_pacing.complete_refinement(bytes, now);
            }
        }
        disc
    }
}
