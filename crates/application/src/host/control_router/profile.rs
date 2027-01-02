//! 被控端控制路由：媒体参数事务提交、回滚与硬编授权。
//!
//! @author kongweiguang

use super::{
    apply_media_profile_update, committed_media_snapshot, negotiate_session_stream,
    rollback_media_profile_entry, rollback_media_profile_transaction_entry,
};
use crate::{
    error::AppError,
    host::host_orchestrator::{
        CommittedHostMediaProfile, EffectiveStreamConstraint, HostMediaProfileTransaction,
        HostSessionOrchestrator,
    },
};
use nndesk_domain::{SessionId, StreamProfile};
use nndesk_protocol::{ControlMessage, StreamNegotiation};

impl HostSessionOrchestrator {
    /// 返回最后成功提交的媒体配置及当前候选 revision fence，不会把未提交候选当成已提交配置。
    pub fn committed_host_media_profile(
        &self,
        session_id: SessionId,
    ) -> Option<CommittedHostMediaProfile> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(committed_media_snapshot)
    }

    /// 按 expected_revision 原子标记当前候选为已提交；过期 revision 返回 `false`，成功不推进 revision。
    pub fn commit_host_media_profile(
        &self,
        session_id: SessionId,
        expected_revision: u64,
        effective_fallback: Option<EffectiveStreamConstraint>,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if entry.media_revision != expected_revision {
            return false;
        }
        entry.record.last_committed_profile = entry.record.current_profile.clone();
        entry.record.last_committed_effective_fallback = effective_fallback;
        entry.rollback_snapshot = None;
        true
    }

    /// 仅当 revision 等于快照值或其下一个候选值、且候选仍是最新 profile 时才回滚。
    pub fn rollback_host_media_profile(
        &self,
        session_id: SessionId,
        snapshot: &CommittedHostMediaProfile,
        candidate_profile: &StreamProfile,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_entry(entry, snapshot, candidate_profile, &host_caps, &displays)
    }

    /// 按原子事务回滚候选；仅当当前 revision 精确等于 `tx.candidate_revision` 时才恢复最后提交配置。
    pub fn rollback_host_media_profile_transaction(
        &self,
        session_id: SessionId,
        tx: &HostMediaProfileTransaction,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        rollback_media_profile_transaction_entry(entry, tx, &host_caps, &displays)
    }

    /// 兼容旧调用方：使用路由器在候选前自动保存的快照，同样恢复 profile 和 runtime fallback。
    ///
    /// 返回 `false` 表示会话不存在、快照不匹配、恢复配置非法或当前 revision 已经变化。
    pub fn rollback_profile_if_unchanged(
        &self,
        session_id: SessionId,
        failed_profile: &StreamProfile,
        restore_profile: StreamProfile,
    ) -> bool {
        if restore_profile.validate().is_err() {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if &entry.record.current_profile != failed_profile {
            return false;
        }
        let Some(snapshot) = entry.rollback_snapshot.clone() else {
            return false;
        };
        if snapshot.profile != restore_profile {
            return false;
        }
        rollback_media_profile_entry(entry, &snapshot, failed_profile, &host_caps, &displays)
    }

    /// 在单次 state-lock 获取中原子处理 UpdateProfile，并返回快照、候选 revision 与候选 profile。
    ///
    /// 组合根应直接使用返回值进行提交/回滚，不得再调用 `committed_host_media_profile` 或自行加一推算 revision。
    pub fn handle_profile_update_control(
        &self,
        session_id: SessionId,
        profile: &StreamProfile,
    ) -> Result<HostMediaProfileTransaction, AppError> {
        let message = ControlMessage::UpdateProfile(profile.clone());
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        let host_caps = state.config.capabilities.clone();
        let displays = state.config.displays.clone();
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
        let standalone_app = purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp;
        if !standalone_app && !entry.record.is_desktop_video_session() {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        apply_media_profile_update(entry, profile, &host_caps, &displays, standalone_app)
    }

    /// 若会话代次与候选 `media_revision` 仍匹配当前安装事务，按最新权威 `prefer_hardware_codec` 重算候选协商。
    ///
    /// 设计原因与约束：
    /// - 当 `SetHardwareCodec` 与 `UpdateProfile` 并发交叠时，候选事务安装瞬间看到的可能是旧硬/软编偏好；
    /// - 在不推进 `media_revision`、不改动 `rollback_snapshot` 与 `current_profile` 的前提下重算协商，
    ///   并保留全部既有 revision 围栏（过期或代次变化直接返回 `None`）；
    /// - 若候选相对前置配置切换了编码/色度/位深，清理交叠期间旧格式写入的 `effective_fallback`，
    ///   使其与非交叠顺序 `(SetHardwareCodec -> UpdateProfile)` 的语义严格一致。
    pub fn recompute_candidate_profile_negotiation_if_current(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        candidate_revision: u64,
        previous_profile: &StreamProfile,
        candidate_profile: &StreamProfile,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.record.session_generation != expected_generation
            || entry.media_revision != candidate_revision
        {
            return None;
        }
        let standalone_app = entry.record.connection_purpose
            == crate::ports::transport::ConnectionPurpose::StandaloneApp;
        let format_changed = previous_profile.preferred_codec != candidate_profile.preferred_codec
            || previous_profile.chroma != candidate_profile.chroma
            || previous_profile.color_depth != candidate_profile.color_depth;
        if !standalone_app {
            if format_changed {
                entry.effective_fallback = None;
            } else {
                // 并发 SetHardwareCodec 已在候选 pending 期间更新 last_committed_effective_fallback；
                // 同格式重算必须同步该最新已提交约束，避免残留切换前的旧 H.264 约束把 HEVC 重新钳回 H.264，
                // 同时保留真实硬编构造失败产生的有效软件回退。
                entry.effective_fallback = entry.record.last_committed_effective_fallback.clone();
            }
        }
        let recomputed = negotiate_session_stream(
            entry,
            candidate_profile,
            Some(previous_profile),
            &host_caps,
            &displays,
            None,
        );
        if !standalone_app {
            entry.record.negotiated = recomputed.clone();
        }
        Some(recomputed)
    }

    /// 预检指定会话是否允许执行 `SetHardwareCodec` 控制操作而不修改任何会话状态。
    ///
    /// 设计原因：桌面与无头宿主必须在持有 `runner_op_lock` 完成实时硬编能力校验与运行器重建后，
    /// 再按会话代次提交 `prefer_hardware_codec`；开启与关闭统一先走无副作用授权检查，
    /// 可避免拒绝路径、重建失败与 TOCTOU 窗口提前污染权威会话状态或丢失既有 `effective_fallback`。
    pub fn authorize_hardware_codec_change(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Result<(), AppError> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .sessions
            .get(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        if !entry
            .record
            .connection_purpose
            .allows_host_control(&ControlMessage::SetHardwareCodec { enabled })
        {
            return Err(AppError::PermissionDenied(
                "该连接用途不允许此控制消息".into(),
            ));
        }
        Ok(())
    }
}
