//! 单应用窗口壳状态、待确认激活回滚快照与请求根选择辅助。
//! @author kongweiguang

use super::{
    FrameSlot, Snapshot, Status,
    bridge::{Bridge, InputContinuity, Ticket},
    policy,
    routing::Router,
    state,
};
use nndesk_domain::{QuickLaunchApp, SessionId};
use nndesk_protocol::RemoteAppWindowDescriptor;
use nndesk_ui::{AppWindowCandidate, AppWindowControlState};
use std::{collections::BTreeMap, sync::Arc};

/// 一次待确认激活状态迁移的可回滚快照，写失败时恢复旧目标与受影响壳的原控制态。
pub(super) struct ActivationTransition {
    pub(super) previous: Option<state::PendingActivation>,
    pub(super) previous_controls: BTreeMap<SessionId, AppWindowControlState>,
}

pub(super) struct WindowState {
    pub(super) app: QuickLaunchApp,
    pub(super) snapshot: Snapshot,
    pub(super) frames: Option<FrameSlot>,
    pub(super) ticket: Option<Ticket>,
    pub(super) continuity: Option<InputContinuity>,
    pub(super) paused_slot: Option<u16>,
    pub(super) request: Option<u64>,
    pub(super) request_reattach: bool,
    pub(super) candidate_request: Option<u64>,
    pub(super) candidates: Vec<u64>,
    pub(super) bridge: Arc<Bridge>,
}

impl WindowState {
    /// 输入连续链与窗口命令票据是独立生命周期：软/硬暂停只撤销连续链，不撤掉命令票据。
    pub(super) fn set_continuity(&mut self, continuity: Option<InputContinuity>) {
        if let Some(current) = continuity {
            self.snapshot.input_epoch = current.input_epoch;
            if let Some(ticket) = &mut self.ticket {
                ticket.input_epoch = current.input_epoch;
            }
        } else {
            self.snapshot.input_epoch = 0;
            if let Some(ticket) = &mut self.ticket {
                ticket.input_epoch = 0;
            }
        }
        self.continuity = continuity;
    }

    /// 窗口命令只校验当前票据；输入连续链终止不得连带禁用继续控制、恢复窗口和激活画面。
    pub(super) fn command_ticket_matches(&self, ticket: Ticket) -> bool {
        self.ticket == Some(ticket)
    }

    /// 进入候选阶段后只允许用户选择远端已有窗口，不允许再次隐式启动。
    pub(super) fn set_candidates(&mut self, request_id: u64, list: Vec<RemoteAppWindowDescriptor>) {
        self.candidate_request = Some(request_id);
        self.candidates = list.iter().map(|item| item.window_id).collect();
        self.snapshot.status = Status::SelectCandidate {
            app_name: self.app.name.clone(),
            candidates: list
                .into_iter()
                .map(|item| AppWindowCandidate {
                    window_id: item.window_id,
                    title: item.title,
                })
                .collect(),
        };
    }

    /// 候选属于旧连接，撤销后保留失败入口供用户决定是否重试。
    pub(super) fn expire_candidates(&mut self) -> bool {
        let expired = self.candidate_request.take().is_some();
        if expired {
            self.candidates.clear();
            self.snapshot.status = Status::LaunchFailed {
                message: "选窗已过期，请重试".into(),
            };
        }
        expired
    }

    /// 占用单窗重试资格，避免连接中重复事件再次发送请求。
    pub(super) fn prepare_retry(&mut self) -> Option<bool> {
        if !policy::may_retry_app(&self.snapshot.status, self.request.is_some()) {
            return None;
        }
        if matches!(self.snapshot.status, Status::RemoteClosed { .. }) {
            self.request_reattach = false;
        }
        let reattach = self.request_reattach;
        self.snapshot.status = Status::Connecting {
            stage: "正在连接设备".into(),
        };
        Some(reattach)
    }
}

/// 同应用旧副壳无法安全对应候选实例，进入候选时一并回收。
pub(super) fn take_unattached_siblings(
    router: &mut Router,
    windows: &mut BTreeMap<SessionId, WindowState>,
    root: SessionId,
) -> Vec<SessionId> {
    let siblings = router.unattached_siblings(root);
    for shell in &siblings {
        router.remove(*shell);
        windows.remove(shell);
    }
    siblings
}

/// 每个活跃应用最多发送一个请求，失败壳只能由用户显式重试。
pub(super) fn request_roots(windows: &BTreeMap<SessionId, WindowState>) -> Vec<(SessionId, bool)> {
    let mut selected = std::collections::HashSet::new();
    windows
        .iter()
        .filter_map(|(id, state)| {
            (!policy::preserve_launch_failure(&state.snapshot.status)
                && selected.insert(state.app.app_id.clone()))
            .then_some((*id, state.request_reattach))
        })
        .collect()
}
