//! `HostMediaRunner` 公开句柄与生命周期控制接口（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_proto::CursorCaptureMode;
use nndesk_session_core::{
    AppError, ShutdownDeadline,
    ports::media::{CursorInfo, EncodedFrame, EncoderConfig},
};
use tokio::sync::watch;

use super::{
    DISPLAY_SWITCH_CONFIRM_TIMEOUT, DisplaySwitchCancellationGuard, HostBudgetGate,
    HostCaptureLeaseHandle, HostCursorCommandHandle, HostEncoderRecoveryReceiver,
    HostFatalExitReceiver, HostMediaStats, HostPipelineCommand, HostRunnerParts,
    allocate_host_runner_id, wait_for_command_reply,
};
use crate::pipeline::{
    cursor_mailbox::{CursorBoundaryFeed, CursorCaptureBoundary, CursorMailbox, CursorModeControl},
    join_with_deadline,
    still_keepalive::SharedHostCounters,
};

/// 被控端独立 OS 线程媒体管线运行器。
pub struct HostMediaRunner {
    pub(super) runner_id: u64,
    pub(super) cmd_tx: Sender<HostPipelineCommand>,
    pub(super) encoded_rx: Receiver<EncodedFrame>,
    pub(super) cursor_rx: Receiver<CursorInfo>,
    pub(super) cursor_mailbox: Arc<CursorMailbox>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
    pub(super) next_command_id: Arc<AtomicU64>,
    pub(super) stop_flag: Arc<AtomicBool>,
    /// 无锁合并的待发 IDR 标志：命令通道满或被阻塞时仍保证 100% 送达下一轮采集/编码迭代。
    pub(super) pending_idr: Arc<AtomicBool>,
    pub(super) budget_paused: Arc<AtomicBool>,
    pub(super) budget_generation: Arc<AtomicU64>,
    pub(super) min_active_seq: Arc<AtomicU64>,
    /// 采集线程根据确认切屏和真实帧更新的实际显示器 ID。
    pub(super) active_display_id: Arc<AtomicU16>,
    pub(super) counters: Arc<SharedHostCounters>,
    /// 采集线程与 `HostMediaRunner` 共享的后端标签槽，运行期 DXGI 降级 GDI 后必须同步更新。
    pub(super) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    /// 不可恢复采集错误原因接收端，供宿主会话层立即向主控端发送 `SessionClosing`。
    pub(super) fatal_exit_rx: HostFatalExitReceiver,
    pub(super) encoder_recovery_rx: HostEncoderRecoveryReceiver,
    pub(super) join_handle: Option<JoinHandle<()>>,
}

impl HostMediaRunner {
    /// 将同一次启动产生的通道、原子标志和线程句柄组装为运行器，统一后续停止与 Drop 路径。
    pub(crate) fn from_parts(parts: HostRunnerParts) -> Self {
        let existing_id = parts.counters.runner_instance_id();
        let runner_id = if existing_id != 0 {
            existing_id
        } else {
            let allocated = allocate_host_runner_id();
            parts.counters.set_runner_instance_id(allocated);
            allocated
        };
        Self {
            runner_id,
            cmd_tx: parts.cmd_tx,
            encoded_rx: parts.encoded_rx,
            cursor_rx: parts.cursor_rx,
            cursor_mailbox: parts.cursor_mailbox,
            cursor_mode: parts.cursor_mode,
            next_command_id: Arc::new(AtomicU64::new(1)),
            stop_flag: parts.stop_flag,
            pending_idr: parts.pending_idr,
            budget_paused: parts.budget_paused,
            budget_generation: parts.budget_generation,
            min_active_seq: parts.min_active_seq,
            active_display_id: parts.active_display_id,
            counters: parts.counters,
            capture_backend_label: parts.capture_backend_label,
            fatal_exit_rx: parts.fatal_exit_rx,
            encoder_recovery_rx: parts.encoder_recovery_rx,
            join_handle: Some(parts.join_handle),
        }
    }

    /// 返回采集线程当前实际生效的屏幕采集后端短标签（如 `"DXGI"` / `"GDI"`）。
    pub fn capture_backend_label(&self) -> Option<&'static str> {
        *self
            .capture_backend_label
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 返回媒体线程因不可恢复采集错误退出时写入可读原因的通知接收端。
    pub fn fatal_exit_receiver(&self) -> HostFatalExitReceiver {
        self.fatal_exit_rx.clone()
    }

    /// 返回运行期持续编码失败时的可恢复通知接收端。
    pub fn encoder_recovery_receiver(&self) -> HostEncoderRecoveryReceiver {
        self.encoder_recovery_rx.clone()
    }

    /// 返回零阻塞读取编码帧的 `crossbeam-channel` 接收端。
    pub fn encoded_receiver(&self) -> &Receiver<EncodedFrame> {
        &self.encoded_rx
    }

    /// 返回去重后的光标增量事件接收端。
    pub fn cursor_receiver(&self) -> &Receiver<CursorInfo> {
        &self.cursor_rx
    }

    /// 克隆无损最新状态邮箱。
    pub fn cursor_mailbox(&self) -> Arc<CursorMailbox> {
        Arc::clone(&self.cursor_mailbox)
    }

    /// 返回采集线程最近确认的真实光标采集形态。
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_mode.mode()
    }

    /// 返回同步无损边界 FIFO。
    pub fn cursor_boundary_feed(&self) -> CursorBoundaryFeed {
        self.cursor_mode.boundary_feed()
    }

    /// 订阅真实编码投递确认的光标表示边界。
    pub fn cursor_capture_boundary_rx(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_mode.boundary_receiver()
    }

    /// 兼容过渡期的 watch 接收器别名。
    pub fn cursor_boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_capture_boundary_rx()
    }

    /// 返回采集线程已经应用的平台配置 `(revision, mode)`。
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// 兼容旧宿主迁移的预编码暂存序号。
    pub fn cursor_capture_mode_effective_frame_seq(&self) -> u64 {
        self.cursor_mode.effective_frame_seq()
    }

    /// 返回模式确认修订号。
    pub fn cursor_capture_mode_revision(&self) -> u64 {
        self.cursor_mode.revision()
    }

    /// 在采集线程内热切换光标形态，最长等待 2000ms。
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        self.cursor_command_handle().set_cursor_capture_mode(mode)
    }

    /// 返回可克隆的光标命令句柄。
    pub fn cursor_command_handle(&self) -> HostCursorCommandHandle {
        HostCursorCommandHandle {
            runner_id: self.runner_id,
            cmd_tx: self.cmd_tx.clone(),
            next_command_id: Arc::clone(&self.next_command_id),
            cursor_mode: Arc::clone(&self.cursor_mode),
        }
    }

    /// 返回可克隆的采集租约控制句柄。
    pub fn capture_lease_handle(&self) -> HostCaptureLeaseHandle {
        HostCaptureLeaseHandle {
            runner_id: self.runner_id,
            cmd_tx: self.cmd_tx.clone(),
            stop_flag: Arc::clone(&self.stop_flag),
        }
    }

    /// 临时暂停采集租约以便替代管线独占同屏初始化。
    pub fn suspend_capture_lease(&self, timeout: Duration) -> Result<(), AppError> {
        self.capture_lease_handle().suspend_capture_lease(timeout)
    }

    /// 恢复此前暂停的采集租约。
    pub fn resume_capture_lease(&self, timeout: Duration) -> Result<(), AppError> {
        self.capture_lease_handle().resume_capture_lease(timeout)
    }

    /// 只在初次挂载使用，返回已通过首帧独立解码验证的启动光标请求。
    pub fn validated_startup_request(&self) -> Option<CursorCaptureMode> {
        self.cursor_mode
            .validated_startup_request
            .filter(|_| self.cursor_capture_mode_revision() == 0)
    }

    /// 非阻塞请求下一帧立即输出带内联参数集的 IDR 关键帧。
    pub fn request_idr(&self) {
        self.pending_idr.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::RequestIdr);
    }

    /// 以短锁串行化暂停或恢复预算内采集编码。
    pub fn set_budget_paused(&self, paused: bool) {
        let gate = self.budget_gate();
        gate.set_paused(paused, || self.next_frame_seq(), || self.request_idr());
    }

    /// 返回当前是否因连接预算不足而暂停采集编码。
    pub fn is_budget_paused(&self) -> bool {
        self.budget_paused.load(Ordering::Acquire)
    }

    /// 克隆共享暂停标志。
    pub fn budget_paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.budget_paused)
    }

    /// 克隆完整预算门控。
    pub fn budget_gate(&self) -> HostBudgetGate {
        HostBudgetGate {
            paused: Arc::clone(&self.budget_paused),
            generation: Arc::clone(&self.budget_generation),
            min_active_seq: Arc::clone(&self.min_active_seq),
        }
    }

    /// 非阻塞热重配编码器码率、帧率或分辨率。
    pub fn reconfigure(&self, cfg: EncoderConfig) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::Reconfigure(cfg))
            .map_err(|err| AppError::Media(format!("下发编码器重配指令失败：{err}")))
    }

    /// 返回从 1 开始分配的全局单调 runner ID。
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// 兼容旧调用方的 ID 别名。
    pub fn instance_id(&self) -> u64 {
        self.runner_id()
    }

    /// 返回采集线程最近真实帧确认的显示器 ID。
    pub fn active_display_id(&self) -> u16 {
        self.active_display_id.load(Ordering::Acquire)
    }

    /// 非阻塞切换目标采集显示器，并自动触发下一帧 IDR 同步。
    pub fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::SwitchDisplay(display_id))
            .map_err(|err| AppError::Media(format!("下发切屏指令失败：{err}")))
    }

    /// 等待首个真实采集帧确认切屏并返回该帧的实际显示器 ID（最长 2000ms）。
    pub fn switch_display_confirmed(&self, display_id: u16) -> Result<u16, AppError> {
        self.switch_display_confirmed_inner(display_id, DISPLAY_SWITCH_CONFIRM_TIMEOUT, None)
    }

    /// 携带运行期显示恢复代次围栏的确认切屏入口。
    pub fn switch_display_confirmed_if_recovery_gen(
        &self,
        display_id: u16,
        expected_recovery_generation: u64,
    ) -> Result<u16, AppError> {
        self.switch_display_confirmed_inner(
            display_id,
            DISPLAY_SWITCH_CONFIRM_TIMEOUT,
            Some(expected_recovery_generation),
        )
    }

    /// 在调用方指定期限内确认切屏；超时或提前返回会取消媒体侧等待并回滚。
    pub fn switch_display_confirmed_with_timeout(
        &self,
        display_id: u16,
        timeout: Duration,
    ) -> Result<u16, AppError> {
        self.switch_display_confirmed_inner(display_id, timeout, None)
    }

    fn switch_display_confirmed_inner(
        &self,
        display_id: u16,
        timeout: Duration,
        expected_recovery_generation: Option<u64>,
    ) -> Result<u16, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + timeout;
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cancellation = DisplaySwitchCancellationGuard::new(Arc::clone(&cancelled));
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply: reply_tx,
                    deadline,
                    cancelled,
                    expected_recovery_generation,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| AppError::Media(format!("下发确认切屏指令失败：{err}")))?;
        let result = wait_for_command_reply(reply_rx, command_id, deadline, "切换采集显示器");
        if result.is_ok() {
            cancellation.disarm();
        }
        result
    }

    /// 返回当前管线最近真实采集帧的 `(display_id, width, height)`。
    pub fn captured_display_dimensions(&self) -> Option<(u16, u32, u32)> {
        self.counters.captured_dimensions()
    }

    /// 读取当前运行期显示恢复代次。
    pub fn runtime_recovery_generation(&self) -> u64 {
        self.counters.runtime_recovery_generation()
    }

    /// 仅当待消费恢复事件代次匹配时清空事件槽位。
    pub fn clear_runtime_display_recovery_if_generation(&self, expected_generation: u64) -> bool {
        self.counters
            .clear_runtime_display_recovery_if_generation(expected_generation)
    }

    /// 无副作用查看待消费的运行期按设备名恢复重编号事件。
    pub fn peek_runtime_display_recovery(
        &self,
    ) -> Option<crate::pipeline::RuntimeDisplayRecoveryEvent> {
        self.counters.peek_runtime_display_recovery()
    }

    /// 原子取出并清空待消费的运行期按设备名恢复重编号事件。
    pub fn take_runtime_display_recovery(
        &self,
    ) -> Option<crate::pipeline::RuntimeDisplayRecoveryEvent> {
        self.counters.take_runtime_display_recovery()
    }

    /// 记录一次运行期按设备名恢复后的合法重编号事件。
    pub fn record_runtime_display_recovery(
        &self,
        previous_display_id: u16,
        recovered_display_id: u16,
        device_name: impl Into<String>,
    ) -> u64 {
        self.counters.record_runtime_display_recovery(
            previous_display_id,
            recovered_display_id,
            device_name,
        )
    }

    /// 在单把恢复互斥锁内原子发布恢复事件、`recovery_generation` 与新 `active_display_id`。
    pub fn publish_runtime_display_recovery(
        &self,
        previous_display_id: u16,
        recovered_display_id: u16,
        device_name: impl Into<String>,
    ) -> u64 {
        self.counters.publish_runtime_display_recovery(
            &self.active_display_id,
            previous_display_id,
            recovered_display_id,
            device_name,
        )
    }

    /// 复用 VRAM→CPU GDI 交接的权威显示状态发布规则，供跨 crate 回归测试调用。
    #[cfg(windows)]
    pub fn publish_vram_gdi_handoff_display_state(
        &self,
        published_display_id: u16,
        gdi_display_id: u16,
        previous_device_name: Option<&str>,
        actual_gdi_device_name: Option<&str>,
    ) -> Option<u64> {
        crate::pipeline::publish_gdi_recovery_handoff(
            &self.counters,
            &self.active_display_id,
            published_display_id,
            gdi_display_id,
            previous_device_name,
            actual_gdi_device_name,
        )
    }

    /// 在单把恢复互斥锁内一致读取 `(待消费恢复事件, recovery_generation, active_display_id)` 快照。
    pub fn snapshot_runtime_display_recovery(
        &self,
    ) -> (
        Option<crate::pipeline::RuntimeDisplayRecoveryEvent>,
        u64,
        u16,
    ) {
        self.counters
            .snapshot_runtime_display_recovery(&self.active_display_id)
    }

    /// 返回当前管线统计快照。
    pub fn stats(&self) -> HostMediaStats {
        self.counters.snapshot()
    }

    /// 返回当前管线是否处于画面静止收敛后的 1~2fps 保活脉冲阶段。
    pub fn is_in_keepalive(&self) -> bool {
        self.counters.in_keepalive.load(Ordering::Acquire)
    }

    /// 返回当前采集是否连续处于 `AccessLost` 延迟恢复等待。
    pub fn is_in_deferred_recovery(&self) -> bool {
        self.counters
            .consecutive_access_lost_polls
            .load(Ordering::Acquire)
            > 0
    }

    /// 返回下一次待分配的单调递增帧序号。
    pub fn next_frame_seq(&self) -> u64 {
        self.counters.next_frame_seq.load(Ordering::Acquire).max(1)
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止采集与编码线程并回收全部硬件资源。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-host-media")
    }
}

impl Drop for HostMediaRunner {
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}
