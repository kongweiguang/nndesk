//! 桌面内嵌被控端主动安全状态推送邮箱薄适配，单一真值实现已收口至 `nndesk_host_runtime::proactive_push`。
//!
//! @author kongweiguang

use std::sync::Arc;

use super::ControlRxContext as ControlContext;
pub(super) use nndesk_host_runtime::proactive_push::{
    ProactivePushDeps, ProactivePushTaskGuard, ProactiveSecurityMailbox, snapshot_from_port,
};

/// 启动桌面内嵌被控端主动安全状态推送工作器，复用 `nndesk_host_runtime::proactive_push`。
pub(super) fn spawn_proactive_security_push_worker(
    ctx: Arc<ControlContext>,
    mailbox: ProactiveSecurityMailbox,
) -> ProactivePushTaskGuard {
    let webrtc_slot = ctx.webrtc_slot.clone();
    let peer = Arc::clone(&ctx.peer_ctrl);
    let deps = ProactivePushDeps {
        cancel: ctx.cancel_ctrl.clone(),
        session_id: ctx.session_id,
        orchestrator: Arc::clone(&ctx.orchestrator),
        system_control: Arc::clone(&ctx.system_control),
        security_ack_tx_lock: Arc::clone(&ctx.security_ack_tx_lock),
        try_enqueue: Arc::new(move |msg| webrtc_slot.try_enqueue_or_p2p(&peer, msg)),
    };
    nndesk_host_runtime::proactive_push::spawn_proactive_security_push_worker(deps, mailbox)
}
