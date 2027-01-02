//! Windows 运行期 DXGI 采集故障透明重建 GDI 恢复逻辑（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::sync::atomic::Ordering;

use nndesk_core::AppError;
#[cfg(windows)]
use nndesk_core::ports::media::ScreenCapturer;
#[cfg(windows)]
use nndesk_proto::CursorCaptureMode;
#[cfg(windows)]
use tracing::warn;

use super::loop_state::HostLoopState;
#[cfg(windows)]
use super::{
    is_degradable_dxgi_capture_failure, loop_state::PendingSwitchRollbackCapturer,
    recover_runtime_gdi_with,
};
#[cfg(windows)]
use crate::frame_pool::FrameBufferPool;

impl HostLoopState {
    /// 采集运行期遇到不可恢复的 DXGI/D3D11 失败时，在 Windows 上透明重建 GDI 采集器并保留当前编码线程；
    /// 若存在未决切屏 A → B，优先按目标锁存设备名精确恢复 B；若目标恢复失败，必须先回滚并向 B 返回错误。
    #[cfg(windows)]
    pub(super) fn recover_capture_failure_to_gdi(&mut self, err: &AppError) -> bool {
        if self.capturer.backend_label() == Some("GDI") {
            return false;
        }
        if !is_degradable_dxgi_capture_failure(err) {
            return false;
        }
        let pool = self.recycle_pool.clone().unwrap_or_else(|| {
            FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES)
        });
        if let Some(pending) = self.pending_display_switch.take() {
            let pending_target_id = pending.target_display_id;
            let pending_prev_id = pending.previous_display_id;
            let target_gdi_res = match pending
                .target_device_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
            {
                Some(name) => crate::capture::win_gdi::WinGdiScreenCapturer::new_for_device(
                    pending_target_id,
                    name,
                    pool.clone(),
                ),
                None => Err(AppError::NotFound(format!(
                    "切屏目标显示器 #{pending_target_id} 缺少有效设备名，拒绝回落原显示器"
                ))),
            };
            match target_gdi_res {
                Ok(capturer) => {
                    let prev_label = *self
                        .capture_backend_label
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let prev_device_name = pending.previous_device_name.clone().or_else(|| {
                        self.capturer
                            .active_display_device_name()
                            .map(str::to_owned)
                    });
                    let prev_cap = std::mem::replace(&mut self.capturer, Box::new(capturer));
                    if self.pending_switch_rollback_capturer.is_none() {
                        self.pending_switch_rollback_capturer =
                            Some(PendingSwitchRollbackCapturer {
                                capturer: prev_cap,
                                backend_label: prev_label,
                                needs_reselect_previous: true,
                                previous_device_name: prev_device_name,
                            });
                    }
                    self.pending_display_switch = Some(pending);
                    self.reset_display_switch_state();
                    warn!(
                        target_display_id = pending_target_id,
                        previous_display_id = pending_prev_id,
                        error = %err,
                        "切屏等待首帧期间 DXGI 采集失败，已精确切换至目标 GDI 采集器继续等待首帧确认"
                    );
                    return true;
                }
                Err(target_err) => {
                    warn!(
                        target_display_id = pending_target_id,
                        previous_display_id = pending_prev_id,
                        dxgi_error = %err,
                        target_error = %target_err,
                        "切屏等待首帧期间目标 GDI 恢复失败，先回滚未决切屏再尝试恢复原显示器"
                    );
                    self.rollback_display_switch_inner(pending, false, Some(target_err));
                    if self.capture_suspended_after_rollback_failure
                        || self.capturer.backend_label() == Some("GDI")
                    {
                        return true;
                    }
                }
            }
        }
        let published_display_id = self.shared_active_display_id.load(Ordering::Acquire);
        let previous_display_id = self.active_display_id;
        let current_device_name = self
            .capturer
            .active_display_device_name()
            .map(str::to_owned);
        match recover_runtime_gdi_with(
            previous_display_id,
            current_device_name.as_deref(),
            |id, name| {
                crate::capture::win_gdi::WinGdiScreenCapturer::new_for_device(
                    id,
                    name,
                    pool.clone(),
                )
            },
            |id| crate::capture::win_gdi::WinGdiScreenCapturer::new(Some(id), pool.clone()),
        ) {
            Ok(capturer) => {
                let matched_id = capturer.selected_display_id();
                let previous_device_name = self
                    .active_display_device_name
                    .as_deref()
                    .or(current_device_name.as_deref());
                let actual_gdi_device_name = capturer.active_display_device_name();
                let _ = crate::pipeline::publish_gdi_recovery_handoff(
                    &self.counters,
                    &self.shared_active_display_id,
                    published_display_id,
                    matched_id,
                    previous_device_name,
                    actual_gdi_device_name,
                );
                let recovered_device_name = actual_gdi_device_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.active_display_id = matched_id;
                self.active_display_device_name = recovered_device_name;
                self.capturer = Box::new(capturer);
                *self
                    .capture_backend_label
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
                self.core.captured_dimensions = None;
                self.counters.clear_captured_dimensions();
                self.cursor_tracker.reset();
                self.cursor_mailbox.reset();
                let epoch = self.cursor_mode.commit_forced_transition(
                    CursorCaptureMode::Excluded,
                    self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
                );
                self.begin_cursor_epoch(epoch);
                warn!(
                    previous_display_id,
                    display_id = matched_id,
                    device_name = ?current_device_name,
                    error = %err,
                    "被控端 DXGI 采集发生不可恢复错误，运行期已透明重建为 Windows GDI 采集器"
                );
                true
            }
            Err(gdi_err) => {
                warn!(
                    previous_display_id,
                    device_name = ?current_device_name,
                    error = %gdi_err,
                    "运行期重建 Windows GDI 采集器失败"
                );
                false
            }
        }
    }

    #[cfg(not(windows))]
    pub(super) fn recover_capture_failure_to_gdi(&mut self, _err: &AppError) -> bool {
        false
    }
}
