//! Windows VRAM 零拷贝被控端循环状态机（复用 `HostMediaCore` 统一帧间隔、静帧保活、IDR 武装与代次状态）。
//!
//! @author kongweiguang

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
    ports::media::{CursorInfo, EncodedFrame, ScreenCapturer},
};
use tokio::sync::watch;
use tracing::warn;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::{
    capture::{win_dxgi::DxgiScreenCapturer, win_gdi::WinGdiScreenCapturer},
    codec::win_mf_enc_vram::VramEncoderBackend,
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl, dispatch_cursor_observation},
        host_recovery::HostEncoderFailure,
        host_runner::{HostBudgetGate, is_degradable_dxgi_capture_failure},
        is_pending_display_switch_expired, should_accept_confirmed_display_frame,
        still_keepalive::{HostMediaCore, SharedHostCounters},
        still_refinement::StillRefinementLinkProbe,
    },
};

/// VRAM 显式切屏交接至 CPU GDI 管线的完整载荷（装箱以保持 `VramDrainOutcome` 轻量）。
pub(crate) struct VramGdiHandoff {
    pub(crate) gdi: WinGdiScreenCapturer,
    pub(crate) pool: FrameBufferPool,
    pub(crate) target_display_id: u16,
    pub(crate) previous_display_id: u16,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
}

/// VRAM 控制命令排空结果：支持原地继续、终止线程，或将显式切屏精确切换至 CPU GDI 管线交接。
pub(crate) enum VramDrainOutcome {
    Continue,
    Stop,
    HandoffToCpuGdi(Box<VramGdiHandoff>),
}

pub(crate) struct StillFrameCache {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) display_id: u16,
    pub(crate) cursor_capture_epoch: u64,
}

pub(crate) struct VramLoopState {
    pub(crate) capturer: DxgiScreenCapturer,
    pub(crate) encoder: VramEncoderBackend,
    pub(crate) encoded_tx: Sender<EncodedFrame>,
    pub(crate) counters: Arc<SharedHostCounters>,
    /// 最后真实 GPU 帧确认的共享显示器 ID，也是超时回滚的目标。
    pub(crate) active_display_id: Arc<AtomicU16>,
    /// 最近一次已确认帧或显式切屏/恢复落地的 Windows `DeviceName`，用于识别 VRAM 同后端自发重编号。
    pub(crate) active_display_device_name: Option<String>,
    pub(crate) budget_gate: HostBudgetGate,
    pub(crate) frame_seq: u64,
    pub(crate) encoded_scratch: Vec<u8>,
    pub(crate) cursor_tracker: CursorStateTracker,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
    pub(crate) core: HostMediaCore,
    pub(crate) still_cache: Option<StillFrameCache>,
    pub(crate) still_refinement_enabled: Arc<AtomicBool>,
    pub(crate) still_refinement_link_probe: Option<StillRefinementLinkProbe>,
    pub(crate) consecutive_encode_errors: u32,
    pub(crate) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    /// 当前连续故障周期是否已消费过一次“原地重置会话”机会；再次失败即上报跨候选恢复。
    pub(crate) hardware_reset_used: bool,
    /// 静默输出饥饿起始时刻与已接受输入计数；有真实输出立即清零。
    pub(crate) output_starved_since: Option<Instant>,
    pub(crate) accepted_without_output: u32,
    /// 拓扑切换宽限期内连续 `AppError::NotFound` 的重试计数、起始时刻与单次兜底切屏消费标志。
    pub(crate) missing_display_retries: u32,
    pub(crate) missing_display_retry_since: Option<Instant>,
    pub(crate) missing_display_fallback_used: bool,
    pub(crate) capture_lease_suspended: bool,
    /// 回滚恢复原显示器失败后置位，挂起采集输出直到后续显式切屏成功。
    pub(crate) capture_suspended_after_rollback_failure: bool,
}

/// VRAM 确认切屏回滚后的纯状态转移结果，便于在无 DXGI 实机的环境下单元测试 fail-safe 不变量。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VramRollbackOutcome {
    Restored {
        display_id: u16,
    },
    Suspended {
        previous_display_id: u16,
        error: String,
    },
}

/// 执行 VRAM 切屏回滚的状态转移决策：仅在 `restore_result` 为 `Ok(actual_restored_id)` 时发布真实恢复 ID
/// 并保持采集运行；任何恢复或身份校验错误都置位挂起标志且绝不覆写 `active_display_id` 或声称“已恢复显示器”。
pub(crate) fn apply_vram_rollback_outcome(
    restore_result: Result<u16, AppError>,
    previous_display_id: u16,
    active_display_id: &AtomicU16,
    capture_suspended_after_rollback_failure: &mut bool,
    notify_caller: bool,
) -> (VramRollbackOutcome, Option<AppError>) {
    match restore_result {
        Ok(actual_restored_id) => {
            *capture_suspended_after_rollback_failure = false;
            active_display_id.store(actual_restored_id, Ordering::Release);
            let err = notify_caller.then(|| {
                AppError::Timeout(format!("确认切屏超时，已恢复显示器 #{actual_restored_id}"))
            });
            (
                VramRollbackOutcome::Restored {
                    display_id: actual_restored_id,
                },
                err,
            )
        }
        Err(restore_err) => {
            *capture_suspended_after_rollback_failure = true;
            let err = notify_caller.then(|| {
                AppError::InvalidState(format!(
                    "确认切屏回滚失败，无法恢复原显示器 #{previous_display_id}：{restore_err}"
                ))
            });
            (
                VramRollbackOutcome::Suspended {
                    previous_display_id,
                    error: restore_err.to_string(),
                },
                err,
            )
        }
    }
}

impl VramLoopState {
    /// 清空静帧缓存纹理与静态保活节拍状态，防止跨设备、切屏或 epoch 后复用失效纹理。
    pub(crate) fn clear_still_cache(&mut self) {
        self.still_cache = None;
        self.core.still_pacing.on_reset();
        self.core.still_refinement.on_reset(Instant::now());
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// 进入新采集 epoch 时清空 GPU 静帧并阻塞所有静止补编，直到真实新帧到达。
    pub(crate) fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.core
            .begin_cursor_epoch(cursor_capture_epoch, Instant::now());
        self.clear_still_cache();
        self.arm_idr_reencode();
    }

    /// 复位 VRAM 切屏涉及的旧尺寸、纹理、光标与 IDR 状态。
    pub(crate) fn reset_display_switch_state(&mut self) {
        self.core.reset_display_switch(Instant::now());
        self.counters.clear_captured_dimensions();
        self.clear_still_cache();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// 确认 VRAM 切屏并复位旧光标与纹理状态，返回采集器实际选中的显示器 ID。
    pub(crate) fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.capture_suspended_after_rollback_failure = false;
        let actual = self.capturer.selected_display_info().id;
        self.active_display_device_name = self
            .capturer
            .active_display_device_name()
            .map(str::to_owned);
        self.reset_display_switch_state();
        Ok(actual)
    }

    /// 受确认切屏只选择并复位，实际 ID 留待首个真实 GPU 帧确认。
    pub(super) fn prepare_confirmed_display_switch(
        &mut self,
        display_id: u16,
    ) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.capture_suspended_after_rollback_failure = false;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// 显式切屏遇可降级 DXGI 错误时仅按锁存的精确 `target_device_name` 构造目标 GDI 采集器；
    /// 严禁调用 `WinGdiScreenCapturer::new(Some(display_id), ...)` 或 `None`/主屏。
    pub(super) fn try_exact_target_gdi_for_switch(
        &self,
        display_id: u16,
        target_device_name: Option<&str>,
        dxgi_err: &AppError,
    ) -> Option<(WinGdiScreenCapturer, FrameBufferPool)> {
        if !is_degradable_dxgi_capture_failure(dxgi_err) {
            return None;
        }
        let Some(name) = target_device_name.filter(|n| !n.trim().is_empty()) else {
            warn!(
                display_id,
                dxgi_error = %dxgi_err,
                "VRAM 显式切屏缺少目标设备名，拒绝回落按数字 ID 或主屏构造 GDI 采集器"
            );
            return None;
        };
        let pool = FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES);
        match WinGdiScreenCapturer::new_for_device(display_id, name, pool.clone()) {
            Ok(gdi) => Some((gdi, pool)),
            Err(gdi_err) => {
                warn!(
                    display_id,
                    device_name = name,
                    dxgi_error = %dxgi_err,
                    gdi_error = %gdi_err,
                    "VRAM 显式切屏回退精确目标 GDI 采集器失败（严禁回落主屏）"
                );
                None
            }
        }
    }

    /// 按原设备名身份恢复先前显示器并校验实际绑定设备名一致，返回重编号后的真实 `display_id`。
    pub(super) fn restore_previous_display(
        &mut self,
        previous_display_id: u16,
        previous_device_name: Option<&str>,
    ) -> Result<u16, AppError> {
        let expected = previous_device_name
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = expected {
            self.capturer
                .select_display_for_device(previous_display_id, name)?;
        } else {
            self.capturer.select_display(previous_display_id)?;
        }
        if let (Some(expected_name), Some(actual_name)) = (
            expected,
            self.capturer
                .active_display_device_name()
                .map(str::trim)
                .filter(|name| !name.is_empty()),
        ) && !expected_name.eq_ignore_ascii_case(actual_name)
        {
            return Err(AppError::InvalidState(format!(
                "回滚后实际显示器身份不匹配：期望 {expected_name}，实际 {actual_name}"
            )));
        }
        Ok(self.capturer.selected_display_info().id)
    }

    /// 超时或回复失败时按设备名身份恢复上次真实确认的显示器及共享路由 ID；
    /// 恢复或身份校验失败时挂起采集且绝不覆写共享 ID。
    fn rollback_display_switch(&mut self, pending: PendingDisplaySwitch, notify_caller: bool) {
        let previous_display_id = pending.previous_display_id;
        let restore_result = self
            .restore_previous_display(previous_display_id, pending.previous_device_name.as_deref());
        let (outcome, reply_err) = apply_vram_rollback_outcome(
            restore_result,
            previous_display_id,
            &self.active_display_id,
            &mut self.capture_suspended_after_rollback_failure,
            notify_caller,
        );
        match outcome {
            VramRollbackOutcome::Restored { .. } => {
                self.active_display_device_name = self
                    .capturer
                    .active_display_device_name()
                    .map(str::to_owned);
            }
            VramRollbackOutcome::Suspended { error, .. } => {
                warn!(
                    display_id = previous_display_id,
                    error = %error,
                    "VRAM 确认切屏回滚时恢复旧采集显示器失败，挂起采集等待后续显式切屏"
                );
                self.counters.record_capture_access_lost();
            }
        }
        self.reset_display_switch_state();
        if let Some(err) = reply_err {
            let _ = pending.reply.try_send((pending.command_id, Err(err)));
        }
    }

    /// 每轮迭代检查取消与期限，过期时恢复旧显示器并跳过本轮采集。
    pub(crate) fn rollback_expired_display_switch(&mut self) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return false;
        };
        if !is_pending_display_switch_expired(&pending) {
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.rollback_display_switch(pending, true);
        true
    }

    /// 真实 GPU 帧提交前再次检查终态与捕获身份；A → B 期间捕获到旧屏 A 时拒绝确认并继续等待。
    pub(crate) fn complete_confirmed_display_switch(&mut self, actual_display_id: u16) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(pending, true);
            return false;
        }
        if !should_accept_confirmed_display_frame(
            &pending,
            actual_display_id,
            self.capturer.active_display_device_name(),
        ) {
            warn!(
                target_display_id = pending.target_display_id,
                previous_display_id = pending.previous_display_id,
                captured_display_id = actual_display_id,
                "VRAM 确认切屏等待首帧期间收到旧显示器帧，拒绝误确认并继续等待目标帧"
            );
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.counters
            .clear_runtime_display_recovery_and_store_active_display(
                &self.active_display_id,
                actual_display_id,
            );
        self.active_display_device_name = self
            .capturer
            .active_display_device_name()
            .map(str::to_owned);
        self.reset_display_switch_state();
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(pending, false);
            return false;
        }
        true
    }

    /// 返回静帧期光标归一化所需尺寸，没有真实帧时保守使用 1×1 触发坐标夹紧。
    pub(crate) fn cursor_frame_dimensions(&self) -> (u32, u32) {
        self.core.captured_dimensions.unwrap_or_else(|| {
            self.core
                .last_pipeline_shape
                .map_or((1, 1), |shape| (shape.width, shape.height))
        })
    }

    /// 先发布无损最新状态，再兼容旧版有界通道；调用方必须传入该观察所属真实帧尺寸。
    pub(crate) fn emit_cursor(
        &mut self,
        cursor: Option<CursorInfo>,
        cursor_tx: &Sender<CursorInfo>,
        frame_width: u32,
        frame_height: u32,
    ) {
        if let Some(info) = cursor {
            dispatch_cursor_observation(
                &self.cursor_mailbox,
                &mut self.cursor_tracker,
                cursor_tx,
                info,
                frame_width,
                frame_height,
                self.cursor_mode.mode(),
            );
        }
    }

    /// 标记编码器下一帧强制输出 IDR 并武装静帧缓存重编回补标志。
    pub(crate) fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.core.arm_idr();
    }
}
