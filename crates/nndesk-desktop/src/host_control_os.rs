//! 桌面内嵌被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器：
//! - 将全部可能阻塞的 Win32/IddCx/OS 系统控制统一下沉至 `tokio::spawn` + 6 秒超时 + `spawn_blocking`；
//! - 支持多槽位 `AttachVirtualDisplay` / `DetachVirtualDisplay` / `RequestVirtualDisplay` / `RestoreDisplays`，
//!   轮询真实 DXGI 显示器清单对齐 `display_id` 并广播最新 `DisplayTopology`。
//!
//! @author kongweiguang

#[path = "host_control_elevation.rs"]
mod elevation;
#[path = "host_control_topology.rs"]
mod topology;
#[path = "host_control_os_virtual_display.rs"]
mod virtual_display;
pub(crate) use virtual_display::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_set_display_mode_op, spawn_virtual_display_op,
};

pub use elevation::{
    AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL, AUTO_SWITCH_QUIC_FLUSH_DELAY,
    PHYSICAL_DISPLAY_FALLBACK_USER_HINT, execute_input_elevation_with,
    finalize_elevation_success_with, is_physical_display_mode_mismatch,
};
pub(crate) use elevation::{
    spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_request_input_elevation_op,
    spawn_set_display_scale_op,
};

use std::sync::Arc;

use nndesk_proto::PrivacyScreenMode;
use nndesk_session_core::{
    AppError, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW, SECURITY_RESOURCE_INPUT_LOCK,
    SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandOutcome, SystemControlKind,
    compensate_privacy_mode_to_prior_mode, register_security_command,
    run_security_command_with_cancel,
};
use tracing::warn;

use crate::host_control::{
    ControlRxContext, HostPowerSessionGuard, TrackedSystemAckRequest, restore_power_guard_bounded,
    send_system_control_ack, send_system_control_ack_tracked,
};

pub(crate) use nndesk_host_runtime::session_control_os::{
    OS_CONTROL_OP_TIMEOUT, VIRTUAL_DISPLAY_OP_TIMEOUT, run_blocking_bounded,
    run_virtual_display_blocking_bounded,
};

/// 在独立后台任务中有界执行单项 OS 控制并在成功后更新守卫脏标记。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    spawn_system_ack_op_inner(ctx, kind, None, op_label, op, on_success);
}

/// 安全命令元数据：合并目标、请求序号、标签、owner 与受控拓扑围栏标志，统一凭证生命周期入口。
struct SecurityControlOpMeta {
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    owner: String,
    track_topology_transition: bool,
}

/// 隐私屏/物理输入锁专用安全命令执行器：凭证约束、超时撤销、迟到副作用立即补偿。
///
/// 设计原因：Windows 息屏防窥（`MonitorPowerOff`）会触发显示器上下电与身份重排，
/// 启用 `track_topology_transition` 时在命令执行及撤销补偿期间持有受控拓扑围栏，
/// 并在生效或撤销后登记待重置时间窗。
fn spawn_security_control_op<F, M, C>(
    ctx: Arc<ControlRxContext>,
    meta: SecurityControlOpMeta,
    op: F,
    on_success: M,
    compensate: C,
) where
    F: FnOnce(&nndesk_session_core::SecurityCommandTicket) -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
    C: Fn(&nndesk_session_core::SecurityCommandTicket) -> Result<(), AppError>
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
    let cancel_ctrl = ctx.cancel_ctrl.clone();
    let transition_guard =
        track_topology_transition.then(|| ctx.orchestrator.begin_controlled_topology_transition());
    tokio::spawn(async move {
        let outcome = run_security_command_with_cancel(
            credential,
            OS_CONTROL_OP_TIMEOUT,
            op,
            compensate,
            move || cancel_ctrl.is_cancelled(),
        )
        .await;
        let (accepted, detail) = match outcome {
            SecurityCommandOutcome::Applied => {
                on_success(&ctx.power_guard);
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
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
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
                send_system_control_ack_tracked(
                    &ctx.peer_ctrl,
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
                send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, kind, accepted, detail)
                    .await;
            }
        }
    });
}

/// 统一系统控制回执任务：旧消息维持无序号回执，带序号请求回传账本真实状态。
fn spawn_system_ack_op_inner<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    request_seq: Option<u64>,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.power_guard);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                match request_seq {
                    Some(seq) => {
                        send_system_control_ack_tracked(
                            &ctx.peer_ctrl,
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
                        send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, kind, true, None)
                            .await;
                    }
                }
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                match request_seq {
                    Some(seq) => {
                        send_system_control_ack_tracked(
                            &ctx.peer_ctrl,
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
                            &ctx.peer_ctrl,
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

/// 旧版布尔开关独立保留 `set_privacy_screen` 语义与独立凭证生命周期，避免改变既有后端审计序列。
pub(crate) fn spawn_privacy_screen_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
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
        move |ticket| sys.set_privacy_screen_with_ticket(enabled, ticket),
        move |guard| guard.mark_privacy_screen(enabled),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 异步派发 `PrivacyScreen` / `SetPrivacyMode` 精细防窥模式控制（独立凭证生命周期）。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlRxContext>, mode: PrivacyScreenMode) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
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
        move |ticket| sys.set_privacy_mode_with_ticket(mode, ticket),
        move |guard| guard.mark_privacy_screen(active),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 带请求序号的精细防窥模式控制，回执携带真实生效模式供主控端对账。
pub(crate) fn spawn_tracked_privacy_mode_op(
    ctx: Arc<ControlRxContext>,
    mode: PrivacyScreenMode,
    request_seq: u64,
) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    let compensate_sys = Arc::clone(&ctx.system_control);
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
        move |ticket| sys.set_privacy_mode_with_ticket(mode, ticket),
        move |guard| guard.mark_privacy_screen(active),
        move |ticket| {
            compensate_privacy_mode_to_prior_mode(compensate_sys.as_ref(), prior_mode, ticket)
        },
    );
}

/// 旧版物理键鼠锁定请求（独立凭证生命周期与 owner 隔离）。
pub(crate) fn spawn_lock_remote_input_op(ctx: Arc<ControlRxContext>, locked: bool) {
    let sys = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_sys = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: None,
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |ticket| sys.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |guard| guard.mark_input_locked(locked),
        move |ticket| {
            comp_sys.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}

/// 带请求序号的物理键鼠锁定请求（独立凭证生命周期与 owner 隔离）。
pub(crate) fn spawn_tracked_lock_remote_input_op(
    ctx: Arc<ControlRxContext>,
    locked: bool,
    request_seq: u64,
) {
    let sys = Arc::clone(&ctx.system_control);
    let owner = format!("host-session:{}", ctx.session_id.0);
    let owner_for_op = owner.clone();
    let owner_for_comp = owner.clone();
    let comp_sys = Arc::clone(&ctx.system_control);
    spawn_security_control_op(
        ctx,
        SecurityControlOpMeta {
            kind: SystemControlKind::LockRemoteInput,
            request_seq: Some(request_seq),
            op_label: "切换远端物理键鼠锁定状态",
            owner,
            track_topology_transition: false,
        },
        move |ticket| sys.set_input_locked_for_owner_with_ticket(locked, &owner_for_op, ticket),
        move |guard| guard.mark_input_locked(locked),
        move |ticket| {
            comp_sys.set_input_locked_for_owner_with_ticket(false, &owner_for_comp, ticket)
        },
    );
}
