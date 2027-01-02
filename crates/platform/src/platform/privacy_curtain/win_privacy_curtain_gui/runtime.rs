//! Windows 防窥保护幕专用 Win32 GUI 线程托管与消息循环调度子模块。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use nndesk_proto::PrivacyScreenMode;
use tracing::warn;
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};

use super::{
    COMMAND_REPLY_TIMEOUT, CurtainCommand, HOOK_CMD_HWND, PrivacyApplyOutcome,
    SHUTDOWN_WAIT_TIMEOUT, WM_APP_CURTAIN_CMD, WM_APP_CURTAIN_EMERGENCY, active_mode, gui_err,
    ops::{apply_mode_step, compensate_off_on_gui_thread, rollback_active_mode_on_gui_thread},
    privacy_recovery_pending,
    teardown::{
        reclaim_pending_windows, recover_privacy_resources_on_gui_thread,
        teardown_and_confirm_on_gui_thread, try_rebuild_curtain_windows,
    },
    win_privacy_curtain_hooks::{GuiHooks, handle_physical_emergency_exit, sync_tls_curtains},
    with_lifecycle,
};
use crate::{
    error::InfraError,
    platform::{
        privacy_lifecycle::{PrivacyResource, PrivacyTransitionToken},
        win_privacy_curtain_wnd::{
            WM_APP_CURTAIN_DISPLAY_CHANGE, init_window_classes_and_cmd_hwnd,
            raise_curtain_windows_topmost,
        },
    },
};

pub(super) struct CurtainRuntime {
    cmd_hwnd_raw: isize,
    cmd_tx: mpsc::Sender<CurtainCommand>,
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl CurtainRuntime {
    /// 启动绑定当前活动输入桌面的防窥幕布专用 Win32 GUI 线程并等待命令窗口就绪。
    /// 超时时通过原子凭证通知迟到线程自行清理命令窗口并退出，避免遗留孤立 GUI 线程。
    pub(super) fn spawn() -> Result<Self, InfraError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CurtainCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, InfraError>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cmd_tx_for_thread = cmd_tx.clone();

        let join = thread::Builder::new()
            .name("nndesk-privacy-curtain".to_owned())
            .spawn(move || {
                let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
                run_curtain_gui_loop(cmd_rx, cmd_tx_for_thread, ready_tx, cancelled_for_thread);
                let _ = done_tx.send(());
            })
            .map_err(|e| gui_err(format!("启动 Windows 隐私幕布 GUI 线程失败：{e}")))?;

        match ready_rx.recv_timeout(COMMAND_REPLY_TIMEOUT) {
            Ok(Ok(cmd_hwnd_raw)) => Ok(Self {
                cmd_hwnd_raw,
                cmd_tx,
                done_rx,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                cancelled.store(true, Ordering::Release);
                Err(err)
            }
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                let _ = cmd_tx.send(CurtainCommand::Shutdown);
                Err(gui_err(
                    "等待 Windows 隐私幕布 GUI 线程初始化超时，已通知迟到线程自清理退出",
                ))
            }
        }
    }

    /// 向防窥 GUI 线程发送模式切换请求并有界阻塞等待执行结果回执。
    pub(super) fn apply_mode(
        &mut self,
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
    ) -> Result<PrivacyApplyOutcome, InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::ApplyMode {
                token,
                ticket,
                reply: reply_tx,
            })
            .map_err(|_| gui_err("隐私幕布 GUI 线程命令通道已关闭"))?;
        self.wake();
        reply_rx
            .recv_timeout(COMMAND_REPLY_TIMEOUT)
            .map_err(|_| gui_err("等待 Windows 隐私幕布模式切换回执超时"))?
    }

    /// 已有 Active 幕布二次切换中途票据失效时，在 GUI 线程本地恢复原模式与资源账本；
    /// 若原模式为 `Off`，则同步完整拆卸本轮新建幕布与取色/光标资源，绝不留黑幕在屏。
    pub(super) fn rollback_active_mode(
        &mut self,
        token: PrivacyTransitionToken,
        prior_mode: PrivacyScreenMode,
        prior_resources: Vec<PrivacyResource>,
    ) -> Result<(), InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::RollbackActiveMode {
                token,
                prior_mode,
                prior_resources,
                reply: reply_tx,
            })
            .map_err(|_| gui_err("隐私幕布 GUI 线程命令通道已关闭"))?;
        self.wake();
        reply_rx
            .recv_timeout(COMMAND_REPLY_TIMEOUT)
            .map_err(|_| gui_err("等待 Windows 隐私幕布回滚回执超时"))?
    }

    /// 超时或撤权后异步投递补偿关闭命令，不阻塞调用方二次超时。
    pub(super) fn enqueue_compensation(
        &self,
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
    ) {
        if self
            .cmd_tx
            .send(CurtainCommand::CompensateOff { token, ticket })
            .is_ok()
        {
            self.wake();
        }
    }

    /// 唤醒 GUI 消息循环处理待执行命令。
    fn wake(&self) {
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        if unsafe { PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)) }
            .is_err()
        {
            warn!("防窥 GUI 线程唤醒消息投递失败");
        }
    }

    /// 通知防窥 GUI 线程优雅卸载钩子与幕布窗口，并有界等待线程汇合；重复调用幂等无副作用。
    pub(super) fn teardown(&mut self) {
        if self.join.is_none() {
            return;
        }
        if self.cmd_tx.send(CurtainCommand::Shutdown).is_err() {
            warn!("防窥 GUI 线程命令通道已关闭，无法投递优雅退出指令");
        }
        self.wake();
        if self.done_rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT).is_ok()
            && let Some(handle) = self.join.take()
            && handle.join().is_err()
        {
            warn!("防窥 GUI 线程退出汇合失败");
        } else if self.join.is_some() {
            warn!("防窥 GUI 线程退出等待超时，触发强制清理后标记已收尾");
            self.join.take();
        }
    }
}

impl Drop for CurtainRuntime {
    /// 控制器销毁时自动触发 GUI 线程优雅关闭。
    fn drop(&mut self) {
        self.teardown();
    }
}

/// 运行防窥 GUI 专用消息循环：处理模式命令、显示器热重排、定时置顶巡检及物理紧急退出。
fn run_curtain_gui_loop(
    cmd_rx: mpsc::Receiver<CurtainCommand>,
    _cmd_tx: mpsc::Sender<CurtainCommand>,
    ready_tx: mpsc::Sender<Result<isize, InfraError>>,
    cancelled: Arc<AtomicBool>,
) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (hinstance, cmd_hwnd) = match init_window_classes_and_cmd_hwnd() {
        Ok(pair) => {
            HOOK_CMD_HWND.store(pair.1.0 as isize, Ordering::Release);
            let _ = ready_tx.send(Ok(pair.1.0 as isize));
            pair
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    if cancelled.load(Ordering::Acquire) {
        sync_tls_curtains(&[]);
        unsafe {
            let _ = DestroyWindow(cmd_hwnd);
        }
        return;
    }
    let mut hooks = GuiHooks::install(hinstance);
    let mut curtain_hwnds: Vec<HWND> = Vec::new();
    let mut pending_reclaim: Vec<HWND> = Vec::new();
    let mut topology_rebuild_pending = false;
    let mut msg = MSG::default();

    loop {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            break;
        }
        if msg.message == WM_TIMER && hooks.timer != 0 && msg.wParam.0 == hooks.timer {
            if !pending_reclaim.is_empty() {
                reclaim_pending_windows(&curtain_hwnds, &mut pending_reclaim);
            }
            if crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending()
            {
                let _ = crate::platform::physical_input_lock::retry_global_physical_input_unlock();
            }
            if topology_rebuild_pending && active_mode() != PrivacyScreenMode::Off {
                topology_rebuild_pending = !try_rebuild_curtain_windows(
                    hinstance,
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            }
            if privacy_recovery_pending() {
                let _ = recover_privacy_resources_on_gui_thread(
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            } else if active_mode() != PrivacyScreenMode::Off && !curtain_hwnds.is_empty() {
                raise_curtain_windows_topmost(&curtain_hwnds);
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_EMERGENCY {
            handle_physical_emergency_exit(&mut curtain_hwnds, &mut pending_reclaim);
            topology_rebuild_pending = false;
            continue;
        }
        if msg.message == WM_APP_CURTAIN_CMD {
            let mut should_quit = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    CurtainCommand::ApplyMode {
                        token,
                        ticket,
                        reply,
                    } => {
                        let result = apply_mode_step(
                            hinstance,
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            &mut topology_rebuild_pending,
                            token,
                            ticket.as_ref(),
                        );
                        let _ = reply.send(result);
                    }
                    CurtainCommand::CompensateOff { token, ticket } => {
                        compensate_off_on_gui_thread(
                            hinstance,
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            ticket.as_ref(),
                        );
                        topology_rebuild_pending = false;
                    }
                    CurtainCommand::RollbackActiveMode {
                        token,
                        prior_mode,
                        prior_resources,
                        reply,
                    } => {
                        let result = rollback_active_mode_on_gui_thread(
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            prior_mode,
                            &prior_resources,
                        );
                        let _ = reply.send(result);
                    }
                    CurtainCommand::Shutdown => {
                        let now = Instant::now();
                        let token = with_lifecycle(|c| c.begin(PrivacyScreenMode::Off, now));
                        let _ = teardown_and_confirm_on_gui_thread(
                            &mut curtain_hwnds,
                            &mut pending_reclaim,
                            token,
                            now,
                        );
                        should_quit = true;
                        break;
                    }
                }
            }
            if should_quit {
                hooks.teardown(Some(cmd_hwnd));
                unsafe { PostQuitMessage(0) };
                return;
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_DISPLAY_CHANGE {
            let (mut pending, ch) = (MSG::default(), Some(cmd_hwnd));
            while unsafe {
                PeekMessageW(
                    &mut pending,
                    ch,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    PM_REMOVE,
                )
                .as_bool()
            } {}
            if active_mode() != PrivacyScreenMode::Off && !curtain_hwnds.is_empty() {
                topology_rebuild_pending = !try_rebuild_curtain_windows(
                    hinstance,
                    &mut curtain_hwnds,
                    &mut pending_reclaim,
                );
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    let now = Instant::now();
    let token = with_lifecycle(|c| c.begin(PrivacyScreenMode::Off, now));
    if let Err(err) =
        teardown_and_confirm_on_gui_thread(&mut curtain_hwnds, &mut pending_reclaim, token, now)
    {
        warn!("防窥 GUI 循环退出时仍有资源未确认恢复：{err}");
    }
    hooks.teardown(Some(cmd_hwnd));
}
