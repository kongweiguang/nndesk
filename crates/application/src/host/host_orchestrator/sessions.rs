//! 被控端编排器会话查询、剪贴板归属与有效媒体参数提交。
//!
//! @author kongweiguang

use super::{
    EffectiveStreamConstraint, EffectiveStreamUpdate, HostSessionOrchestrator, HostSessionRecord,
    commit_committed_format_during_candidate,
};
use crate::{
    error::AppError, host::control_router::recompute_session_negotiation,
    ports::media::VirtualDisplayHandle,
};
use nndesk_domain::{AccessMode, SessionId, StreamProfile};
use nndesk_protocol::{DisplayDescriptor, PeerCapabilitiesExtInfo, StreamNegotiation};
use std::collections::BTreeMap;

impl HostSessionOrchestrator {
    /// 返回当前被控端已缓存的显示器拓扑快照。
    pub fn displays(&self) -> Vec<DisplayDescriptor> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .displays
            .clone()
    }

    /// 返回当前活跃会话的权威记录副本，避免鉴权返回值在后续拓扑刷新后继续携带旧协商编号。
    pub fn session_record(&self, session_id: SessionId) -> Option<HostSessionRecord> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.clone())
    }

    /// 按鉴权前捕获的设备身份恢复启动采集目标，并始终以当前拓扑重算协商几何。
    pub fn reconcile_startup_capture_target(
        &self,
        session_id: SessionId,
        expected_device_name: Option<&str>,
    ) -> Option<HostSessionRecord> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        let current_id = entry.record.active_display_id;
        let target_id = expected_device_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .and_then(|name| {
                let mut matches = displays
                    .iter()
                    .filter(|display| display.name.trim().eq_ignore_ascii_case(name));
                let id = matches.next()?.id;
                matches.next().is_none().then_some(id)
            })
            .or_else(|| {
                displays
                    .iter()
                    .any(|display| display.id == current_id)
                    .then_some(current_id)
            })
            .or_else(|| {
                displays
                    .iter()
                    .find(|display| display.is_primary)
                    .or_else(|| displays.first())
                    .map(|display| display.id)
            });
        if let Some(target_id) = target_id {
            if target_id != current_id {
                let profile = entry
                    .display_slots
                    .subscribed_displays()
                    .get(&current_id)
                    .cloned()
                    .unwrap_or_else(|| entry.record.current_profile.clone());
                entry.display_slots.unsubscribe_display(current_id);
                if let Err(err) = entry
                    .display_slots
                    .subscribe_display(target_id, profile.clone())
                {
                    tracing::warn!(%err, current_id, target_id, "迁移会话订阅目标显示器失败，回滚保留原槽位");
                    let _ = entry.display_slots.subscribe_display(current_id, profile);
                } else {
                    entry.record.remap_active_display(target_id);
                }
            }
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
            recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        }
        Some(entry.record.clone())
    }

    /// 查询指定活跃会话当前绑定的目标主显示器标识。
    pub fn active_display_id(&self, session_id: SessionId) -> Option<u16> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.active_display_id)
    }

    /// 查询指定会话已激活的全部多槽位虚拟显示器句柄快照。
    pub fn session_virtual_displays(&self, session_id: SessionId) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.active_handles())
            .unwrap_or_default()
    }

    /// 查询指定会话当前所有单连接分窗订阅的 `(display_id -> StreamProfile)` 映射。
    pub fn subscribed_displays(&self, session_id: SessionId) -> BTreeMap<u16, StreamProfile> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.subscribed_displays().clone())
            .unwrap_or_default()
    }

    /// 记录最近获得前台输入/焦点活动的会话为同对端共享剪贴板唯一所有者，避免桌面与单应用互写抢焦点。
    ///
    /// 返回 `false` 表示该会话不存在或无权转移归属（例如观看模式、已结束会话），调用方不得据此推断成功。
    pub fn set_clipboard_owner(&self, session_id: SessionId) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get(&session_id) else {
            return false;
        };
        if entry.record.granted_mode != AccessMode::FullControl {
            return false;
        }
        let peer = entry.record.peer_endpoint.clone();
        guard.clipboard_owners.insert(peer, session_id);
        true
    }

    /// 条件释放剪贴板归属：仅当该会话当前持有同对端归属时移除，供关闭同步/背景会话让位给前台会话。
    pub fn release_clipboard_owner_if(&self, session_id: SessionId) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .clipboard_owners
            .retain(|_, owner| *owner != session_id);
    }

    /// 仅同已验证对端当前获授前台活动的会话拥有剪贴板同步权；无有效归属时由首个调用会话原子认领。
    pub fn owns_clipboard_sync(&self, session_id: SessionId) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(peer) = guard
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.peer_endpoint.clone())
        else {
            return false;
        };
        if let Some(owner) = guard.clipboard_owners.get(&peer).copied() {
            if owner == session_id {
                return true;
            }
            if guard.sessions.contains_key(&owner) {
                return false;
            }
        }
        guard.clipboard_owners.insert(peer, session_id);
        true
    }

    /// 返回当前所有活跃入站会话快照。
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// 设置是否允许同账号动态信任设备显式接管活跃交互会话（临时 PIN 与本地手动信任外部设备始终禁止抢占）。
    pub fn set_allow_same_account_takeover(&self, enabled: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.policy.allow_same_account_takeover = enabled;
    }

    /// 查询当前是否允许同账号动态信任设备显式接管活跃交互会话。
    pub fn allow_same_account_takeover(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .policy
            .allow_same_account_takeover
    }

    /// 显式同步指定会话的硬/软编解码偏好（含软编重建失败回滚场景），并重算返回权威 `StreamNegotiation`。
    /// 偏好变化会清除之前的运行期回退约束，允许重新尝试用户请求的硬件编码。
    pub fn set_session_hardware_codec(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if entry.prefer_hardware_codec != enabled {
            entry.effective_fallback = None;
        }
        entry.prefer_hardware_codec = enabled;
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// 仅当会话存在且代次匹配时更新硬/软编解码偏好，绝不清空已提交的 `effective_fallback` 或覆写 `negotiated`。
    ///
    /// 设计原因：`SetHardwareCodec` 在运行器重建提交成功后才回写权威偏好，
    /// 既避免切换失败丢失既有回退约束，也防止跨重连代次误写新会话。
    pub fn set_session_hardware_codec_if_generation(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        enabled: bool,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if entry.record.session_generation != expected_generation {
            return false;
        }
        entry.prefer_hardware_codec = enabled;
        true
    }

    /// 兼容旧 unfenced 调用；候选 pending 时只更新运行协商，不提升 profile、不更新已提交 fallback、不清rollback快照。
    pub fn commit_effective_stream(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::Legacy,
            effective,
        )
    }

    /// 按会话代次与媒体 revision 双重围栏提交候选 profile，这是唯一允许提升候选 profile 的生效流路径。
    pub fn commit_effective_stream_for_revision(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        expected_revision: u64,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::ProfileRevision(expected_revision),
            effective,
        )
    }

    /// 只提交已确认 profile 的硬件切换/编码器恢复格式，绝不提升 pending candidate 或清除其 rollback 快照。
    ///
    /// `expected_committed_profile` 必须仍等于 last-committed profile；因此 A 的恢复可以与 B pending 交叠，
    /// 但若 B 已先提交，迟到的 A 恢复会被拒绝。该路径刻意不比较 candidate revision。
    pub fn update_effective_stream_without_promoting_profile(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        expected_committed_profile: &StreamProfile,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        self.commit_effective_stream_inner(
            session_id,
            expected_generation,
            EffectiveStreamUpdate::CommittedProfile(expected_committed_profile),
            effective,
        )
    }

    /// 在同一把会话锁内合并生效流，再按更新语义决定哪些 last-committed 字段可以变化。
    fn commit_effective_stream_inner(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        update: EffectiveStreamUpdate<'_>,
        effective: StreamNegotiation,
    ) -> Result<StreamNegotiation, AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        if entry.record.session_generation != expected_generation {
            return Err(AppError::InvalidState(
                "会话代次已变化，忽略过期的生效流配置".to_owned(),
            ));
        }
        if let EffectiveStreamUpdate::ProfileRevision(expected_revision) = &update
            && entry.media_revision != *expected_revision
        {
            return Err(AppError::Conflict(format!(
                "媒体 revision 已变化（期望 {expected_revision}，当前 {}），忽略过期提交流",
                entry.media_revision
            )));
        }
        if let EffectiveStreamUpdate::CommittedProfile(expected_profile) = &update
            && &entry.record.last_committed_profile != *expected_profile
        {
            return Err(AppError::Conflict(
                "生效流对应的已提交 profile 已变化，忽略过期硬件或恢复结果".to_owned(),
            ));
        }
        let candidate_pending = entry.record.current_profile != entry.record.last_committed_profile
            || entry.rollback_snapshot.is_some();
        if candidate_pending && matches!(update, EffectiveStreamUpdate::CommittedProfile(_)) {
            // 必须在通用合并逻辑前返回，避免提前读取/take候选B的negotiation和effective_fallback。
            return Ok(commit_committed_format_during_candidate(entry, effective));
        }
        let previous = entry.record.negotiated.clone();
        let mut merged = effective;
        merged.display_id = previous.display_id;
        for reason in &previous.adjustment_reasons {
            if !merged.adjustment_reasons.contains(reason) {
                merged.adjustment_reasons.push(reason.clone());
            }
        }
        let mut new_reasons: Vec<String> = merged
            .adjustment_reasons
            .iter()
            .filter(|reason| !previous.adjustment_reasons.contains(reason))
            .cloned()
            .collect();
        if let Some(prev) = entry.effective_fallback.take() {
            for reason in prev.reasons {
                if !new_reasons.contains(&reason) {
                    new_reasons.push(reason.clone());
                }
                if !merged.adjustment_reasons.contains(&reason) {
                    merged.adjustment_reasons.push(reason);
                }
            }
        }
        let constraint = EffectiveStreamConstraint {
            codec: merged.selected_codec,
            chroma: merged.chroma,
            color_depth: merged.color_depth,
            reasons: new_reasons,
        };
        entry.record.negotiated = merged.clone();
        entry.effective_fallback = Some(constraint.clone());
        match update {
            EffectiveStreamUpdate::ProfileRevision(_) => {
                entry.record.last_committed_profile = entry.record.current_profile.clone();
                entry.record.last_committed_effective_fallback = Some(constraint);
                entry.rollback_snapshot = None;
            }
            EffectiveStreamUpdate::CommittedProfile(_) => {
                entry.record.last_committed_effective_fallback = Some(constraint);
            }
            EffectiveStreamUpdate::Legacy => {
                if entry.rollback_snapshot.is_none()
                    && entry.record.current_profile == entry.record.last_committed_profile
                {
                    entry.record.last_committed_effective_fallback = Some(constraint);
                }
            }
        }
        Ok(merged)
    }

    /// 查询指定会话当前的硬/软编解码偏好（默认 `true`）。
    pub fn session_prefers_hardware_codec(&self, session_id: SessionId) -> Option<bool> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.prefer_hardware_codec)
    }

    /// 只读查询指定会话当前生效的运行期回退约束快照（外层 `None` 表示会话不存在）。
    pub fn session_effective_fallback(
        &self,
        session_id: SessionId,
    ) -> Option<Option<EffectiveStreamConstraint>> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .map(|entry| entry.effective_fallback.clone())
    }

    /// 查询指定会话对端上报的扩展能力快照（旧版主控端未上报时为 `None`）。
    pub fn peer_capabilities_ext(&self, session_id: SessionId) -> Option<PeerCapabilitiesExtInfo> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .get(&session_id)
            .and_then(|entry| entry.peer_capabilities_ext.clone())
    }
}
