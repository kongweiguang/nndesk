//! 被控端采集租约交接控制句柄与光标模式命令句柄（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_proto::CursorCaptureMode;
use nndesk_session_core::AppError;
use tokio::sync::watch;
use tracing::{debug, error, warn};

use super::{CURSOR_MODE_CONFIRM_TIMEOUT, HostPipelineCommand, wait_for_command_reply};
use crate::pipeline::cursor_mailbox::CursorModeControl;

/// 可复制的采集租约控制句柄：仅持有命令通道与停止标志，
/// 使热重建可在不持有运行器互斥锁跨越 `.await` 的前提下暂停或恢复旧采集租约。
#[derive(Clone)]
pub struct HostCaptureLeaseHandle {
    pub(super) runner_id: u64,
    pub(super) cmd_tx: Sender<HostPipelineCommand>,
    pub(super) stop_flag: Arc<AtomicBool>,
}

impl HostCaptureLeaseHandle {
    /// 返回创建句柄时所属运行器的全局唯一单调 ID。
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// 请求媒体线程释放独占采集租约（如 DXGI 输出复制句柄）并在 `timeout` 内等待确认。
    pub fn suspend_capture_lease(&self, timeout: Duration) -> Result<(), AppError> {
        send_capture_lease_command(
            &self.cmd_tx,
            &self.stop_flag,
            HostPipelineCommand::SuspendCaptureLease,
            timeout,
            "暂停采集租约",
        )
    }

    /// 在热重建失败或回滚时请求媒体线程恢复采集租约并在 `timeout` 内等待确认。
    pub fn resume_capture_lease(&self, timeout: Duration) -> Result<(), AppError> {
        send_capture_lease_command(
            &self.cmd_tx,
            &self.stop_flag,
            HostPipelineCommand::ResumeCaptureLease,
            timeout,
            "恢复采集租约",
        )
    }
}

/// 以有界截止时间发送采集租约控制指令并等待媒体线程同步确认，避免通道满或线程退出时无限等待。
/// 使用 `sync_channel(0)` 零缓冲交汇通道确保 `SuspendCaptureLease` 严格线性化：
/// 一旦调用方超时并丢弃接收端，媒体线程发送确认必定失败并立即自动恢复采集租约，杜绝静默永久挂起。
fn send_capture_lease_command(
    cmd_tx: &Sender<HostPipelineCommand>,
    stop_flag: &AtomicBool,
    make_cmd: impl FnOnce(std::sync::mpsc::SyncSender<Result<(), AppError>>) -> HostPipelineCommand,
    timeout: Duration,
    operation: &str,
) -> Result<(), AppError> {
    if stop_flag.load(Ordering::Acquire) {
        return Err(AppError::Cancelled(format!(
            "媒体线程已停止，无法{operation}"
        )));
    }
    let deadline = Instant::now() + timeout;
    let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(0);
    cmd_tx
        .send_timeout(
            make_cmd(ack_tx),
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(|err| match err {
            crossbeam_channel::SendTimeoutError::Timeout(_) => {
                AppError::Timeout(format!("下发{operation}指令超时"))
            }
            crossbeam_channel::SendTimeoutError::Disconnected(_) => {
                AppError::Cancelled(format!("媒体线程已退出，无法{operation}"))
            }
        })?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        drop(ack_rx);
        return Err(AppError::Timeout(format!("等待{operation}确认超时")));
    }
    match ack_rx.recv_timeout(remaining) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(AppError::Timeout(format!("等待{operation}确认超时")))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(AppError::Cancelled(format!(
            "媒体线程已退出，未收到{operation}确认"
        ))),
    }
}

/// 在交汇通道确认 `SuspendCaptureLease`：若调用方已超时丢弃接收端，则立即自动恢复租约而非进入假死暂停态。
/// 返回 `true` 表示恢复失败且已发送 `fatal_exit`，调用方必须立即终止媒体循环。
pub(crate) fn commit_suspend_capture_lease(
    ack: std::sync::mpsc::SyncSender<Result<(), AppError>>,
    capture_lease_suspended: &mut bool,
    fatal_exit: &watch::Sender<Option<String>>,
    mut resume_lease: impl FnMut() -> Result<(), AppError>,
    mut arm_idr: impl FnMut(),
) -> bool {
    if ack.send(Ok(())).is_ok() {
        *capture_lease_suspended = true;
        return false;
    }
    warn!("采集租约暂停确认接收端已断开（调用方超时或取消），立即恢复采集租约避免线程永久挂起");
    match resume_lease() {
        Ok(()) => {
            *capture_lease_suspended = false;
            arm_idr();
            false
        }
        Err(err) => {
            error!(error = %err, "放弃超时暂停后恢复采集租约失败，发送致命退出通知并终止媒体线程");
            let _ = fatal_exit.send(Some(
                "被控端恢复屏幕采集失败，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                    .to_owned(),
            ));
            true
        }
    }
}

/// 采集租约暂停期间的统一等待结果，确保通用循环与 VRAM 循环共享相同的停止与恢复语义。
pub(crate) enum LeaseWaitOutcome {
    Resumed,
    Stop,
    ResumeFailed,
}

/// 在采集租约已释放期间仅响应控制指令，绝不调用采集、触发编码恢复或发出虚假致命退出；
/// 恢复失败时同时回传错误并写入 `fatal_exit`，防止会话静默卡死在暂停态。
pub(crate) fn wait_while_lease_suspended(
    cmd_rx: &Receiver<HostPipelineCommand>,
    stop_flag: &AtomicBool,
    fatal_exit: &watch::Sender<Option<String>>,
    pending_idr: &AtomicBool,
    mut resume_lease: impl FnMut() -> Result<(), AppError>,
    mut arm_idr: impl FnMut(),
) -> LeaseWaitOutcome {
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return LeaseWaitOutcome::Stop;
        }
        match cmd_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(HostPipelineCommand::Stop) => return LeaseWaitOutcome::Stop,
            Ok(HostPipelineCommand::SuspendCaptureLease(ack)) => {
                let _ = ack.send(Ok(()));
            }
            Ok(HostPipelineCommand::ResumeCaptureLease(ack)) => match resume_lease() {
                Ok(()) => {
                    arm_idr();
                    let _ = ack.send(Ok(()));
                    return LeaseWaitOutcome::Resumed;
                }
                Err(err) => {
                    error!(error = %err, "被控端恢复采集租约失败，发送致命退出通知并终止媒体线程");
                    let _ = ack.send(Err(err));
                    let _ = fatal_exit.send(Some(
                        "被控端恢复屏幕采集失败，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                            .to_owned(),
                    ));
                    return LeaseWaitOutcome::ResumeFailed;
                }
            },
            Ok(HostPipelineCommand::RequestIdr) => {
                pending_idr.store(true, Ordering::Release);
                arm_idr();
            }
            Ok(HostPipelineCommand::Reconfigure(_)) | Ok(HostPipelineCommand::SwitchDisplay(_)) => {
                debug!("采集租约暂停期间忽略非恢复控制指令，避免误触采集或编码器恢复");
            }
            Ok(HostPipelineCommand::SwitchDisplayConfirmed {
                command_id, reply, ..
            }) => {
                let _ = reply.try_send((
                    command_id,
                    Err(AppError::InvalidState(
                        "采集租约暂停中，请稍后重试切屏".to_owned(),
                    )),
                ));
            }
            Ok(HostPipelineCommand::SetCursorCaptureMode {
                command_id, reply, ..
            }) => {
                let _ = reply.try_send((
                    command_id,
                    Err(AppError::InvalidState(
                        "采集租约暂停中，请稍后重试光标模式切换".to_owned(),
                    )),
                ));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if pending_idr.swap(false, Ordering::AcqRel) {
                    arm_idr();
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return LeaseWaitOutcome::Stop;
            }
        }
    }
}

/// 可复制的宿主光标命令句柄：只持有共享通道、命令序号与控制态，不借用运行器或宿主互斥锁。
/// 宿主对账可在短锁内复制句柄，释放锁后再执行最长 2000ms 的阻塞模式确认。
#[derive(Clone)]
pub struct HostCursorCommandHandle {
    pub(super) runner_id: u64,
    pub(super) cmd_tx: Sender<HostPipelineCommand>,
    pub(super) next_command_id: Arc<AtomicU64>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
}

impl HostCursorCommandHandle {
    /// 返回创建句柄时所属运行器的全局唯一单调 ID。
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// 读取采集线程已经确认应用的光标配置 `(revision, mode)`，不等待新帧编码。
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// 在采集线程内热切换光标形态，复用与运行器相同的 2000ms 期限和独立命令 ID 回复。
    /// 即使枚举相同也进入采集线程，确保 SCK 不确定隔离态仍可执行显式恢复。
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + CURSOR_MODE_CONFIRM_TIMEOUT;
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply: reply_tx,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| AppError::Media(format!("下发光标采集形态指令失败：{err}")))?;
        wait_for_command_reply(reply_rx, command_id, deadline, "光标采集形态")
    }
}
