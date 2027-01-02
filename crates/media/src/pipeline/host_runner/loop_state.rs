//! 通用被控端媒体循环状态机（复用 `HostMediaCore` 统一帧间隔、静帧保活、IDR 武装与代次状态）。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::sync::Mutex;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Instant,
};

use crossbeam_channel::Sender;
use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, EncodedFrame, ScreenCapturer, VideoEncoder},
};
use tokio::sync::watch;
#[cfg(windows)]
use tracing::warn;

use super::{HostBudgetGate, StartupValidationGate};
use crate::{
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_recovery::{EncoderFailureTracker, HostEncoderFailure},
        still_keepalive::{HostMediaCore, SharedHostCounters},
        still_refinement::StillRefinementLinkProbe,
    },
};

/// 切屏临时切至 GDI 后暂存的原采集器及其回滚重选标记。
#[cfg(windows)]
pub(super) struct PendingSwitchRollbackCapturer {
    pub(super) capturer: Box<dyn ScreenCapturer>,
    pub(super) backend_label: Option<&'static str>,
    pub(super) needs_reselect_previous: bool,
    pub(super) previous_device_name: Option<String>,
}

pub(super) struct HostLoopState {
    pub(super) startup_gate: Option<StartupValidationGate>,
    pub(super) startup_failures: u32,
    pub(super) capturer: Box<dyn ScreenCapturer>,
    pub(super) encoder: Box<dyn VideoEncoder>,
    pub(super) recycle_pool: Option<FrameBufferPool>,
    pub(super) encoded_tx: Sender<EncodedFrame>,
    pub(super) counters: Arc<SharedHostCounters>,
    /// 仅 Windows 运行期 GDI 降级需要写入共享后端标签，避免非 Windows 死字段。
    #[cfg(windows)]
    pub(super) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(super) active_display_id: u16,
    /// 最近一次已确认帧或显式切屏/恢复落地的 Windows `DeviceName`，用于识别同后端自发重编号。
    #[cfg(windows)]
    pub(super) active_display_device_name: Option<String>,
    pub(super) shared_active_display_id: Arc<AtomicU16>,
    pub(super) pending_display_switch: Option<PendingDisplaySwitch>,
    pub(super) budget_gate: HostBudgetGate,
    pub(super) frame_seq: u64,
    pub(super) encoded_scratch: Vec<u8>,
    pub(super) cursor_tracker: CursorStateTracker,
    pub(super) cursor_mailbox: Arc<CursorMailbox>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
    pub(super) core: HostMediaCore,
    pub(super) still_frame: Option<CapturedFrame>,
    pub(super) still_frame_cursor_epoch: u64,
    pub(super) still_refinement_enabled: Arc<AtomicBool>,
    pub(super) still_refinement_link_probe: Option<StillRefinementLinkProbe>,
    pub(super) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    pub(super) encoder_failure_tracker: EncoderFailureTracker,
    pub(super) output_starved_since: Option<Instant>,
    pub(super) accepted_without_output: u32,
    #[cfg(windows)]
    pub(super) missing_display_retries: u32,
    #[cfg(windows)]
    pub(super) missing_display_retry_since: Option<Instant>,
    #[cfg(windows)]
    pub(super) missing_display_fallback_used: bool,
    #[cfg(windows)]
    pub(super) pending_switch_rollback_capturer: Option<PendingSwitchRollbackCapturer>,
    pub(super) capture_lease_suspended: bool,
    /// 回滚恢复原显示器失败后置位，挂起采集输出直到后续显式切屏成功。
    pub(super) capture_suspended_after_rollback_failure: bool,
}

impl HostLoopState {
    /// 统一武装下一帧关键帧编码：请求编码器输出 IDR 并置位静帧缓存回补标志。
    pub(super) fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.core.arm_idr();
    }

    /// 回收旧静帧并复位细化/保活节拍；epoch 游标随缓存一并失效，防止跨迁移重用。
    pub(super) fn clear_still_frame(&mut self) {
        if let Some(prev) = self.still_frame.take()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(prev.data);
        }
        self.still_frame_cursor_epoch = 0;
        self.core.still_pacing.on_reset();
        self.core.still_refinement.on_reset(Instant::now());
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// 切换到新 epoch 后清空旧采样并禁止一切静帧合成，直到捕获线程取得真实新帧。
    pub(super) fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.core
            .begin_cursor_epoch(cursor_capture_epoch, Instant::now());
        self.clear_still_frame();
        self.arm_idr_reencode();
    }

    /// 复位切屏涉及的旧尺寸、静帧、光标与 IDR 状态，供确认、完成和回滚共同复用。
    pub(super) fn reset_display_switch_state(&mut self) {
        self.core.reset_display_switch(Instant::now());
        self.counters.clear_captured_dimensions();
        self.clear_still_frame();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// 校验回滚后采集器实际绑定的设备名是否与预期原设备一致，并返回采集器真实的选中显示器 ID。
    pub(super) fn validate_and_resolve_restored_display(
        &self,
        previous_display_id: u16,
        #[cfg(windows)] previous_device_name: Option<&str>,
    ) -> Result<u16, AppError> {
        #[cfg(windows)]
        if let (Some(expected), Some(actual)) = (
            previous_device_name
                .map(str::trim)
                .filter(|name| !name.is_empty()),
            self.capturer
                .active_display_device_name()
                .map(str::trim)
                .filter(|name| !name.is_empty()),
        ) && !expected.eq_ignore_ascii_case(actual)
        {
            return Err(AppError::InvalidState(format!(
                "回滚后实际显示器身份不匹配：期望 {expected}，实际 {actual}"
            )));
        }
        Ok(self
            .capturer
            .selected_display_id()
            .unwrap_or(previous_display_id))
    }

    /// 切屏回滚恢复原显示器失败时置位挂起标志、记录失活计数并复位切屏瞬态。
    #[cfg(windows)]
    pub(super) fn suspend_after_rollback_restore_failure(
        &mut self,
        previous_display_id: u16,
        context: &str,
        restore_err: &AppError,
    ) -> AppError {
        warn!(
            display_id = previous_display_id,
            context,
            error = %restore_err,
            "切屏回滚恢复原显示器失败，挂起采集等待后续显式切屏"
        );
        self.capture_suspended_after_rollback_failure = true;
        self.counters.record_capture_access_lost();
        self.reset_display_switch_state();
        AppError::InvalidState(format!(
            "{context}，且无法恢复原显示器 #{previous_display_id}：{restore_err}"
        ))
    }

    /// Windows 上只要存在有效目标设备名即强制按 `(display_id, device_name)` 精确切屏。
    pub(super) fn select_display_for_switch(
        &mut self,
        display_id: u16,
        #[cfg(windows)] target_device_name: Option<&str>,
    ) -> Result<(), AppError> {
        #[cfg(windows)]
        if let Some(name) = target_device_name.filter(|n| !n.trim().is_empty()) {
            return self.capturer.select_display_for_device(display_id, name);
        }
        self.capturer.select_display(display_id)
    }
}
