//! 被控端专用高优先级媒体管线线程（`HostMediaRunner`）：
//! 驱动 `ScreenCapturer` → `VideoEncoder` → 有界 `crossbeam-channel` 零阻塞桥接异步发送层，
//! 复用 `HostMediaCore` 统一帧间隔、静帧保活、IDR 武装与光标采集代次状态。
//!
//! @author kongweiguang

mod budget;
mod lease;
mod loop_cmds;
mod loop_encode;
mod loop_gdi;
mod loop_main;
mod loop_state;
mod loop_switch;
mod runner;
mod spawn;
#[cfg(all(test, windows))]
mod tests;
mod win_recovery;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame, ScreenCapturer, VideoEncoder},
};
use tokio::sync::watch;

pub use self::budget::{HostBudgetGate, HostBudgetGateCursor};
pub use self::lease::{HostCaptureLeaseHandle, HostCursorCommandHandle};
pub(crate) use self::lease::{
    LeaseWaitOutcome, commit_suspend_capture_lease, wait_while_lease_suspended,
};
pub(crate) use self::loop_main::run_host_loop;
pub use self::runner::HostMediaRunner;
#[cfg(windows)]
pub(crate) use self::win_recovery::{
    MISSING_DISPLAY_TRANSITION_POLL, is_degradable_dxgi_capture_failure,
    recover_runtime_gdi_with, should_reselect_previous_after_switch_error,
    should_retry_missing_display_transition,
};
#[cfg(all(test, windows))]
pub(crate) use self::win_recovery::{
    MAX_MISSING_DISPLAY_TRANSITION_RETRIES, MAX_MISSING_DISPLAY_TRANSITION_WINDOW,
};
use crate::{
    frame_pool::FrameBufferPool,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_recovery::HostEncoderFailure,
        still_keepalive::SharedHostCounters,
    },
};
pub use crate::pipeline::{HostMediaConfig, HostPipelineCommand, still_keepalive::HostMediaStats};
pub(crate) use crate::pipeline::still_keepalive::{
    EncoderPipelineShape, pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing,
    target_frame_interval,
};

/// 进程内单调递增的 runner 实例 ID，热替换后可为切屏重试建立独立预算。
static NEXT_HOST_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

/// 预分配全局单调递增的 `HostMediaRunner` 实例 ID，供工作线程启动前绑定 `SharedHostCounters`，
/// 防止线程抢先上报运行期显示恢复事件时携带 `0`。
pub(crate) fn allocate_host_runner_id() -> u64 {
    NEXT_HOST_RUNNER_ID.fetch_add(1, Ordering::Relaxed)
}

/// 光标模式控制命令的确认等待上限；采集线程卡死时控制面有界返回而非永久阻塞。
pub(crate) const CURSOR_MODE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);
/// 确认切屏与光标命令使用相同的有界控制面预算，Obj-C 内层等待另行收敛到 1500ms。
pub(crate) const DISPLAY_SWITCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);

/// 被控端媒体线程不可恢复退出时发送的可读原因接收端；正常关闭与热重建时线程直接退出而不写入原因。
pub type HostFatalExitReceiver = watch::Receiver<Option<String>>;
/// 运行期持续编码失败时的可恢复通知接收端；组合根据此更换编码候选而不是断开会话。
pub type HostEncoderRecoveryReceiver = watch::Receiver<Option<HostEncoderFailure>>;

/// `HostMediaRunner` 构造部件包：把通道、原子状态与线程句柄的归属一次性封口为可审计结构体。
pub(crate) struct HostRunnerParts {
    pub(crate) cmd_tx: Sender<HostPipelineCommand>,
    pub(crate) encoded_rx: Receiver<EncodedFrame>,
    pub(crate) cursor_rx: Receiver<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    /// 与运行器共享的极低预算暂停标志；采集线程无锁读取，控制线程可在队列拥塞时仍可靠切换。
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    /// 采集线程根据确认切屏和真实帧发布的实际显示器 ID，供主屏白名单确认使用。
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit_rx: HostFatalExitReceiver,
    pub(crate) encoder_recovery_rx: HostEncoderRecoveryReceiver,
    pub(crate) join_handle: JoinHandle<()>,
}

pub(crate) struct StartupValidationGate {
    pub(crate) ready_tx: std::sync::mpsc::SyncSender<Result<Option<&'static str>, AppError>>,
    pub(crate) deadline: Instant,
    pub(crate) backend_label: Option<&'static str>,
}

pub(crate) struct HostLoopContext {
    pub(crate) startup_gate: Option<StartupValidationGate>,
    pub(crate) capturer: Box<dyn ScreenCapturer>,
    pub(crate) encoder: Box<dyn VideoEncoder>,
    pub(crate) config: HostMediaConfig,
    pub(crate) recycle_pool: Option<FrameBufferPool>,
    pub(crate) cmd_rx: Receiver<HostPipelineCommand>,
    pub(crate) encoded_tx: Sender<EncodedFrame>,
    pub(crate) cursor_tx: Sender<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    /// 运行期 DXGI→GDI 降级时需同步更新共享后端标签，因此只在 Windows 主循环中持有。
    #[cfg(windows)]
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit: watch::Sender<Option<String>>,
    pub(crate) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    /// DXGI→GDI 回落等后端迁移必须等待新 epoch 的真实采集帧，禁止合成或旧静帧补位。
    pub(crate) require_fresh_cursor_frame: bool,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
}

/// 在调用方放弃确认等待时置位共享取消标志，防止晚到帧把未确认显示器提交给路由层。
pub(super) struct DisplaySwitchCancellationGuard {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl DisplaySwitchCancellationGuard {
    /// 创建默认武装的取消守卫；成功确认后必须显式解除。
    pub(super) fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            armed: true,
        }
    }

    /// 确认成功后解除守卫，避免回复接收器正常析构触发回滚。
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DisplaySwitchCancellationGuard {
    /// 超时、错误或 panic 离开时保留终态取消信号，供媒体线程回滚。
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// 在单个命令的绝对截止时间内接收并核对回复 ID，超时或通道关闭均转化为明确的应用错误。
pub(super) fn wait_for_command_reply<T>(
    reply_rx: Receiver<(u64, Result<T, AppError>)>,
    command_id: u64,
    deadline: Instant,
    operation: &str,
) -> Result<T, AppError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AppError::Timeout(format!(
            "等待{operation}确认超时（2000ms）"
        )));
    }
    match reply_rx.recv_timeout(remaining) {
        Ok((reply_id, result)) if reply_id == command_id => result,
        Ok((reply_id, _)) => Err(AppError::Internal(format!(
            "{operation}回复命令 ID 不匹配：期待 {command_id}，实际 {reply_id}"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(AppError::Timeout(format!(
            "等待{operation}确认超时（2000ms）"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Cancelled(
            format!("媒体线程已停止，无法确认{operation}"),
        )),
    }
}

/// 检查 `select_display` 成功后的目标是否仍存在于采集器拓扑中。
/// 空列表无法反证目标，按既有语义放行；查询失败则返回错误，由调用方 fail-closed 保留旧 ID。
pub(crate) fn capturer_display_confirmed(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
) -> Result<bool, AppError> {
    let displays = capturer.displays()?;
    Ok(displays.is_empty() || displays.iter().any(|display| display.id == display_id))
}
