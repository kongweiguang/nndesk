//! 被控端媒体循环控制指令排空（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use crossbeam_channel::Receiver;
use nndesk_session_core::AppError;
use tokio::sync::watch;
use tracing::{error, warn};

use super::{
    EncoderPipelineShape, HostPipelineCommand, commit_suspend_capture_lease,
    loop_state::HostLoopState, pin_reconfigure_to_captured_dimensions, target_frame_interval,
};
use crate::pipeline::{
    PendingDisplaySwitch, cancel_pending_display_switch, cursor_mailbox::apply_cursor_capture_mode,
    register_pending_display_switch,
};

impl HostLoopState {
    /// 排空控制命令；切屏成功只更新局部采集意图，共享实际 ID 留待真实采集帧确认。
    /// 返回 `true` 表示需要立即终止主循环。
    pub(super) fn drain_commands(
        &mut self,
        cmd_rx: &Receiver<HostPipelineCommand>,
        fatal_exit: &watch::Sender<Option<String>>,
    ) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    self.arm_idr_reencode();
                }
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.core.captured_dimensions);
                    self.core.frame_interval = target_frame_interval(cfg.target_fps);
                    let previous_shape = self.core.last_pipeline_shape;
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let dimensions_changed = previous_shape.is_some_and(|prev| {
                        prev.width != next_shape.width || prev.height != next_shape.height
                    });
                    let color_format_changed = previous_shape.is_some_and(|prev| {
                        prev.chroma != next_shape.chroma
                            || prev.color_depth != next_shape.color_depth
                    });
                    self.core.last_pipeline_shape = Some(next_shape);
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("热重配编码器失败：{err}");
                        let codec = self.encoder.kind();
                        if let Some(failure) = self
                            .encoder_failure_tracker
                            .on_reconfigure_failure(codec, Instant::now())
                        {
                            warn!(
                                ?codec,
                                kind = failure.kind.as_str(),
                                "编码器热重配失败，上报可恢复事件供组合根重建/降级候选"
                            );
                            let _ = self.encoder_recovery.send_replace(Some(failure));
                        }
                    }
                    if dimensions_changed {
                        self.clear_still_frame();
                        self.arm_idr_reencode();
                    } else if color_format_changed {
                        self.core.still_pacing.on_reset();
                        self.counters.in_keepalive.store(false, Ordering::Release);
                        self.arm_idr_reencode();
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
                            capturer.as_mut(),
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
                            warn!("热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut self.pending_display_switch);
                    #[cfg(windows)]
                    {
                        self.missing_display_retries = 0;
                        self.missing_display_retry_since = None;
                    }
                    if let Err(err) = self.confirm_display_switch(display_id) {
                        warn!("切换采集显示器 #{display_id} 失败：{err}");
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
                    #[cfg(windows)]
                    {
                        self.missing_display_retries = 0;
                        self.missing_display_retry_since = None;
                    }
                    let previous_display_id = self.active_display_id;
                    #[cfg(windows)]
                    let previous_device_name = self
                        .capturer
                        .active_display_device_name()
                        .map(str::to_owned);
                    #[cfg(windows)]
                    let target_device_name =
                        crate::capture::win_dxgi_enum::resolve_canonical_device_name_for_id(
                            display_id,
                        );
                    let result = self.prepare_confirmed_display_switch(
                        display_id,
                        #[cfg(windows)]
                        target_device_name.as_deref(),
                    );
                    let pending = PendingDisplaySwitch {
                        command_id,
                        target_display_id: display_id,
                        #[cfg(windows)]
                        target_device_name,
                        #[cfg(windows)]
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
                                    return true;
                                }
                                if self.capture_lease_suspended {
                                    // 立即交还控制权给主循环的暂停等待分支，避免同批次继续触发采集或重配。
                                    return false;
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
                                error!(error = %err, "被控端恢复采集租约失败，发送致命退出通知并终止媒体线程");
                                let _ = ack.send(Err(err));
                                let _ = fatal_exit.send(Some(
                                    "被控端恢复屏幕采集失败，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                                        .to_owned(),
                                ));
                                return true;
                            }
                        }
                    }
                }
                HostPipelineCommand::Stop => return true,
            }
        }
        false
    }
}
