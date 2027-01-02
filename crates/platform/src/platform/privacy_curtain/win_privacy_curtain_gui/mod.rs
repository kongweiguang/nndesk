//! Windows 防窥保护幕 GUI 线程控制器与统一隐私屏生命周期/恢复账本实现。
//!
//! 职责拆离：
//! - 专用 Win32 GUI 线程托管与消息循环拆离至 `runtime.rs`；
//! - 模式应用、票据回滚与补偿控制拆离至 `ops.rs`；
//! - 窗口拆卸、待回收句柄巡检与多屏拓扑重建拆离至 `teardown.rs`。
//!
//! @author kongweiguang

#![cfg(windows)]

mod ops;
mod runtime;
mod teardown;
mod win_privacy_curtain_hooks;

use std::{
    ffi::c_void,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicIsize, AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use nndesk_proto::PrivacyScreenMode;
use runtime::CurtainRuntime;
use tracing::warn;
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

use crate::{
    error::InfraError,
    platform::{
        privacy_lifecycle::{
            PRIVACY_TRANSITION_TIMEOUT, PrivacyCompletionDecision, PrivacyLifecycleController,
            PrivacyLifecyclePhase, PrivacyResource, PrivacyTransitionToken,
        },
        win_privacy_curtain::{
            release_true_power_off_and_cursor, release_true_power_off_and_cursor_detailed,
        },
        win_privacy_curtain_wnd::WM_APP_CURTAIN_DISPLAY_CHANGE,
    },
};

pub(super) const WM_APP_CURTAIN_CMD: u32 = WM_APP + 0x41;
pub(super) const WM_APP_CURTAIN_EMERGENCY: u32 = WM_APP + 0x43;
pub(super) const TOPMOST_PATROL_INTERVAL_MS: u32 = 500;
pub(super) const COMMAND_REPLY_TIMEOUT: Duration = PRIVACY_TRANSITION_TIMEOUT;
pub(super) const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(800);

static CONTROLLER: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();
static LIFECYCLE: OnceLock<Mutex<PrivacyLifecycleController>> = OnceLock::new();
pub(super) static ACTIVE_MODE_TAG: AtomicU8 = AtomicU8::new(0);
pub(super) static HOOK_CMD_HWND: AtomicIsize = AtomicIsize::new(0);

/// 构造统一的 `privacy_screen` 系统控制错误对象。
pub(super) fn gui_err(reason: impl Into<String>) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: reason.into(),
    }
}

/// 访问全局统一隐私屏生命周期控制器（短临界区，不跨阻塞调用持锁）。
pub(super) fn with_lifecycle<R>(f: impl FnOnce(&mut PrivacyLifecycleController) -> R) -> R {
    let mut guard = LIFECYCLE
        .get_or_init(|| Mutex::new(PrivacyLifecycleController::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    f(&mut guard)
}

/// 读取是否存在待恢复资源责任。
pub(crate) fn privacy_recovery_pending() -> bool {
    with_lifecycle(|c| c.recovery_pending())
}

pub(super) enum CurtainCommand {
    ApplyMode {
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<PrivacyApplyOutcome, InfraError>>,
    },
    CompensateOff {
        token: PrivacyTransitionToken,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
    },
    RollbackActiveMode {
        token: PrivacyTransitionToken,
        prior_mode: PrivacyScreenMode,
        prior_resources: Vec<PrivacyResource>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

/// GUI 线程执行模式切换后的可验证结果。
#[derive(Clone, Debug)]
pub(crate) struct PrivacyApplyOutcome {
    pub effective: PrivacyScreenMode,
    pub recovery_pending: bool,
}

/// 读取当前实时生效的防窥模式。
pub(crate) fn active_mode() -> PrivacyScreenMode {
    match ACTIVE_MODE_TAG.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// 供幕布窗口过程在 DPI 同步失败时请求 GUI 线程重建幕布。
pub(crate) fn request_curtain_rebuild_from_window() {
    let raw = HOOK_CMD_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let cmd_hwnd = HWND(raw as *mut c_void);
        let _ = unsafe {
            PostMessageW(
                Some(cmd_hwnd),
                WM_APP_CURTAIN_DISPLAY_CHANGE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

/// 输入锁后台重试确认解除后，把生命周期账本中的 `InputLockReference` 恢复责任清除。
pub(crate) fn confirm_input_lock_resource_recovered() {
    with_lifecycle(|c| {
        c.confirm_resource_recovered(PrivacyResource::InputLockReference);
        if c.target() == PrivacyScreenMode::Off
            && !c.recovery_pending()
            && !c.needs_cleanup_on_exit()
        {
            let _ = c.note_recovery_attempt(Ok(()), Instant::now());
        }
        publish_active_mode(c);
    });
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// 将 `PrivacyScreenMode` 编码为原子无锁模式标志值。
pub(super) fn encode_mode_tag(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 按已确认实际生效模式更新全局标签；恢复异常期间保留最后一次真实确认态，绝不提前清零。
pub(super) fn publish_active_mode(lifecycle: &mut PrivacyLifecycleController) {
    ACTIVE_MODE_TAG.store(
        encode_mode_tag(lifecycle.effective_mode()),
        Ordering::Release,
    );
}

/// 统一切换入口：所有开启/关闭都经生命周期控制器代次与恢复账本，不再独立超时。
pub(crate) fn set_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    set_mode_inner(mode, None)
}

/// 带显式凭证票据的切换入口：跨 GUI 队列传递票据并在真正调用 OS 副作用前再次原子校验。
pub(crate) fn set_mode_with_ticket(
    mode: PrivacyScreenMode,
    ticket: nndesk_session_core::SecurityCommandTicket,
) -> Result<(), InfraError> {
    ticket.check().map_err(|err| gui_err(err.to_string()))?;
    set_mode_inner(mode, Some(ticket))
}

fn set_mode_inner(
    mode: PrivacyScreenMode,
    ticket: Option<nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    let slot = CONTROLLER.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| gui_err("Windows 隐私幕布控制器锁已中毒"))?;
    // 拿控制器串行锁后先校验票据再决定是否 begin：过期票据绝不创建/污染全局生命周期事务。
    if let Some(ticket) = &ticket {
        ticket.check().map_err(|err| gui_err(err.to_string()))?;
    }
    let now = Instant::now();
    let direct_off = mode == PrivacyScreenMode::Off
        && guard.is_none()
        && !with_lifecycle(|c| c.needs_cleanup_on_exit());
    let token = with_lifecycle(|c| c.begin(mode, now));

    if direct_off {
        if let Some(ticket) = &ticket
            && let Err(err) = ticket.check()
        {
            with_lifecycle(|c| c.abort_uncommitted(token));
            return Err(gui_err(err.to_string()));
        }
        let res = release_true_power_off_and_cursor();
        if res.is_ok()
            && let Some(ticket) = &ticket
        {
            ticket.record_outcome(false);
        }
        return finalize_direct_off(token, res, now);
    }

    if guard.is_none() {
        *guard = Some(CurtainRuntime::spawn()?);
    }
    let prior_mode = active_mode();
    let prior_active_resources: Vec<PrivacyResource> = with_lifecycle(|c| {
        [
            PrivacyResource::CurtainWindows,
            PrivacyResource::CursorHidden,
            PrivacyResource::CursorWatchdog,
            PrivacyResource::PhysicalDisplayTakeover,
            PrivacyResource::VirtualDisplaySlot,
            PrivacyResource::CcdWatchdog,
        ]
        .into_iter()
        .filter(|resource| c.has_active_resource(*resource))
        .collect()
    });
    let runtime = guard
        .as_mut()
        .ok_or_else(|| gui_err("隐私幕布运行时初始化异常"))?;
    match runtime.apply_mode(token, ticket.clone()) {
        Ok(outcome) => {
            if let Some(ticket) = &ticket
                && let Err(err) = ticket.check()
            {
                // 副作用提交后票据恰好失效：无论此前是否已有幕布，一律回交 GUI 线程同步回滚/拆卸，
                // 严禁在幕布仍挂在屏幕上时直接 `abort_uncommitted` 把生命周期重置为 Off。
                if mode != PrivacyScreenMode::Off {
                    runtime.rollback_active_mode(token, prior_mode, prior_active_resources)?;
                } else if with_lifecycle(|c| c.can_apply(token)) {
                    with_lifecycle(|c| c.abort_uncommitted(token));
                }
                return Err(gui_err(err.to_string()));
            }
            let decision =
                with_lifecycle(|c| c.complete(token, Ok(outcome.effective), Instant::now()));
            match decision {
                PrivacyCompletionDecision::Applied { phase, effective }
                    if !outcome.recovery_pending
                        && phase != PrivacyLifecyclePhase::RecoveryPending =>
                {
                    with_lifecycle(publish_active_mode);
                    if phase == PrivacyLifecyclePhase::Off && mode == PrivacyScreenMode::Off {
                        let _ = guard.take();
                        crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
                    }
                    if effective == outcome.effective {
                        return Ok(());
                    }
                    Err(gui_err("隐私屏实际生效模式与回执不一致"))
                }
                _ => {
                    let token_off = with_lifecycle(|c| {
                        if c.target() == PrivacyScreenMode::Off {
                            PrivacyTransitionToken {
                                generation: c.generation(),
                                requested: PrivacyScreenMode::Off,
                            }
                        } else {
                            c.force_target_off("隐私屏资源恢复未确认，继续补偿关闭", Instant::now())
                        }
                    });
                    // 内部运行期失败补偿走生命周期 token_off 校验，不附带要求 `cancelled == true` 的撤销票据。
                    runtime.enqueue_compensation(token_off, None);
                    with_lifecycle(publish_active_mode);
                    Err(gui_err(
                        "隐私屏资源恢复未确认，已转入 RecoveryPending 持续恢复",
                    ))
                }
            }
        }
        Err(err) => {
            let ticket_aborted = ticket
                .as_ref()
                .is_some_and(|ticket| ticket.check().is_err());
            let token_current = with_lifecycle(|c| c.can_apply(token));
            if ticket_aborted || !token_current {
                // 过期/被替代票据直接返回：严禁写 RecoveryPending、补偿撤幕或触碰新 owner 状态。
                if ticket_aborted {
                    with_lifecycle(|c| c.abort_uncommitted(token));
                }
                return Err(err);
            }
            let now = Instant::now();
            let token_off = with_lifecycle(|c| {
                c.complete(token, Err(err.to_string()), now);
                PrivacyTransitionToken {
                    generation: c.generation(),
                    requested: PrivacyScreenMode::Off,
                }
            });
            // 原生 OS 失败但凭证尚未被撤销时，内部补偿关闭仅受生命周期代次门控。
            runtime.enqueue_compensation(token_off, None);
            with_lifecycle(publish_active_mode);
            Err(err)
        }
    }
}

/// 无 GUI 运行时直接关闭路径的账本收尾（唯一 complete 入口）。
fn finalize_direct_off(
    token: PrivacyTransitionToken,
    res: Result<(), InfraError>,
    now: Instant,
) -> Result<(), InfraError> {
    let decision = match res {
        Ok(()) => with_lifecycle(|c| c.complete(token, Ok(PrivacyScreenMode::Off), now)),
        Err(err) => {
            let message = err.to_string();
            let _ = with_lifecycle(|c| c.complete(token, Err(message), now));
            with_lifecycle(publish_active_mode);
            return Err(err);
        }
    };
    with_lifecycle(publish_active_mode);
    match decision {
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Off,
            ..
        } => Ok(()),
        PrivacyCompletionDecision::Failed { error, .. } => Err(gui_err(error)),
        _ => Err(gui_err("隐私屏关闭已转入恢复待确认状态")),
    }
}

/// 由当前票据派生同凭证的撤销补偿票据，只允许仍被撤销且未被新代次接管的补偿执行。
pub(super) fn compensation_ticket(
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Option<nndesk_session_core::SecurityCommandTicket> {
    ticket
        .filter(|ticket| !ticket.is_conditional_privacy_release())
        .map(|ticket| nndesk_session_core::SecurityCommandTicket::compensation(ticket.credential()))
}

/// 关闭并释放全局防窥幕布线程与任何防窥接管状态。
pub(crate) fn shutdown() {
    if let Some(slot) = CONTROLLER.get()
        && let Ok(mut guard) = slot.lock()
        && let Some(mut runtime) = guard.take()
    {
        runtime.teardown();
    }
    let now = Instant::now();
    let token = with_lifecycle(|c| {
        c.begin_all_recovery();
        c.begin(PrivacyScreenMode::Off, now)
    });
    let report = release_true_power_off_and_cursor_detailed();
    if report.takeover_released.is_ok() {
        with_lifecycle(|c| {
            c.confirm_resource_recovered(PrivacyResource::CurtainWindows);
            c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
        });
    }
    if report.cursor_restored.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorHidden));
    }
    if report.physical_display.is_confirmed() && report.ccd_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CcdWatchdog));
    }
    if report.cursor_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorWatchdog));
    }
    let res = report.combined();
    if let Err(err) = finalize_direct_off(token, res, now) {
        warn!("关闭防窥幕布时直接关闭路径未能完全确认恢复：{err}");
    }
}

/// 由宿主会话退出/进程退出兜底调用：按真实资源账本强制补偿关闭，忽略会话层布尔标记。
pub fn reconcile_privacy_resources_for_exit() -> Result<(), InfraError> {
    let needs_work = with_lifecycle(|c| c.needs_cleanup_on_exit() || c.recovery_pending());
    if !needs_work && active_mode() == PrivacyScreenMode::Off {
        return Ok(());
    }
    set_mode(PrivacyScreenMode::Off)
}
