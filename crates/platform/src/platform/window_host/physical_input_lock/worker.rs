//! 物理键鼠锁定专用工作线程循环与 owner 隔离状态转换。
//!
//! 拆分自 `window_host/physical_input_lock.rs`，确保所有 Win32 `BlockInput` 调用与账本更新
//! 严格在同一工作线程（或注入的 `WinSendInputWorker` 线程）串行执行。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use nndesk_session_core::{AppError, ports::system::PlatformInputLockExecutor};

use crate::error::InfraError;

use super::{InputLockCommand, PhysicalInputLockLedger, PhysicalInputOs};

/// 恢复失败后的后台重试节拍（仅由专用线程等待超时驱动，不阻塞调用方）。
const RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(120);

/// 专用工作线程持有的共享依赖与双账本（内部可写账本 + 对外发布快照）。
pub(super) struct WorkerContext {
    pub(super) os: Arc<dyn PhysicalInputOs>,
    pub(super) executor: Option<Arc<dyn PlatformInputLockExecutor>>,
    pub(super) ledger: Arc<Mutex<PhysicalInputLockLedger>>,
    pub(super) published: Arc<Mutex<PhysicalInputLockLedger>>,
}

/// 校验显式票据（或未带票据时的线程局部代次）并转换为基础设施错误。
fn ensure_input_lock_allowed(
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    let res = match ticket {
        Some(ticket) => ticket.check(),
        None => nndesk_session_core::ensure_platform_security_effect_allowed(),
    };
    res.map_err(|err| InfraError::SystemControl {
        action: "lock_remote_input",
        reason: err.to_string(),
    })
}

/// 调用 OS 原语：凭证显式随闭包跨线程传递，并在真正调用 OS 前原子复核；
/// 注入输入线程时在该线程执行并等待，否则在当前专用线程直接执行。
fn perform_block(
    context: &WorkerContext,
    locked: bool,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    if let Some(executor) = &context.executor {
        let os = Arc::clone(&context.os);
        let ticket = ticket.cloned();
        return executor
            .execute_on_input_thread(Box::new(move || {
                ensure_input_lock_allowed(ticket.as_ref()).map_err(AppError::from)?;
                os.set_blocked(locked).map_err(AppError::from)?;
                if let Some(ticket) = &ticket {
                    ticket.note_effect_committed();
                }
                Ok(())
            }))
            .map_err(|err| InfraError::SystemControl {
                action: "lock_remote_input",
                reason: err.to_string(),
            });
    }
    context.os.set_blocked(locked)?;
    if let Some(ticket) = ticket {
        ticket.note_effect_committed();
    }
    Ok(())
}

/// 将最新账本发布给无阻塞查询方。
fn publish_ledger(context: &WorkerContext) {
    let snapshot = context
        .ledger
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    *context.published.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
}

/// 恢复责任由失败转为确认清除时通知隐私生命周期账本。
fn notify_if_recovered(before_pending: bool, context: &WorkerContext) {
    if !before_pending {
        return;
    }
    let recovered = !context
        .ledger
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .recovery_pending();
    if recovered {
        #[cfg(windows)]
        crate::platform::win_privacy_curtain_gui::confirm_input_lock_resource_recovered();
    }
}

/// 专用线程主循环：串行处理命令并在恢复异常时按节拍自动重试。
pub(super) fn run_lock_worker(rx: mpsc::Receiver<InputLockCommand>, context: WorkerContext) {
    loop {
        let command = match rx.recv_timeout(RECOVERY_RETRY_INTERVAL) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let pending = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let has_active = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .has_active_lock();
                if pending && !has_active {
                    let result = handle_retry_release(&context, None);
                    publish_ledger(&context);
                    notify_if_recovered(true, &context);
                    if let Err(err) = result {
                        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
                        state.last_release_error = Some(err.to_string());
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            InputLockCommand::Lock {
                owner,
                ticket,
                reply,
            } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_lock(&context, &owner, ticket.as_ref());
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::UnlockOwner {
                owner,
                ticket,
                reply,
            } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_unlock_owner(&context, &owner, ticket.as_ref());
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::UnlockAll { reply } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_unlock_all(&context);
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::RetryRelease { reply } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_retry_release(&context, None);
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::Shutdown => {
                let _ = handle_unlock_all(&context);
                publish_ledger(&context);
                break;
            }
        }
    }
}

/// 处理锁定命令：已有锁时仅登记新 owner；需要新锁时确认 OS 成功后才登记持有态。
fn handle_lock(
    context: &WorkerContext,
    owner: &str,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
    if state.held {
        state.recovery_owners.remove(owner);
        state.owners.insert(owner.to_owned());
        return Ok(());
    }
    drop(state);
    perform_block(context, true, ticket)?;
    if let Some(ticket) = ticket {
        ticket.record_outcome(true);
    }
    let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
    state.held = true;
    state.owners.clear();
    state.recovery_owners.clear();
    state.owners.insert(owner.to_owned());
    state.last_release_error = None;
    state.owning_thread = Some(format!("{:?}", thread::current().id()));
    Ok(())
}

/// 处理按 owner 解锁：仍有其他有效 owner 时只移除本 owner；否则才调用 OS 解锁。
fn handle_unlock_owner(
    context: &WorkerContext,
    owner: &str,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    enum UnlockDecision {
        Noop,
        RetryReleased,
        ReleaseNow,
    }
    // 只在账本锁内计算决策并立即释放 guard，禁止持锁重入 `handle_retry_release` 造成自死锁。
    let decision = {
        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        let was_active = state.owners.remove(owner);
        if !was_active && state.recovery_owners.contains(owner) {
            UnlockDecision::RetryReleased
        } else if was_active && state.owners.is_empty() && (state.held || state.recovery_pending())
        {
            UnlockDecision::ReleaseNow
        } else {
            UnlockDecision::Noop
        }
    };
    match decision {
        UnlockDecision::Noop => return Ok(()),
        UnlockDecision::RetryReleased => return handle_retry_release(context, ticket),
        UnlockDecision::ReleaseNow => {}
    }
    match perform_block(context, false, ticket) {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.recovery_owners.insert(owner.to_owned());
            let drained = std::mem::take(&mut state.owners);
            state.recovery_owners.extend(drained);
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}

/// 处理强制全部解锁：失败时撤销全部有效 owner 并保留恢复集合供后续重试。
fn handle_unlock_all(context: &WorkerContext) -> Result<(), InfraError> {
    let needs_unlock = {
        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        if !state.held && !state.recovery_pending() {
            state.owners.clear();
            return Ok(());
        }
        true
    };
    if !needs_unlock {
        return Ok(());
    }
    match perform_block(context, false, None) {
        Ok(()) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            let drained = std::mem::take(&mut state.owners);
            state.recovery_owners.extend(drained);
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}

/// 恢复重试：若仍有有效 owner（如 A 失败后 B 正常加锁），绝不解除当前有效锁；仅无有效 owner 时重试。
fn handle_retry_release(
    context: &WorkerContext,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    let (pending, has_active) = {
        let state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        (state.recovery_pending(), state.has_active_lock())
    };
    if !pending {
        return Ok(());
    }
    if has_active {
        return Err(InfraError::Conflict {
            reason: "仍有有效物理输入锁持有者，已延后回收已撤销 owner 的恢复重试".to_owned(),
        });
    }
    match perform_block(context, false, ticket) {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}
