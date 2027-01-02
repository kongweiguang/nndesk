//! 安全命令阻塞执行器与代次受控的迟到补偿入口。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use nndesk_domain::PrivacyScreenMode;

use crate::{AppError, ports::system::HostPowerControlPort};

use super::{
    credential::{SecurityCommandCredential, SecurityCommandTicket},
    ownership::clear_security_resource_ownership,
    registry::{
        ExecutionScopeGuard, mark_compensation_recovery, revoke_security_commands_for_owner,
    },
};

/// 补偿执行结果：跳过表示已被更新代次接管，必须保留新代次状态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCompensationOutcome {
    /// 当前代次不再持有撤销补偿责任，未执行补偿。
    SkippedSuperseded,
    /// 补偿执行成功。
    Applied,
    /// 补偿执行失败（已登记会话恢复责任）。
    Failed(String),
}

/// 在阻塞线程中执行一次代次受控的迟到补偿；仅当仍属被撤销且未被接管的 `(owner, generation)` 才调用。
pub fn compensate_security_command_if_revoked<C>(
    credential: &SecurityCommandCredential,
    compensate: C,
) -> SecurityCompensationOutcome
where
    C: FnOnce() -> Result<(), AppError>,
{
    compensate_security_command_if_revoked_with_ticket(credential, |_ticket| compensate())
}

/// 带显式补偿票据的迟到补偿执行入口：票据随平台执行队列传递并在 OS 副作用前复核。
pub fn compensate_security_command_if_revoked_with_ticket<C>(
    credential: &SecurityCommandCredential,
    compensate: C,
) -> SecurityCompensationOutcome
where
    C: FnOnce(&SecurityCommandTicket) -> Result<(), AppError>,
{
    if !credential.claim_compensation() {
        return SecurityCompensationOutcome::SkippedSuperseded;
    }
    let ticket = SecurityCommandTicket::compensation(credential);
    let _scope = ExecutionScopeGuard::enter(credential.clone(), true);
    match compensate(&ticket) {
        Ok(()) => {
            if !credential
                .inner
                .compensation_restored_active
                .load(Ordering::Acquire)
            {
                clear_security_resource_ownership(&credential.inner.owner, credential.inner.target);
            }
            SecurityCompensationOutcome::Applied
        }
        Err(err) => {
            mark_compensation_recovery(credential);
            SecurityCompensationOutcome::Failed(err.to_string())
        }
    }
}

/// 外层隐私屏迟到补偿目标：仅原模式为 Off 时关闭，否则回退恢复原 Active 模式并保留归属。
pub fn compensate_privacy_mode_to_prior_mode(
    system_control: &dyn HostPowerControlPort,
    prior_mode: PrivacyScreenMode,
    ticket: &SecurityCommandTicket,
) -> Result<(), AppError> {
    if prior_mode == PrivacyScreenMode::Off {
        system_control.set_privacy_mode_with_ticket(PrivacyScreenMode::Off, ticket)
    } else {
        system_control.set_privacy_mode_with_ticket(prior_mode, ticket)?;
        ticket.mark_compensation_active_target();
        Ok(())
    }
}

/// 安全命令最终观测结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityCommandOutcome {
    /// 凭证有效且原生操作成功。
    Applied,
    /// 执行前发现凭证已撤销/过期/被新代次接管，未产生任何系统副作用。
    AbortedBeforeEffect,
    /// 原生调用后确认凭证已撤销/过期，并已按代次执行补偿恢复（被新代次接管时跳过补偿）。
    RevokedAfterEffect {
        op_error: Option<String>,
        compensation_error: Option<String>,
    },
    /// 凭证仍有效但原生操作失败。
    Failed(String),
    /// 外层超时已撤销凭证；迟到阻塞任务若已产生副作用会自行按代次补偿。
    TimedOut,
}

/// 仅将补偿失败映射为错误文本，已跳过或成功返回 `None`。
fn compensation_error_from_outcome(outcome: SecurityCompensationOutcome) -> Option<String> {
    match outcome {
        SecurityCompensationOutcome::Failed(err) => Some(err),
        SecurityCompensationOutcome::Applied | SecurityCompensationOutcome::SkippedSuperseded => {
            None
        }
    }
}

/// 在独立阻塞任务中执行外层迟到补偿，避免阻塞异步运行时线程。
async fn compensate_outer_async<C>(
    credential: &SecurityCommandCredential,
    compensate: Arc<C>,
) -> Option<String>
where
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
{
    let credential_for_task = credential.clone();
    match tokio::task::spawn_blocking(move || {
        compensate_security_command_if_revoked_with_ticket(&credential_for_task, |ticket| {
            compensate(ticket)
        })
    })
    .await
    {
        Ok(outcome) => compensation_error_from_outcome(outcome),
        Err(err) => Some(format!("补偿阻塞任务异常终止：{err}")),
    }
}

/// 在阻塞任务中执行安全命令：进入副作用前与原生调用后均校验活跃 `(owner, generation)`；
/// 超时立即撤销凭证，迟到完成若仍属被撤销代次则通过 `spawn_blocking` 执行补偿恢复。
pub async fn run_security_command<F, C>(
    credential: SecurityCommandCredential,
    timeout: Duration,
    op: F,
    compensate: C,
) -> SecurityCommandOutcome
where
    F: FnOnce(&SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
{
    run_security_command_with_cancel(credential, timeout, op, compensate, || false).await
}

/// 带外部取消谓词的安全命令执行器：在释放 `finished` 标记前复核会话级取消信号，
/// 确保“副作用刚完成同时会话断开”场景能真实触发撤销补偿而非因提前 `mark_finished` 变成死路径。
pub async fn run_security_command_with_cancel<F, C, S>(
    credential: SecurityCommandCredential,
    timeout: Duration,
    op: F,
    compensate: C,
    should_cancel: S,
) -> SecurityCommandOutcome
where
    F: FnOnce(&SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    C: Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync + 'static,
    S: Fn() -> bool + Send + Sync + 'static,
{
    let compensate = Arc::new(compensate);
    let should_cancel = Arc::new(should_cancel);
    let worker_credential = credential.clone();
    let worker_compensate = Arc::clone(&compensate);
    let worker_should_cancel = Arc::clone(&should_cancel);
    let mut handle = tokio::task::spawn_blocking(move || {
        if worker_should_cancel() {
            let _ = worker_credential.cancel("会话已断开");
            revoke_security_commands_for_owner(&worker_credential.inner.owner);
            worker_credential.mark_finished();
            return SecurityCommandOutcome::AbortedBeforeEffect;
        }
        if !worker_credential.can_apply_side_effect_at(Instant::now()) {
            worker_credential.mark_finished();
            return SecurityCommandOutcome::AbortedBeforeEffect;
        }
        worker_credential.mark_started();
        let op_result = {
            let _scope = ExecutionScopeGuard::enter(worker_credential.clone(), false);
            let ticket = SecurityCommandTicket::effect(&worker_credential);
            op(&ticket)
        };
        let cancelled_during_op = worker_should_cancel();
        if cancelled_during_op || !worker_credential.can_apply_side_effect_at(Instant::now()) {
            if cancelled_during_op {
                let _ = worker_credential.cancel("会话已断开");
                revoke_security_commands_for_owner(&worker_credential.inner.owner);
            } else if !worker_credential.is_cancelled() {
                let _ = worker_credential.cancel("安全命令执行超过截止时间");
            }
            if op_result.is_err() && !worker_credential.effect_committed() {
                worker_credential.mark_finished();
                return SecurityCommandOutcome::AbortedBeforeEffect;
            }
            let compensation_error = compensation_error_from_outcome(
                compensate_security_command_if_revoked_with_ticket(&worker_credential, |ticket| {
                    worker_compensate(ticket)
                }),
            );
            worker_credential.mark_finished();
            return SecurityCommandOutcome::RevokedAfterEffect {
                op_error: op_result.err().map(|err| err.to_string()),
                compensation_error,
            };
        }
        match op_result {
            Ok(()) => SecurityCommandOutcome::Applied,
            Err(err) => {
                worker_credential.mark_finished();
                SecurityCommandOutcome::Failed(err.to_string())
            }
        }
    });
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(SecurityCommandOutcome::Applied)) => {
            let caller_cancelled = should_cancel();
            if !caller_cancelled && credential.can_apply_side_effect_at(Instant::now()) {
                credential.mark_finished();
                SecurityCommandOutcome::Applied
            } else {
                if caller_cancelled {
                    let _ = credential.cancel("会话已断开");
                    revoke_security_commands_for_owner(&credential.inner.owner);
                } else if !credential.is_cancelled() {
                    let _ = credential.cancel("安全命令超过截止时间");
                }
                let compensation_error = compensate_outer_async(&credential, compensate).await;
                credential.mark_finished();
                SecurityCommandOutcome::RevokedAfterEffect {
                    op_error: None,
                    compensation_error,
                }
            }
        }
        Ok(Ok(outcome)) => {
            credential.mark_finished();
            outcome
        }
        Ok(Err(join_err)) => {
            credential.mark_finished();
            SecurityCommandOutcome::Failed(format!("安全命令阻塞任务异常终止：{join_err}"))
        }
        Err(_) => {
            let _ = credential.cancel("安全命令执行超时");
            let watcher_credential = credential.clone();
            let watcher_compensate = Arc::clone(&compensate);
            tokio::spawn(async move {
                if let Ok(SecurityCommandOutcome::Applied) = handle.await {
                    let _ = compensate_outer_async(&watcher_credential, watcher_compensate).await;
                }
                watcher_credential.mark_finished();
            });
            SecurityCommandOutcome::TimedOut
        }
    }
}
