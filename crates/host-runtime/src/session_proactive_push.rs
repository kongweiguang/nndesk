//! 无头被控端主动安全状态推送邮箱薄适配，单一真值实现已收口至 `crate::proactive_push`。
//!
//! @author kongweiguang

use std::sync::Arc;

use super::ControlContext;
pub(super) use crate::proactive_push::{
    ProactivePushDeps, ProactivePushTaskGuard, ProactiveSecurityMailbox, snapshot_from_port,
};
#[cfg(test)]
use crate::proactive_push::{PendingPush, ProactiveSecuritySnapshot};
#[cfg(test)]
use nndesk_application::SystemControlKind;
#[cfg(test)]
use nndesk_domain::PrivacyScreenMode;

#[cfg(test)]
#[path = "../tests/units/proactive_security_mailbox.rs"]
mod mailbox_tests;

/// 启动无头被控端主动安全状态推送工作器，复用 `crate::proactive_push` 单一真值实现。
pub(super) fn spawn_proactive_security_push_worker(
    ctx: Arc<ControlContext>,
    mailbox: ProactiveSecurityMailbox,
) -> ProactivePushTaskGuard {
    let webrtc_slot = ctx.webrtc_slot.clone();
    let peer = Arc::clone(&ctx.peer);
    let deps = ProactivePushDeps {
        cancel: ctx.cancel.clone(),
        session_id: ctx.session_id,
        orchestrator: Arc::clone(&ctx.orchestrator),
        system_control: Arc::clone(&ctx.system_control),
        security_ack_tx_lock: Arc::clone(&ctx.security_ack_tx_lock),
        try_enqueue: Arc::new(move |msg| webrtc_slot.try_enqueue_or_p2p(&peer, msg)),
    };
    crate::proactive_push::spawn_proactive_security_push_worker(deps, mailbox)
}
