//! 无头被控端系统控制回执（含带请求序号权威账本回执）发送与动作映射（`session_control` 子模块）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{ControlMessage, ports::system::HostPowerControlPort};
use nndesk_protocol::SystemControlKind;
use nndesk_transport::IrohPeerTransport;
use tokio::sync::Mutex as AsyncMutex;

use super::proactive_push;
use crate::host_ext_handlers::WebRtcSessionSlot;

/// 将需要回执的 `ControlMessage` 映射到对应的 `SystemControlKind`。
pub(super) fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. }
        | ControlMessage::SetPrivacyMode { .. }
        | ControlMessage::TrackedSetPrivacyMode { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::LockRemoteInput { .. } | ControlMessage::TrackedLockRemoteInput { .. } => {
            Some(SystemControlKind::LockRemoteInput)
        }
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::DetachVirtualDisplay { .. } => {
            Some(SystemControlKind::DetachVirtualDisplay)
        }
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetVoiceIntercom { .. } => Some(SystemControlKind::VoiceIntercom),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        ControlMessage::RequestInputElevation => Some(SystemControlKind::EnableHostService),
        _ => None,
    }
}

/// 带请求序号的权威系统控制回执请求参数（合并 action/owner/序号/结果）。
pub(crate) struct TrackedSystemAckRequest<'a> {
    pub(crate) action: SystemControlKind,
    pub(crate) owner: Option<&'a str>,
    pub(crate) request_seq: u64,
    pub(crate) accepted: bool,
    pub(crate) detail: Option<String>,
}

/// 发送带请求序号的权威系统控制回执，携带被控端账本中的真实生效模式与恢复责任。
pub(crate) async fn send_system_control_ack_tracked(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    system_control: &Arc<dyn HostPowerControlPort>,
    mailbox: &proactive_push::ProactiveSecurityMailbox,
    ack_tx_lock: &Arc<AsyncMutex<()>>,
    reply: TrackedSystemAckRequest<'_>,
) {
    // 与主动推送重试任务共享每会话发射锁：采样快照、发送正常 ACK、清理陈旧脏标记原子串行，
    // 防止序号 0 主动推送插队重发早于正常 ACK 的旧快照。
    let _tx_guard = ack_tx_lock.lock().await;
    let action = reply.action;
    let observed_generation = mailbox.sample_generation_for(action);
    let live_snapshot = proactive_push::snapshot_from_port(system_control.as_ref());
    let recovery_pending = match action {
        SystemControlKind::PrivacyScreen => live_snapshot.privacy_recovery_pending,
        SystemControlKind::LockRemoteInput => match reply.owner {
            Some(owner) => system_control.input_lock_recovery_pending_for_owner(owner),
            None => live_snapshot.input_lock_recovery_pending,
        },
        _ => false,
    };
    let message = ControlMessage::SystemControlAckTracked {
        action,
        request_seq: reply.request_seq,
        accepted: reply.accepted,
        effective_privacy_mode: live_snapshot.effective_privacy_mode,
        input_locked: live_snapshot.input_locked,
        recovery_pending,
        detail: reply.detail,
    };
    let sent = webrtc_slot
        .send_control_prefer_p2p(peer, &message)
        .await
        .is_ok();
    if sent {
        mailbox.acknowledge_tracked_ack(action, live_snapshot, observed_generation);
    }
}

/// 非阻塞有序入队 `ControlMessage::SystemControlAck`（WebRTC P2P 就绪时优先走 `nndesk-ctrl`）。
pub(crate) fn enqueue_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot.try_enqueue_or_p2p(
        peer,
        ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        },
    );
}

pub(crate) async fn send_system_control_ack(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = webrtc_slot
        .send_control_prefer_p2p(
            peer,
            &ControlMessage::SystemControlAck {
                action,
                accepted,
                detail,
            },
        )
        .await;
}
