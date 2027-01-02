//! 被控端媒体循环显示器切换、确认与回滚状态机（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_application::AppError;
#[cfg(windows)]
use nndesk_domain::CursorCaptureMode;
use tracing::warn;

#[cfg(windows)]
use super::{
    is_degradable_dxgi_capture_failure, loop_state::PendingSwitchRollbackCapturer,
    should_reselect_previous_after_switch_error,
};
use super::{capturer_display_confirmed, loop_state::HostLoopState};
#[cfg(windows)]
use crate::frame_pool::FrameBufferPool;
use crate::pipeline::{
    PendingDisplaySwitch, is_pending_display_switch_expired,
    should_accept_confirmed_display_frame,
};

impl HostLoopState {
    /// 仅当当前后端是 DXGI 且错误属于可降级失败时，按真实 `target_device_name` 构造精确目标 GDI 采集器。
    #[cfg(windows)]
    fn build_exact_target_gdi_for_switch(
        &self,
        display_id: u16,
        target_device_name: Option<&str>,
        dxgi_err: AppError,
    ) -> Result<Box<dyn nndesk_application::ports::media::ScreenCapturer>, AppError> {
        if self.capturer.backend_label() != Some("DXGI")
            || !is_degradable_dxgi_capture_failure(&dxgi_err)
        {
            return Err(dxgi_err);
        }
        let Some(name) = target_device_name.filter(|n| !n.trim().is_empty()) else {
            return Err(AppError::NotFound(format!(
                "显示器 #{display_id} 缺少有效设备名，拒绝回落主屏"
            )));
        };
        let pool = self.recycle_pool.clone().unwrap_or_else(|| {
            FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES)
        });
        crate::capture::win_gdi::WinGdiScreenCapturer::new_for_device(display_id, name, pool)
            .map(|gdi| Box::new(gdi) as _)
            .map_err(|gdi_err| {
                warn!(display_id, device_name = name, dxgi_error = %dxgi_err, gdi_error = %gdi_err, "显式切屏回退精确 GDI 失败");
                if matches!(gdi_err, AppError::NotFound(_)) { gdi_err } else { dxgi_err }
            })
    }

    /// 恢复原显示器并同步更新后端标签与局部/共享 ID（供切屏失败与未确认分支复用）。
    #[cfg(windows)]
    fn restore_previous_or_suspend(
        &mut self,
        pending_rollback: Option<PendingSwitchRollbackCapturer>,
        reselect_previous: bool,
        previous_display_id: u16,
        previous_device_name: Option<&str>,
        context: &str,
    ) -> Result<(), AppError> {
        let restored = if let Some(saved) = pending_rollback {
            self.restore_pending_switch_rollback_capturer(saved, previous_display_id)
        } else if reselect_previous {
            self.select_display_for_switch(previous_display_id, previous_device_name)
                .and_then(|()| {
                    self.validate_and_resolve_restored_display(
                        previous_display_id,
                        previous_device_name,
                    )
                })
        } else {
            return Ok(());
        };
        match restored {
            Ok(actual_id) => {
                self.active_display_id = actual_id;
                self.active_display_device_name = self
                    .capturer
                    .active_display_device_name()
                    .map(str::to_owned);
                self.shared_active_display_id
                    .store(actual_id, Ordering::Release);
                Ok(())
            }
            Err(restore_err) => Err(self.suspend_after_rollback_restore_failure(
                previous_display_id,
                context,
                &restore_err,
            )),
        }
    }

    /// 恢复切屏暂存的原采集器；必要时显式重选 `previous_display_id` 并强校验实际设备身份。
    #[cfg(windows)]
    fn restore_pending_switch_rollback_capturer(
        &mut self,
        saved: PendingSwitchRollbackCapturer,
        previous_display_id: u16,
    ) -> Result<u16, AppError> {
        self.capturer = saved.capturer;
        *self
            .capture_backend_label
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = saved.backend_label;
        if saved.needs_reselect_previous {
            self.select_display_for_switch(
                previous_display_id,
                saved.previous_device_name.as_deref(),
            )?;
        }
        self.validate_and_resolve_restored_display(
            previous_display_id,
            saved.previous_device_name.as_deref(),
        )
    }

    /// 在采集器确认目标拓扑后复位旧显示器状态，并返回此次确认的实际 ID。
    pub(super) fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        #[cfg(windows)]
        let previous_display_id = self.active_display_id;
        #[cfg(windows)]
        let previous_device_name = self
            .capturer
            .active_display_device_name()
            .map(str::to_owned);
        #[cfg(windows)]
        let target_device_name =
            crate::capture::win_dxgi_enum::resolve_canonical_device_name_for_id(display_id);
        #[cfg(windows)]
        let pending_rollback = self.pending_switch_rollback_capturer.take();
        #[cfg(windows)]
        if let Err(err) = self.select_display_for_switch(display_id, target_device_name.as_deref())
        {
            let reselect_previous =
                should_reselect_previous_after_switch_error(self.capturer.backend_label(), &err);
            let gdi = match self.build_exact_target_gdi_for_switch(
                display_id,
                target_device_name.as_deref(),
                err,
            ) {
                Ok(cap) => cap,
                Err(switch_err) => {
                    self.restore_previous_or_suspend(
                        pending_rollback,
                        reselect_previous,
                        previous_display_id,
                        previous_device_name.as_deref(),
                        &format!("切屏至 #{display_id} 失败（{switch_err}）"),
                    )?;
                    return Err(switch_err);
                }
            };
            self.capturer = gdi;
            *self
                .capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
            let epoch = self.cursor_mode.commit_forced_transition(
                CursorCaptureMode::Excluded,
                self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
            );
            self.capture_suspended_after_rollback_failure = false;
            self.active_display_id = display_id;
            self.active_display_device_name = self
                .capturer
                .active_display_device_name()
                .map(str::to_owned);
            self.reset_display_switch_state();
            self.begin_cursor_epoch(epoch);
            return Ok(self.active_display_id);
        }
        #[cfg(not(windows))]
        self.select_display_for_switch(display_id)?;
        match capturer_display_confirmed(self.capturer.as_ref(), display_id) {
            Ok(true) => {}
            Ok(false) => {
                #[cfg(windows)]
                self.restore_previous_or_suspend(
                    pending_rollback,
                    false,
                    previous_display_id,
                    previous_device_name.as_deref(),
                    &format!("采集器未确认显示器 #{display_id}"),
                )?;
                return Err(AppError::InvalidState(format!(
                    "采集器未确认显示器 #{display_id}，保留原实际采集 ID"
                )));
            }
            Err(err) => {
                #[cfg(windows)]
                self.restore_previous_or_suspend(
                    pending_rollback,
                    false,
                    previous_display_id,
                    previous_device_name.as_deref(),
                    &format!("校验显示器 #{display_id} 失败（{err}）"),
                )?;
                return Err(err);
            }
        }
        #[cfg(windows)]
        if pending_rollback.is_some() && self.capturer.backend_label() == Some("GDI") {
            *self
                .capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
            let epoch = self.cursor_mode.commit_forced_transition(
                CursorCaptureMode::Excluded,
                self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
            );
            self.begin_cursor_epoch(epoch);
        }
        self.capture_suspended_after_rollback_failure = false;
        self.active_display_id = display_id;
        #[cfg(windows)]
        {
            self.active_display_device_name = self
                .capturer
                .active_display_device_name()
                .map(str::to_owned);
        }
        self.reset_display_switch_state();
        Ok(self.active_display_id)
    }

    /// 受确认切屏只负责选择并复位旧状态，实际 ID 留待首个真实帧确认。
    pub(super) fn prepare_confirmed_display_switch(
        &mut self,
        display_id: u16,
        #[cfg(windows)] target_device_name: Option<&str>,
    ) -> Result<u16, AppError> {
        #[cfg(windows)]
        let previous_display_id = self.active_display_id;
        #[cfg(windows)]
        let previous_device_name = self
            .capturer
            .active_display_device_name()
            .map(str::to_owned);
        #[cfg(windows)]
        if let Err(err) = self.select_display_for_switch(display_id, target_device_name) {
            let reselect_previous =
                should_reselect_previous_after_switch_error(self.capturer.backend_label(), &err);
            let gdi =
                match self.build_exact_target_gdi_for_switch(display_id, target_device_name, err) {
                    Ok(cap) => cap,
                    Err(switch_err) => {
                        self.restore_previous_or_suspend(
                            None,
                            reselect_previous,
                            previous_display_id,
                            previous_device_name.as_deref(),
                            &format!("确认切屏至 #{display_id} 失败（{switch_err}）"),
                        )?;
                        return Err(switch_err);
                    }
                };
            let prev_label = *self
                .capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev_cap = std::mem::replace(&mut self.capturer, gdi);
            if self.pending_switch_rollback_capturer.is_none() {
                self.pending_switch_rollback_capturer = Some(PendingSwitchRollbackCapturer {
                    capturer: prev_cap,
                    backend_label: prev_label,
                    needs_reselect_previous: reselect_previous,
                    previous_device_name,
                });
            }
            self.capture_suspended_after_rollback_failure = false;
            self.reset_display_switch_state();
            return Ok(display_id);
        }
        #[cfg(not(windows))]
        self.select_display_for_switch(display_id)?;
        self.capture_suspended_after_rollback_failure = false;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// 放弃未确认切换并恢复上次真实确认的显示器。
    pub(super) fn rollback_display_switch(
        &mut self,
        pending: PendingDisplaySwitch,
        notify_caller: bool,
    ) {
        self.rollback_display_switch_inner(pending, notify_caller, None);
    }

    /// 执行未确认切屏的 fail-safe 回滚：仅在原采集器恢复且身份校验通过时提交实际恢复 ID。
    pub(super) fn rollback_display_switch_inner(
        &mut self,
        pending: PendingDisplaySwitch,
        notify_timeout: bool,
        override_error: Option<AppError>,
    ) {
        let previous_display_id = pending.previous_display_id;
        #[cfg(windows)]
        let restore_result = if let Some(saved) = self.pending_switch_rollback_capturer.take() {
            self.restore_pending_switch_rollback_capturer(saved, previous_display_id)
        } else {
            self.select_display_for_switch(
                previous_display_id,
                pending.previous_device_name.as_deref(),
            )
            .and_then(|()| {
                self.validate_and_resolve_restored_display(
                    previous_display_id,
                    pending.previous_device_name.as_deref(),
                )
            })
        };
        #[cfg(not(windows))]
        let restore_result = self
            .select_display_for_switch(previous_display_id)
            .and_then(|()| self.validate_and_resolve_restored_display(previous_display_id));

        match restore_result {
            Ok(actual_restored_id) => {
                self.capture_suspended_after_rollback_failure = false;
                self.active_display_id = actual_restored_id;
                #[cfg(windows)]
                {
                    self.active_display_device_name = self
                        .capturer
                        .active_display_device_name()
                        .map(str::to_owned);
                }
                self.shared_active_display_id
                    .store(actual_restored_id, Ordering::Release);
                self.reset_display_switch_state();
                let reply_error = override_error.or_else(|| {
                    notify_timeout.then(|| {
                        AppError::Timeout(format!(
                            "确认切屏超时，已恢复显示器 #{actual_restored_id}"
                        ))
                    })
                });
                if let Some(err) = reply_error {
                    let _ = pending.reply.try_send((pending.command_id, Err(err)));
                }
            }
            Err(restore_err) => {
                warn!(
                    display_id = previous_display_id,
                    error = %restore_err,
                    "确认切屏回滚时恢复旧采集显示器失败，挂起采集等待后续显式切屏"
                );
                self.capture_suspended_after_rollback_failure = true;
                self.counters.record_capture_access_lost();
                self.reset_display_switch_state();
                if notify_timeout || override_error.is_some() {
                    let detail = match override_error {
                        Some(orig) => format!(
                            "确认切屏失败（{orig}），且回滚恢复原显示器 #{previous_display_id} 失败：{restore_err}"
                        ),
                        None => format!(
                            "确认切屏回滚失败，无法恢复原显示器 #{previous_display_id}：{restore_err}"
                        ),
                    };
                    let _ = pending
                        .reply
                        .try_send((pending.command_id, Err(AppError::InvalidState(detail))));
                }
            }
        }
    }

    /// 每轮迭代检查终态取消或期限，过期时立即恢复旧显示器并跳过本轮采集。
    pub(super) fn rollback_expired_display_switch(&mut self) -> bool {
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

    /// 在提交真实帧前再次检查期限与真实捕获身份；A → B 期间捕获到旧屏 A 时拒绝确认并继续等待。
    pub(super) fn complete_confirmed_display_switch(&mut self, actual_display_id: u16) -> bool {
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
                "确认切屏等待首帧期间收到旧显示器帧，拒绝误确认并继续等待目标帧"
            );
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.active_display_id = actual_display_id;
        #[cfg(windows)]
        {
            self.active_display_device_name = self
                .capturer
                .active_display_device_name()
                .map(str::to_owned);
        }
        self.counters
            .clear_runtime_display_recovery_and_store_active_display(
                &self.shared_active_display_id,
                actual_display_id,
            );
        self.reset_display_switch_state();
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(pending, false);
            return false;
        }
        #[cfg(windows)]
        if self.pending_switch_rollback_capturer.take().is_some() {
            *self
                .capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
            let epoch = self.cursor_mode.commit_forced_transition(
                CursorCaptureMode::Excluded,
                self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
            );
            self.core.cursor_capture_epoch = epoch;
        }
        true
    }
}
