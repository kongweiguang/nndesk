//! Windows VRAM 零拷贝控制指令排空（拆离自 `win_vram_host_state.rs`）。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use crossbeam_channel::Receiver;
use nndesk_session_core::{AppError, ports::media::ScreenCapturer};
use tokio::sync::watch;
use tracing::{error, warn};

use super::{
    encode::device_raw_addr,
    loop_state::{VramDrainOutcome, VramGdiHandoff, VramLoopState},
};
use crate::pipeline::{
    PendingDisplaySwitch, cancel_pending_display_switch,
    cursor_mailbox::apply_cursor_capture_mode,
    host_recovery::{EncoderFailureKind, HostEncoderFailure},
    host_runner::{
        EncoderPipelineShape, HostPipelineCommand, commit_suspend_capture_lease,
        pin_reconfigure_to_captured_dimensions, should_reselect_previous_after_switch_error,
        target_frame_interval,
    },
    register_pending_display_switch,
};

impl VramLoopState {
    /// 排空控制面下发的全部热更新指令（强制 IDR、码率/帧率重配、切屏或停机）。
    pub(crate) fn drain_commands(
        &mut self,
        cmd_rx: &Receiver<HostPipelineCommand>,
        fatal_exit: &watch::Sender<Option<String>>,
    ) -> VramDrainOutcome {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => self.arm_idr_reencode(),
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.core.captured_dimensions);
                    self.core.frame_interval = target_frame_interval(cfg.target_fps);
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let shape_changed = self
                        .core
                        .last_pipeline_shape
                        .is_some_and(|prev| prev != next_shape);
                    let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
                    match self.encoder.reconfigure(&cfg) {
                        Ok(()) => {
                            // 只有成功落地才提交 shape 与帧间隔，避免控制面误认未应用配置。
                            self.core.last_pipeline_shape = Some(next_shape);
                            self.core.frame_interval = target_frame_interval(cfg.target_fps);
                            let device_changed = self.sync_device_change(prev_dev_raw);
                            if device_changed {
                                self.clear_still_cache();
                            }
                            if shape_changed || device_changed {
                                self.arm_idr_reencode();
                            }
                        }
                        Err(err) => {
                            warn!("VRAM 编码器热重配失败：{err}");
                            let failure = HostEncoderFailure {
                                codec: self.encoder.kind(),
                                consecutive_failures: 1,
                                kind: EncoderFailureKind::ReconfigureFailed,
                            };
                            let _ = self.encoder_recovery.send_replace(Some(failure));
                        }
                    }
                }
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply,
                } => {
                    let next_frame_seq =
                        self.counters.next_frame_seq.load(Ordering::Acquire).max(1);
                    let result = {
                        let Self {
                            capturer,
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            ..
                        } = self;
                        apply_cursor_capture_mode(
                            capturer,
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            mode,
                            next_frame_seq,
                        )
                    };
                    let response = match result {
                        Ok((previous, actual, epoch)) => {
                            if previous != actual || mode != actual {
                                self.begin_cursor_epoch(epoch);
                            }
                            Ok(actual)
                        }
                        Err(err) => {
                            warn!("VRAM 热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut self.pending_display_switch);
                    self.missing_display_retries = 0;
                    self.missing_display_retry_since = None;
                    let previous_display_id = self.active_display_id.load(Ordering::Acquire);
                    let previous_device_name = self
                        .capturer
                        .active_display_device_name()
                        .map(str::to_owned);
                    let target_device_name =
                        crate::capture::win_dxgi_enum::resolve_canonical_device_name_for_id(
                            display_id,
                        );
                    if let Err(err) = self.confirm_display_switch(display_id) {
                        if let Some((gdi, pool)) = self.try_exact_target_gdi_for_switch(
                            display_id,
                            target_device_name.as_deref(),
                            &err,
                        ) {
                            warn!(
                                display_id,
                                error = %err,
                                "VRAM 切屏遇 DXGI 不支持或 GdiOnly 目标，事务切换至精确目标 GDI 管线"
                            );
                            return VramDrainOutcome::HandoffToCpuGdi(Box::new(VramGdiHandoff {
                                gdi,
                                pool,
                                target_display_id: display_id,
                                previous_display_id,
                                pending_display_switch: None,
                            }));
                        }
                        if should_reselect_previous_after_switch_error(
                            self.capturer.backend_label(),
                            &err,
                        ) {
                            match self.restore_previous_display(
                                previous_display_id,
                                previous_device_name.as_deref(),
                            ) {
                                Ok(actual_id) => {
                                    self.active_display_id.store(actual_id, Ordering::Release);
                                    self.active_display_device_name = self
                                        .capturer
                                        .active_display_device_name()
                                        .map(str::to_owned);
                                }
                                Err(restore_err) => {
                                    self.capture_suspended_after_rollback_failure = true;
                                    self.counters.record_capture_access_lost();
                                    self.reset_display_switch_state();
                                    warn!(
                                        display_id = previous_display_id,
                                        target_display_id = display_id,
                                        switch_error = %err,
                                        restore_error = %restore_err,
                                        "VRAM 切屏失败且恢复原显示器失败，挂起采集等待后续显式切屏"
                                    );
                                    continue;
                                }
                            }
                        }
                        warn!("VRAM 采集切换显示器 #{display_id} 失败：{err}");
                    }
                }
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply,
                    deadline,
                    cancelled,
                    expected_recovery_generation,
                } => {
                    if expected_recovery_generation.is_some_and(|expected| {
                        self.counters.runtime_recovery_generation() != expected
                    }) {
                        let _ = reply.try_send((
                            command_id,
                            Err(AppError::Conflict(
                                "运行期显示恢复已推进，跳过过期的自动纠偏切屏".to_owned(),
                            )),
                        ));
                        continue;
                    }
                    self.missing_display_retries = 0;
                    self.missing_display_retry_since = None;
                    let previous_display_id = self.active_display_id.load(Ordering::Acquire);
                    let previous_device_name = self
                        .capturer
                        .active_display_device_name()
                        .map(str::to_owned);
                    let target_device_name =
                        crate::capture::win_dxgi_enum::resolve_canonical_device_name_for_id(
                            display_id,
                        );
                    let mut result = self.prepare_confirmed_display_switch(display_id);
                    if let Err(ref err) = result
                        && let Some((gdi, pool)) = self.try_exact_target_gdi_for_switch(
                            display_id,
                            target_device_name.as_deref(),
                            err,
                        )
                    {
                        cancel_pending_display_switch(&mut self.pending_display_switch);
                        warn!(
                            display_id,
                            error = %err,
                            "VRAM 确认切屏遇 DXGI 不支持或 GdiOnly 目标，事务交接至精确目标 GDI 管线等待首帧确认"
                        );
                        let pending = PendingDisplaySwitch {
                            command_id,
                            target_display_id: display_id,
                            target_device_name,
                            previous_device_name,
                            reply,
                            previous_display_id,
                            deadline,
                            cancelled,
                        };
                        return VramDrainOutcome::HandoffToCpuGdi(Box::new(VramGdiHandoff {
                            gdi,
                            pool,
                            target_display_id: display_id,
                            previous_display_id,
                            pending_display_switch: Some(pending),
                        }));
                    }
                    if let Err(ref err) = result
                        && should_reselect_previous_after_switch_error(
                            self.capturer.backend_label(),
                            err,
                        )
                    {
                        let switch_err_msg = err.to_string();
                        match self.restore_previous_display(
                            previous_display_id,
                            previous_device_name.as_deref(),
                        ) {
                            Ok(actual_id) => {
                                self.active_display_id.store(actual_id, Ordering::Release);
                                self.active_display_device_name = self
                                    .capturer
                                    .active_display_device_name()
                                    .map(str::to_owned);
                            }
                            Err(restore_err) => {
                                self.capture_suspended_after_rollback_failure = true;
                                self.counters.record_capture_access_lost();
                                self.reset_display_switch_state();
                                warn!(
                                    display_id = previous_display_id,
                                    target_display_id = display_id,
                                    switch_error = %switch_err_msg,
                                    restore_error = %restore_err,
                                    "VRAM 确认切屏失败且恢复原显示器失败，挂起采集等待后续显式切屏"
                                );
                                result = Err(AppError::InvalidState(format!(
                                    "确认切屏至 #{display_id} 失败（{switch_err_msg}），且无法恢复原显示器 #{previous_display_id}：{restore_err}"
                                )));
                            }
                        }
                    }
                    let pending = PendingDisplaySwitch {
                        command_id,
                        target_display_id: display_id,
                        target_device_name,
                        previous_device_name,
                        reply,
                        previous_display_id,
                        deadline,
                        cancelled,
                    };
                    register_pending_display_switch(
                        &mut self.pending_display_switch,
                        pending,
                        result,
                    );
                }
                HostPipelineCommand::SuspendCaptureLease(ack) => {
                    if self.capture_lease_suspended {
                        let _ = ack.send(Ok(()));
                    } else {
                        match self.capturer.suspend_capture_lease() {
                            Ok(()) => {
                                let Self {
                                    capturer,
                                    encoder,
                                    core,
                                    capture_lease_suspended,
                                    ..
                                } = self;
                                let should_stop = commit_suspend_capture_lease(
                                    ack,
                                    capture_lease_suspended,
                                    fatal_exit,
                                    || capturer.resume_capture_lease(),
                                    || {
                                        encoder.request_keyframe();
                                        core.arm_idr();
                                    },
                                );
                                if should_stop {
                                    return VramDrainOutcome::Stop;
                                }
                                if self.capture_lease_suspended {
                                    // 立即交还主循环进入暂停等待，防止同轮继续抓取或误触发编码恢复。
                                    return VramDrainOutcome::Continue;
                                }
                            }
                            Err(err) => {
                                let _ = ack.send(Err(err));
                            }
                        }
                    }
                }
                HostPipelineCommand::ResumeCaptureLease(ack) => {
                    if !self.capture_lease_suspended {
                        let _ = ack.send(Ok(()));
                    } else {
                        match self.capturer.resume_capture_lease() {
                            Ok(()) => {
                                self.capture_lease_suspended = false;
                                self.arm_idr_reencode();
                                let _ = ack.send(Ok(()));
                            }
                            Err(err) => {
                                error!(error = %err, "VRAM 媒体线程恢复采集租约失败，发送致命退出通知并终止线程");
                                let _ = ack.send(Err(err));
                                let _ = fatal_exit.send(Some(
                                    "被控端恢复屏幕采集失败，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                                        .to_owned(),
                                ));
                                return VramDrainOutcome::Stop;
                            }
                        }
                    }
                }
                HostPipelineCommand::Stop => return VramDrainOutcome::Stop,
            }
        }
        VramDrainOutcome::Continue
    }
}
