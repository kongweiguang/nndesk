//! 无头被控端隐私屏与物理输入锁安全命令执行器（`session_control_os` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    AppError, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW, SECURITY_RESOURCE_INPUT_LOCK,
    SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandOutcome,
    compensate_privacy_mode_to_prior_mode, register_security_command,
    run_security_command_with_cancel,
};
use nndesk_domain::PrivacyScreenMode;
use nndesk_protocol::SystemControlKind;
use tracing::warn;

use super::{OS_CONTROL_OP_TIMEOUT, run_blocking_bounded};
use crate::session_control::{
    ControlContext, SessionControlState, TrackedSystemAckRequest, restore_system_control_bounded,
    send_system_control_ack,
};

/// 安全命令元数据：合并目标、请求序号、标签、owner 及是否涉及受控显示拓扑变更围栏。
struct SecurityControlOpMeta {
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    owner: String,
    track_topology_transition: bool,
}

/// 隐私屏/物理输入锁专用安全命令执行器：凭证约束、超时撤销与迟到副作用补偿。
///
/// 设计原因：Windows 息屏防窥（`MonitorPowerOff`）会触发显示器上下电与身份重排，
/// 启用 `track_topology_transition` 时在命令执行及撤销补偿期间持有受控拓扑围栏，
/// 并在生效或撤销后登记待重置时间窗。
fn spawn_security_control_op<F, M, C>(
    ctx: Arc<ControlContext>,
    meta: SecurityControlOpMeta,
    on_success: M,
    op: F,
    compensate: C,
) where
    F: FnOnce(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
    C: Fn(&nndesk_application::SecurityCommandTicket) -> Result<(), AppError>
        + Send
        + Sync
        + 'static,
{
    let SecurityControlOpMeta {
        kind,
        request_seq,
        op_label,
        owner,
        track_topology_transition,
    } = meta;
    let canonical_target = match kind {
        SystemControlKind::PrivacyScreen => SECURITY_RESOURCE_PRIVACY_SCREEN,
        SystemControlKind::LockRemoteInput => SECURITY_RESOURCE_INPUT_LOCK,
        _ => op_label,
    };
    let credential = register_security_command(&owner, canonical_target, OS_CONTROL_OP_TIMEOUT);
    let cancel_token = ctx.cancel.clone();
    let transition_guard =
        track_topology_transition.then(|| ctx.orchestrator.begin_controlled_topology_transition());
    tokio::spawn(async move {
        let outcome = run_security_command_with_cancel(
            credential,
            OS_CONTROL_OP_TIMEOUT,
            op,
            compensate,
            move || cancel_token.is_cancelled(),
        )
        .await;
        let (accepted, detail) = match outcome {
            SecurityCommandOutcome::Applied => {
                on_success(&ctx.control_state);
                if track_topology_transition {
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                (true, None)
            }
            SecurityCommandOutcome::Failed(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                (false, Some(reason))
            }
            SecurityCommandOutcome::AbortedBeforeEffect => (
                false,
                Some(format!("{op_label}在产生系统副作用前已超时/撤销，未执行")),
            ),
            SecurityCommandOutcome::RevokedAfterEffect {
                op_error,
                compensation_error,
            } => {
                if ctx.cancel.is_cancelled() {
                    restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                        true,
                    )
                    .await;
                }
                if track_topology_transition {
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                warn!(
                    session_id = %ctx.session_id,
                    action = ?kind,
                    op_error = op_error.as_deref().unwrap_or(""),
                    compensation_error = compensation_error.as_deref().unwrap_or(""),
                    "{op_label}调用后凭证已撤销，已触发补偿恢复"
                );
                let detail = match (op_error, compensation_error) {
                    (_, Some(comp)) => format!("安全命令已撤销，且补偿恢复失败：{comp}"),
                    (Some(op), None) => format!("安全命令已撤销且原操作失败：{op}"),
                    (None, None) => "安全命令已撤销，迟到副作用已补偿恢复".to_owned(),
                };
                (false, Some(detail))
            }
            SecurityCommandOutcome::TimedOut => {
                if track_topology_transition {
                    // 超时后台监听任务仍可能在阻塞调用结束后触发迟到生效与补偿，登记待重置窗以允许后续身份变化自愈。
                    ctx.orchestrator.mark_controlled_topology_reset_pending(
                        DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                    );
                }
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}执行超时，已撤销命令凭证");
                (
                    false,
                    Some(format!(
                        "{op_label}执行超时（6s），已撤销凭证并禁止迟到生效"
                    )),
                )
            }
        };
        drop(transition_guard);
        match request_seq {
            Some(seq) => {
                crate::session_control::send_system_control_ack_tracked(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    &ctx.system_control,
                    &ctx.proactive_push_mailbox,
                    &ctx.security_ack_tx_lock,
                    TrackedSystemAckRequest {
                        action: kind,
                        owner: Some(&owner),
                        request_seq: seq,
                        accepted,
                        detail,
                    },
                )
                .await;
            }
            None => {
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, accepted, detail).await;
            }
        }
    });
}

/// 统一系统控制回执任务：旧消息维持无序号回执，带序号请求回传账本真实状态。
pub(super) fn spawn_system_ack_op_inner<F, M>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    on_success: M,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.control_state);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                        true,
                    )
                    .await;
                    return;
                }
                match request_seq {
                    Some(seq) => {
                        crate::session_control::send_system_control_ack_tracked(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: true,
                                detail: None,
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, true, None)
                            .await;
                    }
                }
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                match request_seq {
                    Some(seq) => {
                        crate::session_control::send_system_control_ack_tracked(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action: kind,
                                owner: None,
                                request_seq: seq,
                                accepted: false,
                                detail: Some(reason),
                            },
                        )
                        .await;
                    }
                    None => {
                        send_system_control_ack(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            kind,
                            false,
                            Some(reason),
                        )
                        .await;
                    }
                }
            }
        }
    });
}

/// 旧版布尔开关独立保留 `set_privacy_screen` 语义与独立凭证生命周期。
/// 补偿按切换前 `prior_mode` 回退：仅原模式为 Off 时关闭，已有 Active 幕布二次切换时恢复原模式而非全局 Off。
pub(crate) fn spawn_privacy_screen_op(ctx: Arc<ControlContext>, enabled: bool) {
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "开关远端防窥黑屏",
            owner,
            track_topology_transition: cfg!(windows)
                && prior_mode == PrivacyScreenMode::MonitorPowerOff,
        },
        move |state| state.privacy_screen_active.store(enabled, Ordering::SeqCst),
        move |ticket| control.set_privacy_screen_with_ticket(enabled, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 精细防窥模式切换：迟到补偿按 `prior_mode` 回退，绝不盲目全局 Off 误关原有 Active 幕布。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlContext>, mode: PrivacyScreenMode) {
    let target_active = mode != PrivacyScreenMode::Off;
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: None,
            op_label: "切换远端防窥模式",
            owner,
            track_topology_transition: cfg!(windows)
                && (prior_mode == PrivacyScreenMode::MonitorPowerOff
                    || mode == PrivacyScreenMode::MonitorPowerOff),
        },
        move |state| {
            state
                .privacy_screen_active
                .store(target_active, Ordering::SeqCst);
        },
        move |ticket| control.set_privacy_mode_with_ticket(mode, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 带请求序号的精细防窥模式控制，回执携带真实生效模式供主控端对账。
/// 补偿同样按 `prior_mode` 回退，二次切换超时不得误关原幕布。
pub(crate) fn spawn_tracked_privacy_mode_op(
    ctx: Arc<ControlContext>,
    mode: PrivacyScreenMode,
    request_seq: u64,
) {
    let target_active = mode != PrivacyScreenMode::Off;
    let control = Arc::clone(&ctx.system_control);
    let compensate_control = Arc::clone(&ctx.system_control);
    let prior_mode = ctx.system_control.effective_privacy_mode();
    let owner = format!("host-session:{}", ctx.session_id.0);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::PrivacyScreen,
            request_seq: Some(request_seq),
            op_label: "切换远端防窥模式",
            owner,
            track_topology_transition: cfg!(windows)
                && (prior_mode == PrivacyScreenMode::MonitorPowerOff
                    || mode == PrivacyScreenMode::MonitorPowerOff),
        },
        move |state| {
            state
                .privacy_screen_active
                .store(target_active, Ordering::SeqCst);
        },
        move |ticket| control.set_privacy_mode_with_ticket(mode, ticket),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_control.as_ref(), prior_mode, ticket)
        },
    );
}

/// 旧版物理键鼠锁定请求（独立凭证与 owner 隔离）。
pub(crate) fn spawn_lock_remote_input_op(ctx: Arc<ControlContext>, locked: bool) {
    let control = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_control = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: None,
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |state| state.input_locked_active.store(locked, Ordering::SeqCst),
        move |ticket| control.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |ticket| {
            comp_control.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

/// 带请求序号的物理键鼠锁定请求（独立凭证与 owner 隔离）。
pub(crate) fn spawn_tracked_lock_remote_input_op(
    ctx: Arc<ControlContext>,
    locked: bool,
    request_seq: u64,
) {
    let control = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_control = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: Some(request_seq),
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |state| state.input_locked_active.store(locked, Ordering::SeqCst),
        move |ticket| control.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |ticket| {
            comp_control.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}
