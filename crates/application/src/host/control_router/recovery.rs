//! 被控端控制路由：显示器切换与运行期拓扑恢复确认。
//!
//! @author kongweiguang

use super::{
    RuntimeDisplayRecoveryBaseline, RuntimeDisplayRecoveryConfirmOutcome,
    RuntimeRecoveryNegotiationOutcome, recompute_session_negotiation,
};
use crate::{error::AppError, host::host_orchestrator::HostSessionOrchestrator};
use nndesk_domain::SessionId;
use nndesk_protocol::{ControlMessage, StreamNegotiation};

impl HostSessionOrchestrator {
    /// 在单把编排器状态锁内读取会话当前逻辑显示 ID、显式切屏修订号与是否存在排队中的显式切屏。
    ///
    /// 设计原因：将显示 ID 与显式切屏修订/排队标记置于同一锁快照内读取，避免恢复对账误把“显式切屏
    /// 选中了中间前驱 ID”或“显式切屏正排队等待 `runner_op_lock`”判为无竞争自动恢复。
    pub fn runtime_recovery_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<RuntimeDisplayRecoveryBaseline> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        Some(RuntimeDisplayRecoveryBaseline {
            active_display_id: entry.record.active_display_id,
            explicit_selection_revision: entry.explicit_display_selection_revision,
            has_pending_explicit_selection: entry
                .pending_explicit_display_selection_revision
                .is_some(),
        })
    }

    /// 仅当会话当前逻辑显示 ID 仍等于 `expected_display_id` 时清除排队中的显式切屏标记，
    /// 供物理运行器在显式切屏失败前消失等无法结算的路径清理状态而不覆写新目标。
    pub fn clear_pending_explicit_display_selection_if_matches(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.sessions.get_mut(&session_id)
            && entry.record.active_display_id == expected_display_id
        {
            entry.pending_explicit_display_selection_revision = None;
        }
    }

    /// 仅当逻辑显示 ID 与显式切屏修订号同时精确匹配且当前排队标记仍归属该修订时才清除 pending，
    /// 避免晚到的旧切屏失败（尤其 `1 → 2 → 1` 同 ID 回切）误清更新请求的所有权围栏。
    pub fn clear_pending_explicit_display_selection_if_revision(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
        expected_revision: u64,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.sessions.get_mut(&session_id)
            && entry.record.active_display_id == expected_display_id
            && entry.explicit_display_selection_revision == expected_revision
            && entry.pending_explicit_display_selection_revision == Some(expected_revision)
        {
            entry.pending_explicit_display_selection_revision = None;
        }
    }

    /// 在单次 state-lock 获取中原子鉴权并受理 `SwitchDisplay`，返回该次显式切屏独占的修订号。
    ///
    /// 设计原因：调用方将修订号贯穿至物理切屏结算与失败回退，确保 `1 → 2 → 1` 等同 ID 连续切屏下
    /// 迟到的旧请求无法清除或回滚新请求的状态。
    pub fn handle_switch_display_control(
        &self,
        session_id: SessionId,
        display_id: u16,
    ) -> Result<u64, AppError> {
        let message = ControlMessage::SwitchDisplay { display_id };
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        let purpose = entry.record.connection_purpose;
        if !purpose.allows_host_control(&message) {
            return Err(AppError::PermissionDenied(
                "该连接用途不允许此控制消息".into(),
            ));
        }
        if !entry.record.is_desktop_video_session() {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        entry.record.active_display_id = display_id;
        let rev = entry.explicit_display_selection_revision.wrapping_add(1);
        entry.explicit_display_selection_revision = rev;
        entry.pending_explicit_display_selection_revision = Some(rev);
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Ok(rev)
    }

    /// 仅当会话逻辑显示 ID、协商显示 ID 与显式切屏修订号全部精确匹配时返回权威 `StreamNegotiation`。
    pub fn session_negotiated_if_explicit_display_selection(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
        expected_revision: u64,
    ) -> Option<StreamNegotiation> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        if entry.record.active_display_id != expected_display_id
            || entry.record.negotiated.display_id != expected_display_id
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        Some(entry.record.negotiated.clone())
    }

    /// 在单把编排器状态锁内校验待发送/待重试的运行期恢复协商是否仍属于当前会话、
    /// 同一显式切屏修订号、无排队显式切屏，且当前拓扑在 `expected_display_id` 处仍绑定 `expected_device_name`。
    pub fn validated_runtime_recovery_negotiation(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
        expected_device_name: &str,
        expected_explicit_selection_revision: u64,
        last_validated_topology_generation: u64,
    ) -> RuntimeRecoveryNegotiationOutcome {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get(&session_id) else {
            return RuntimeRecoveryNegotiationOutcome::Superseded;
        };
        if entry.pending_explicit_display_selection_revision.is_some()
            || entry.explicit_display_selection_revision != expected_explicit_selection_revision
            || entry.record.active_display_id != expected_display_id
        {
            return RuntimeRecoveryNegotiationOutcome::Superseded;
        }
        let expected_name = expected_device_name.trim();
        let matches_topology = !expected_name.is_empty()
            && guard.config.displays.iter().any(|d| {
                d.id == expected_display_id
                    && !d.name.trim().is_empty()
                    && d.name.trim().eq_ignore_ascii_case(expected_name)
            });
        if !matches_topology {
            return RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch;
        }
        let topology_generation = guard.topology_generation;
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return RuntimeRecoveryNegotiationOutcome::Superseded;
        };
        if entry.record.negotiated.display_id != expected_display_id
            || topology_generation != last_validated_topology_generation
        {
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        RuntimeRecoveryNegotiationOutcome::Ready {
            topology_generation,
            negotiation: entry.record.negotiated.clone(),
        }
    }

    /// 在单把编排器状态锁内原子校验会话、显式切屏修订号、排队中的显式切屏标记、前驱逻辑显示 ID 集合、
    /// 拓扑代际与恢复目标 `(id, device_name)`，校验全部通过后才迁移 `active_display_id` 并基于同一快照重算 `StreamNegotiation`。
    ///
    /// 返回语义：
    /// - `Superseded`：会话已消失、存在排队中的显式切屏、显式切屏修订号已推进或当前逻辑目标已不在
    ///   `expected_previous_display_ids` 内（已被显式切屏取代，含切到合并恢复中间前驱 ID 的情形）；
    /// - `StaleTopology`：设备名为空、拓扑代际变化或目标槽位设备名不匹配（调用方必须保留恢复事件等待下一拍重试）。
    pub fn confirm_runtime_display_recovery(
        &self,
        session_id: SessionId,
        expected_previous_display_ids: &[u16],
        expected_explicit_selection_revision: u64,
        recovered_display_id: u16,
        expected_device_name: &str,
        expected_topology_generation: u64,
    ) -> RuntimeDisplayRecoveryConfirmOutcome {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get(&session_id) else {
            return RuntimeDisplayRecoveryConfirmOutcome::Superseded;
        };
        if entry.pending_explicit_display_selection_revision.is_some()
            || entry.explicit_display_selection_revision != expected_explicit_selection_revision
            || !expected_previous_display_ids.contains(&entry.record.active_display_id)
        {
            return RuntimeDisplayRecoveryConfirmOutcome::Superseded;
        }
        let expected_name = expected_device_name.trim();
        if expected_name.is_empty() || guard.topology_generation != expected_topology_generation {
            return RuntimeDisplayRecoveryConfirmOutcome::StaleTopology;
        }
        let matches_topology = guard.config.displays.iter().any(|d| {
            d.id == recovered_display_id
                && !d.name.trim().is_empty()
                && d.name.trim().eq_ignore_ascii_case(expected_name)
        });
        if !matches_topology {
            return RuntimeDisplayRecoveryConfirmOutcome::StaleTopology;
        }
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return RuntimeDisplayRecoveryConfirmOutcome::Superseded;
        };
        if entry.record.active_display_id != recovered_display_id
            || entry.record.negotiated.display_id != recovered_display_id
        {
            entry.record.active_display_id = recovered_display_id;
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        RuntimeDisplayRecoveryConfirmOutcome::Confirmed(entry.record.negotiated.clone())
    }

    /// 仅当逻辑 `active_display_id` 与显式切屏修订号同时精确匹配时，原子提交采集端真实确认的
    /// `actual_display_id`（允许合法物理重编号）并仅清除同一修订的 pending 标记。
    pub fn confirm_explicit_display_switch_if_matches(
        &self,
        session_id: SessionId,
        requested_display_id: u16,
        expected_revision: u64,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != requested_display_id
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        if entry.pending_explicit_display_selection_revision == Some(expected_revision) {
            entry.pending_explicit_display_selection_revision = None;
        }
        if actual_display_id != requested_display_id
            || entry.record.negotiated.display_id != actual_display_id
        {
            entry.record.active_display_id = actual_display_id;
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        Some(entry.record.negotiated.clone())
    }

    /// 仅当逻辑 `active_display_id` 仍为失败目标且修订号精确匹配时，清除同修订 pending 标记；
    /// 若 `expected_failed_target != actual_display_id` 则回退至采集端实际仍在抓取的 `actual_display_id`。
    pub fn reconcile_explicit_display_switch_if_matches(
        &self,
        session_id: SessionId,
        expected_failed_target: u16,
        expected_revision: u64,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != expected_failed_target
            || entry.explicit_display_selection_revision != expected_revision
        {
            return None;
        }
        if entry.pending_explicit_display_selection_revision == Some(expected_revision) {
            entry.pending_explicit_display_selection_revision = None;
        }
        if expected_failed_target == actual_display_id {
            return None;
        }
        entry.record.active_display_id = actual_display_id;
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Some(entry.record.negotiated.clone())
    }

    /// ABR 专用确认提交：仅当不存在任何排队中的显式切屏且逻辑目标仍为 `requested_display_id` 时才提交，
    /// 防止后台 ABR 自动纠偏在显式切屏结算前越权清掉 pending 围栏或抢先发布错误目标。
    pub fn confirm_abr_display_if_no_pending_explicit(
        &self,
        session_id: SessionId,
        requested_display_id: u16,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.pending_explicit_display_selection_revision.is_some()
            || entry.record.active_display_id != requested_display_id
        {
            return None;
        }
        if actual_display_id != requested_display_id
            || entry.record.negotiated.display_id != actual_display_id
        {
            entry.record.active_display_id = actual_display_id;
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        Some(entry.record.negotiated.clone())
    }

    /// ABR 专用回退收敛：仅当无排队显式切屏且逻辑目标仍等于失败目标（且与实际屏不同）时才回退。
    pub fn reconcile_abr_display_if_no_pending_explicit(
        &self,
        session_id: SessionId,
        expected_failed_target: u16,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.pending_explicit_display_selection_revision.is_some()
            || entry.record.active_display_id != expected_failed_target
            || expected_failed_target == actual_display_id
        {
            return None;
        }
        entry.record.active_display_id = actual_display_id;
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Some(entry.record.negotiated.clone())
    }

    /// 仅当编排器逻辑 `active_display_id` 仍等于 `requested_display_id` 时，原子提交采集端真实确认的
    /// `actual_display_id`（允许合法物理重编号，同时拦截已被新切屏取代的迟到确认）并清除排队中的显式切屏标记，
    /// 确保返回的权威 `StreamNegotiation.display_id` 严格等于 `actual_display_id`。
    pub fn confirm_active_display_if_matches(
        &self,
        session_id: SessionId,
        requested_display_id: u16,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != requested_display_id {
            return None;
        }
        entry.pending_explicit_display_selection_revision = None;
        if actual_display_id != requested_display_id
            || entry.record.negotiated.display_id != actual_display_id
        {
            entry.record.active_display_id = actual_display_id;
            recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        }
        Some(entry.record.negotiated.clone())
    }

    /// 仅当编排器逻辑 `active_display_id` 仍停留在失败目标上时，清除排队中的显式切屏标记，
    /// 并将其回退至采集线程实际仍在抓取的 `actual_display_id` 重算会话协商参数。
    ///
    /// 并发约束：通过比较 `expected_failed_target` 避免晚到的旧切屏失败覆写用户随后发起的新切屏目标；
    /// 即使 `expected_failed_target == actual_display_id`，也必须在持锁匹配后清除排队中的显式切屏标记。
    pub fn reconcile_active_display_if_matches(
        &self,
        session_id: SessionId,
        expected_failed_target: u16,
        actual_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.active_display_id != expected_failed_target {
            return None;
        }
        entry.pending_explicit_display_selection_revision = None;
        if expected_failed_target == actual_display_id {
            return None;
        }
        entry.record.active_display_id = actual_display_id;
        recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
        Some(entry.record.negotiated.clone())
    }

    /// 仅当会话当前逻辑 `active_display_id` 及其协商结果的 `display_id` 仍精确等于 `expected_display_id` 时，
    /// 返回最新权威 `StreamNegotiation`，用于在异步发送回滚纠偏 `NegotiateStream` 前拦截过期推送。
    pub fn session_negotiated_if_active_display(
        &self,
        session_id: SessionId,
        expected_display_id: u16,
    ) -> Option<StreamNegotiation> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        if entry.record.active_display_id != expected_display_id
            || entry.record.negotiated.display_id != expected_display_id
        {
            return None;
        }
        Some(entry.record.negotiated.clone())
    }
}
