//! macOS 零拷贝采集线程控制指令排空（拆离自 `mac_vram_host.rs`）。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_application::AppError;
use tracing::{error, warn};

use super::{
    loop_main::MacCaptureLoopCtx,
    loop_state::{MacCaptureLoopState, apply_mac_cursor_capture_mode},
};
use crate::pipeline::{
    PendingDisplaySwitch, cancel_pending_display_switch,
    host_runner::HostPipelineCommand,
    mac_reconfigure::{MacReconfigurePlan, plan_mac_reconfigure},
    register_pending_display_switch,
};

/// 排空全部待处理控制命令；返回 `false` 表示收到 `Stop` 或命中权限拒绝需终止采集循环。
pub(super) fn drain_mac_commands(ctx: &mut MacCaptureLoopCtx, st: &mut MacCaptureLoopState) -> bool {
    while let Ok(cmd) = ctx.cmd_rx.try_recv() {
        match cmd {
            HostPipelineCommand::RequestIdr => {
                st.core.arm_idr();
                ctx.mailbox.request_idr();
            }
            HostPipelineCommand::Reconfigure(cfg) => {
                let req_dims = (cfg.width, cfg.height);
                let explicit_size_change = req_dims != st.raw_requested_dims;
                let desired = if explicit_size_change {
                    (cfg.width >= 2 && cfg.height >= 2).then_some(req_dims)
                } else {
                    ctx.capturer.desired_output_size()
                };
                let reconfigure_result = ctx.capturer.reconfigure_stream(
                    desired,
                    cfg.target_fps,
                    cfg.chroma,
                    cfg.color_depth,
                );
                if let Err(ref err) = reconfigure_result
                    && !matches!(err, AppError::PermissionDenied(_))
                {
                    warn!(
                        "更新 SCK 采集配置瞬态失败，保留已确认形状并继续应用码率与帧率：{err}"
                    );
                }
                let scaled_output = ctx.capturer.desired_output_size();
                match plan_mac_reconfigure(
                    reconfigure_result,
                    cfg,
                    st.core.last_pipeline_shape,
                    &st.active_cfg,
                    scaled_output,
                    st.core.captured_dimensions,
                ) {
                    MacReconfigurePlan::Fatal { message } => {
                        error!(error = %message, "macOS 零拷贝重配命中权限拒绝，终止媒体线程");
                        let _ = ctx.fatal_exit.send(Some(message));
                        return false;
                    }
                    MacReconfigurePlan::KeepShapeUpdateRate {
                        encoder_cfg,
                        frame_interval,
                    } => {
                        // 瞬态失败不推进 `raw_requested_dims` 与 `last_pipeline_shape`，后续相同尺寸变更仍可重试。
                        st.core.frame_interval = frame_interval;
                        st.active_cfg = encoder_cfg.clone();
                        ctx.mailbox.push_reconfigure(encoder_cfg);
                    }
                    MacReconfigurePlan::ApplyFull {
                        encoder_cfg,
                        frame_interval,
                        next_shape,
                        reset_still_cache,
                        request_idr,
                    } => {
                        st.raw_requested_dims = req_dims;
                        st.core.frame_interval = frame_interval;
                        st.core.last_pipeline_shape = Some(next_shape);
                        st.active_cfg = encoder_cfg.clone();
                        ctx.mailbox.push_reconfigure(encoder_cfg);
                        if reset_still_cache {
                            st.still_cache = None;
                        }
                        if request_idr {
                            st.core.still_pacing.on_reset();
                            st.core.arm_idr();
                            ctx.mailbox.request_idr();
                        }
                    }
                }
            }
            HostPipelineCommand::SetCursorCaptureMode {
                command_id,
                mode,
                reply,
            } => {
                let next_frame_seq = ctx.counters.next_frame_seq.load(Ordering::Acquire).max(1);
                let result = apply_mac_cursor_capture_mode(
                    &mut ctx.capturer,
                    &mut st.cursor_tracker,
                    &ctx.cursor_mailbox,
                    &ctx.cursor_mode,
                    mode,
                    next_frame_seq,
                );
                let response = match result {
                    Ok((previous, actual, epoch, recovering)) => {
                        if previous != actual || mode != actual || recovering {
                            st.begin_cursor_epoch(ctx, epoch);
                        }
                        Ok(actual)
                    }
                    Err(err) => {
                        warn!("macOS 热切换光标采集形态失败：{err}");
                        Err(err)
                    }
                };
                let _ = reply.try_send((command_id, response));
            }
            HostPipelineCommand::SwitchDisplay(display_id) => {
                cancel_pending_display_switch(&mut st.pending_display_switch);
                if let Err(err) = st.confirm_display_switch(ctx, display_id) {
                    warn!("macOS 零拷贝切屏 #{display_id} 失败：{err}");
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
                    ctx.counters.runtime_recovery_generation() != expected
                }) {
                    let _ = reply.try_send((
                        command_id,
                        Err(AppError::Conflict(
                            "运行期显示恢复已推进，跳过过期的自动纠偏切屏".to_owned(),
                        )),
                    ));
                    continue;
                }
                let previous_display_id = st.active_display_id;
                let result = st.prepare_confirmed_display_switch(ctx, display_id);
                let pending = PendingDisplaySwitch {
                    command_id,
                    target_display_id: display_id,
                    reply,
                    previous_display_id,
                    deadline,
                    cancelled,
                };
                register_pending_display_switch(
                    &mut st.pending_display_switch,
                    pending,
                    result,
                );
            }
            HostPipelineCommand::SuspendCaptureLease(ack)
            | HostPipelineCommand::ResumeCaptureLease(ack) => {
                // macOS SCK 零拷贝路径暂不通过 DXGI 独占租约热交接，直接幂等确认以免上层阻塞等待。
                let _ = ack.send(Ok(()));
            }
            HostPipelineCommand::Stop => return false,
        }
    }
    true
}
