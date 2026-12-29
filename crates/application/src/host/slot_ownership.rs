//! 被控端跨会话虚拟显示器槽位归属表、物理拓扑快照自愈与同对端断线重连顶替回收。
//!
//! 根因设计说明：
//! 1. 仅在同端点、同用途、同逻辑会话的新代次完成协商后原子换主；失败时原有虚拟屏与传输保持不变。
//! 2. **全局槽位归属保护（`VirtualDisplaySlotRegistry`）**：记录每个扩展槽位 `0..3` 与 `SuperScreenExclusive`
//!    当前归属的权威 `SessionId`，任何滞后到达的旧会话清理或跨会话并发请求均无法误拆其他活跃会话已接管的虚拟屏；
//! 3. **严格单向锁序**：凡同时涉及硬件拓扑操作与内存状态更新时，统一遵循 `virtual_display_op_lock -> state` 单向锁序，
//!    且绝不跨 `.await` 持有同步互斥锁。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use nndesk_domain::{
    AccessMode, EndpointIdentity, MAX_EXTEND_VIRTUAL_DISPLAYS, SessionId, VirtualDisplayMode,
};
use nndesk_protocol::DisplayDescriptor;

/// 槽位准入冲突详情：用于在拒绝非接管请求时向下游透传占用设备名、是否允许同账号显式接管以及错误类别。
#[derive(Clone, Debug)]
pub(crate) struct SlotAdmissionConflict {
    pub holder_name: String,
    pub takeover_allowed: bool,
    pub reason: String,
    pub permission_denied: bool,
}

impl SlotAdmissionConflict {
    pub(crate) fn into_app_error(self) -> AppError {
        if self.permission_denied {
            AppError::PermissionDenied(self.reason)
        } else {
            AppError::Conflict(self.reason)
        }
    }
}

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        control_router::reconcile_restored_displays,
        display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots},
        host_orchestrator::{
            ActiveHostSession, HostInternalState, HostSessionOrchestrator, HostSessionRecord,
        },
    },
    ports::media::VirtualDisplayHandle,
};

/// 顶替旧会话时关闭可能已黑洞化的旧 QUIC 连接的最大等待预算，防止拖慢新连接握手。
const SUPERSEDED_TRANSPORT_CLOSE_BUDGET: Duration = Duration::from_millis(200);

/// `commit_admission` 卸载被顶替会话虚拟屏期间的受控拓扑围栏守卫，防止后台漂移探测抢跑。
///
/// 约束：仅在释放 `self.state` 锁后构造，并在重新获取 `self.state` 锁之前析构，避免同锁重入死锁。
struct CommitTopologyTransitionGuard<'a> {
    orchestrator: &'a HostSessionOrchestrator,
}

impl Drop for CommitTopologyTransitionGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .orchestrator
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_transitions =
            guard.controlled_topology_transitions.saturating_sub(1);
    }
}

enum RestorePolicy {
    RetainOnFailure,
    ForceRevoke,
    Reconnect(SessionId),
}

/// 跨会话虚拟显示器硬件槽位与独占超级屏归属登记表。
#[derive(Clone, Debug, Default)]
pub(crate) struct VirtualDisplaySlotRegistry {
    extend_slot_owners: BTreeMap<u8, SessionId>,
    super_screen_owner: Option<SessionId>,
    pending_revocations: Vec<VirtualDisplayHandle>,
}

impl VirtualDisplaySlotRegistry {
    /// 创建空的跨会话虚拟屏槽位归属表。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 返回当前由其他活跃会话（`!= session_id`）占用的全部扩展虚拟屏槽位集合。
    pub(crate) fn occupied_slots_excluding(&self, session_id: SessionId) -> BTreeSet<u8> {
        self.extend_slot_owners
            .iter()
            .filter_map(|(&slot, &owner)| (owner != session_id).then_some(slot))
            .collect()
    }

    /// 判断是否存在其他活跃会话正持有独占超级屏。
    pub(crate) fn has_other_session_super_screen(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
    }

    /// 判断是否存在其他活跃会话正持有超级屏或任意扩展虚拟屏。
    pub(crate) fn has_other_session_virtual_displays(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
            || self
                .extend_slot_owners
                .values()
                .any(|&owner| owner != session_id)
    }

    /// 为指定会话解析并校验目标虚拟屏槽位，拦截跨会话槽位冲突与独占超级屏抢占。
    pub(crate) fn resolve_slot_for_session(
        &self,
        session_slots: &SessionVirtualDisplaySlots,
        session_id: SessionId,
        requested_slot: u8,
        mode: VirtualDisplayMode,
    ) -> Result<u8, AppError> {
        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.has_other_session_virtual_displays(session_id) {
                    return Err(AppError::Conflict(
                        "当前其他活跃远控会话正占用虚拟显示器，禁止抢占独占超级屏".to_owned(),
                    ));
                }
                Ok(0)
            }
            VirtualDisplayMode::Extend => {
                if self
                    .super_screen_owner
                    .is_some_and(|owner| owner != session_id)
                {
                    return Err(AppError::Conflict(
                        "当前已有其他远控会话处于独占超级屏模式，无法并发挂载扩展虚拟屏".to_owned(),
                    ));
                }
                let occupied_by_others = self.occupied_slots_excluding(session_id);
                if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
                    for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                        if !session_slots.has_extend_slot(candidate)
                            && !occupied_by_others.contains(&candidate)
                        {
                            return Ok(candidate);
                        }
                    }
                    return Err(AppError::InvalidState(format!(
                        "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
                    )));
                }
                if usize::from(requested_slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    return Err(AppError::InvalidState(format!(
                        "扩展虚拟显示器槽位 #{requested_slot} 越界（仅允许 0..{}）",
                        MAX_EXTEND_VIRTUAL_DISPLAYS - 1
                    )));
                }
                if occupied_by_others.contains(&requested_slot) {
                    return Err(AppError::Conflict(format!(
                        "虚拟显示器槽位 #{requested_slot} 正被另一活跃会话占用"
                    )));
                }
                Ok(requested_slot)
            }
        }
    }

    /// 在驱动挂载成功后登记槽位或独占超级屏的最新权威归属。
    pub(crate) fn record_attached(&mut self, session_id: SessionId, handle: &VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.extend_slot_owners
                    .retain(|_, owner| *owner != session_id);
                self.super_screen_owner = Some(session_id);
            }
            VirtualDisplayMode::Extend => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                }
                self.extend_slot_owners.insert(handle.slot, session_id);
            }
        }
    }

    /// 判断指定句柄当前是否仍归该会话所有，供定向回收避免误拆已被接管的槽位或屏幕。
    pub(crate) fn owns(&self, session_id: SessionId, handle: &VirtualDisplayHandle) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen_owner == Some(session_id),
            VirtualDisplayMode::Extend => {
                self.extend_slot_owners.get(&handle.slot) == Some(&session_id)
            }
        }
    }

    /// 释放单个已卸载句柄的归属记录，返回该句柄释放前是否确属本会话所有。
    pub(crate) fn release_detached_handle(
        &mut self,
        session_id: SessionId,
        handle: &VirtualDisplayHandle,
    ) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                    true
                } else {
                    false
                }
            }
            VirtualDisplayMode::Extend => {
                if self.extend_slot_owners.get(&handle.slot) == Some(&session_id) {
                    self.extend_slot_owners.remove(&handle.slot);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 在会话退出或 `RestoreDisplays` 时原子认领仍归属 `session_id` 的虚拟屏句柄并解除登记；
    /// 若某槽位已被新会话接管，则自动跳过该句柄防止滞后清理误还原新会话屏幕。
    pub(crate) fn claim_owned_handles_for_teardown(
        &mut self,
        session_id: SessionId,
        slots: &mut SessionVirtualDisplaySlots,
    ) -> Vec<VirtualDisplayHandle> {
        let (super_handle, extend_handles) = slots.take_all_handles_for_teardown();
        let mut owned = Vec::new();
        if let Some(handle) = super_handle
            && self.super_screen_owner == Some(session_id)
        {
            self.super_screen_owner = None;
            owned.push(handle);
        }
        for (slot, handle) in extend_handles {
            if self.extend_slot_owners.get(&slot) == Some(&session_id) {
                self.extend_slot_owners.remove(&slot);
                owned.push(handle);
            }
        }
        owned
    }

    /// 整机退出由端口统一清理，不能把此前的强制撤销重试带到下一轮运行。
    pub(crate) fn clear_all(&mut self) {
        self.extend_slot_owners.clear();
        self.super_screen_owner = None;
        self.pending_revocations.clear();
    }
}

/// 从显示器列表中提取全部非虚拟物理显示器，并确保非空时至少有一块标记为主屏供恢复兜底。
pub(crate) fn extract_physical_displays(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    let mut physical: Vec<DisplayDescriptor> =
        displays.iter().filter(|d| !d.is_virtual).cloned().collect();
    if !physical.is_empty() && !physical.iter().any(|d| d.is_primary) {
        physical[0].is_primary = true;
    }
    physical
}

/// 从缓存拓扑中剔除刚卸载的虚拟显示器 `display_id`；若独占超级屏退出导致列表为空则回填最近已知物理屏快照。
pub(crate) fn purge_detached_virtual_displays(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    detached_ids: &[u16],
) {
    if detached_ids.is_empty() {
        return;
    }
    current_displays.retain(|d| !(d.is_virtual && detached_ids.contains(&d.id)));
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else if !current_displays.is_empty() && !current_displays.iter().any(|d| d.is_primary) {
        if let Some(first_phys) = current_displays.iter_mut().find(|d| !d.is_virtual) {
            first_phys.is_primary = true;
        } else {
            current_displays[0].is_primary = true;
        }
    }
}

/// 按稳定设备名在最新拓扑中解析实际被卸载虚拟屏的真实 `display_id`，避免重编号后按旧数字 ID 误清复用该编号的其他虚拟屏。
pub(super) fn resolve_detached_display_ids_in_topology(
    current_displays: &[DisplayDescriptor],
    detached_handles: &[VirtualDisplayHandle],
) -> Vec<u16> {
    let mut ids = Vec::with_capacity(detached_handles.len());
    for handle in detached_handles {
        let Some(dev) = handle.device_name() else {
            continue;
        };
        if let Some(id) = current_displays
            .iter()
            .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            .map(|d| d.id)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// 单屏关闭与断开清理共用判定，避免将 Windows 设备路径、macOS 显示标识或复合令牌当作不透明令牌。
pub(super) fn is_opaque_display_token(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty() && !token.contains(['=', '\\', '/', ':'])
}

/// 按稳定身份去重，同一槽位先后出现的不同设备都必须保留，避免丢失卸载句柄。
fn retain_unique(pending: &mut Vec<VirtualDisplayHandle>, handles: Vec<VirtualDisplayHandle>) {
    for handle in handles {
        let same_identity = pending.iter().any(|existing| {
            (!handle.token.is_empty() && existing.token == handle.token)
                || handle.device_name().is_some_and(|dev| {
                    existing
                        .device_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(dev))
                })
        });
        if !same_identity {
            pending.push(handle);
        }
    }
}

/// 旧式不透明令牌仅在刚认领的独占主屏与完整快照吻合时允许按编号回填物理屏。
fn exclusive_snapshot(
    handles: &[VirtualDisplayHandle],
    displays: &[DisplayDescriptor],
) -> Option<DisplayDescriptor> {
    match (handles, displays) {
        ([handle], [display])
            if handle.mode == VirtualDisplayMode::SuperScreenExclusive
                && is_opaque_display_token(&handle.token)
                && display.is_virtual
                && display.is_primary
                && display.id == handle.display_id =>
        {
            Some(display.clone())
        }
        _ => None,
    }
}

impl HostSessionOrchestrator {
    /// 先锁硬件再摘除会话，避免重连在旧屏尚未暂存时抢先纳管。清理失败也返回旧连接供调用方关闭。
    pub(crate) fn remove_session_and_restore(
        &self,
        session_id: SessionId,
        force_restore: bool,
    ) -> Option<(ActiveHostSession, Result<(), AppError>)> {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (session, handles, snapshot) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut session = guard.remove_session(session_id)?;
            let handles = guard
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, &mut session.display_slots);
            if !force_restore && guard.keep_virtual_displays_on_disconnect {
                retain_unique(&mut guard.retained_virtual_displays, handles);
                return Some((session, Ok(())));
            }
            let snapshot = exclusive_snapshot(&handles, &guard.config.displays);
            (session, handles, snapshot)
        };
        let policy = if force_restore {
            RestorePolicy::ForceRevoke
        } else {
            RestorePolicy::RetainOnFailure
        };
        let result = self
            .restore_claimed_displays(&vdd_guard, handles, policy, snapshot)
            .map(|_| ());
        Some((session, result))
    }

    /// 失败句柄已按策略隔离入队，记录重试原因但不拒绝无关的新连接。常驻开关只影响普通暂存屏。
    pub(crate) fn cleanup_retained_virtual_displays_if_disabled(&self) {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (revoked, retained) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let revoked = std::mem::take(&mut guard.slot_registry.pending_revocations);
            let retained = if guard.keep_virtual_displays_on_disconnect {
                Vec::new()
            } else {
                std::mem::take(&mut guard.retained_virtual_displays)
            };
            (revoked, retained)
        };
        let revoke_result =
            self.restore_claimed_displays(&vdd_guard, revoked, RestorePolicy::ForceRevoke, None);
        let retained_result = self.restore_claimed_displays(
            &vdd_guard,
            retained,
            RestorePolicy::RetainOnFailure,
            None,
        );
        if let Err(err) = revoke_result {
            eprintln!("强制撤销的虚拟屏仍待清理，已隔离等待重试：{err}");
        }
        if let Err(err) = retained_result {
            eprintln!("暂存虚拟屏清理失败，已保留句柄等待重试：{err}");
        }
    }

    /// 不带状态锁调用驱动，按最新设备名对账。重连回滚时只清理已卸载设备的订阅，包括尚未进入拓扑的临时屏。
    /// 旧端口仅有不透明令牌时，只有刚认领的唯一独占主屏明确卸载成功且完整快照未变，才能回填物理屏。
    fn restore_claimed_displays(
        &self,
        _vdd_guard: &std::sync::MutexGuard<'_, ()>,
        handles: Vec<VirtualDisplayHandle>,
        policy: RestorePolicy,
        exclusive_snapshot: Option<DisplayDescriptor>,
    ) -> Result<Vec<u16>, AppError> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let mut detached_handles = Vec::with_capacity(handles.len());
        let mut retry_handles = Vec::new();
        let mut first_error: Option<AppError> = None;
        let mut restored_exclusive = None;
        for handle in handles {
            let result = match self.virtual_display_port.as_deref() {
                None => Err(AppError::InvalidState(
                    "当前主机未启用虚拟显示器能力".to_owned(),
                )),
                Some(_) if handle.token.trim().is_empty() => Err(AppError::InvalidState(
                    "无法确认待卸载虚拟显示器身份".to_owned(),
                )),
                Some(port) => port.restore_physical_topology(&handle),
            };
            match result {
                Ok(()) => {
                    restored_exclusive = exclusive_snapshot.as_ref();
                    detached_handles.push(handle);
                }
                Err(AppError::NotFound(_)) => detached_handles.push(handle),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    retry_handles.push(handle);
                }
            }
        }

        let resolved_detached_ids = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut detached_ids =
                resolve_detached_display_ids_in_topology(&guard.config.displays, &detached_handles);
            if detached_ids.is_empty()
                && let Some(snapshot) = restored_exclusive
                && guard.config.displays == std::slice::from_ref(snapshot)
            {
                detached_ids.push(snapshot.id);
            }
            let last_physical = guard.last_physical_displays.clone();
            purge_detached_virtual_displays(
                &mut guard.config.displays,
                &last_physical,
                &detached_ids,
            );
            if !detached_ids.is_empty() {
                // 会话断线/撤销卸载虚拟屏并恢复物理拓扑时，与缓存回填同锁推进注入器重置代际。
                guard.bump_topology_generation_with_reset(true);
            }
            let state = &mut *guard;
            match policy {
                RestorePolicy::Reconnect(id) if let Some(owner) = state.sessions.get_mut(&id) => {
                    for handle in retry_handles {
                        state.slot_registry.record_attached(id, &handle);
                        owner
                            .display_slots
                            .restore_handle_after_failed_teardown(handle);
                    }
                    if first_error.is_some() && !detached_handles.is_empty() {
                        for handle in &detached_handles {
                            owner.unsubscribe_if_absent(handle.display_id, &state.config.displays);
                        }
                        reconcile_restored_displays(
                            owner,
                            &detached_ids,
                            &state.config.capabilities,
                            &state.config.displays,
                        )?;
                    }
                }
                RestorePolicy::RetainOnFailure => {
                    retain_unique(&mut state.retained_virtual_displays, retry_handles);
                }
                RestorePolicy::ForceRevoke | RestorePolicy::Reconnect(_) => {
                    retain_unique(&mut state.slot_registry.pending_revocations, retry_handles);
                }
            }
            detached_ids
        };

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(resolved_detached_ids)
        }
    }

    /// 校验交互槽位归属，并按同账号动态信任边界与显式接管请求裁定待顶替的旧会话集合。
    ///
    /// 安全约束：
    /// 1. 仅当被控端开启 `allow_same_account_takeover` 且入站端与被顶替端均为同账号动态信任设备
    ///    （或同一对端僵死会话）时，才允许显式接管；
    /// 2. 临时 PIN、无人值守密码与本地手动信任的外部设备严禁抢占任何活跃交互会话；
    /// 3. 单应用撤权记录即使携带接管请求也绝不允许绕过。
    pub(crate) fn check_slot_owner_with_takeover(
        &self,
        peer_id: &EndpointIdentity,
        purpose: crate::ports::transport::ConnectionPurpose,
        claim: Option<(uuid::Uuid, u64)>,
        is_same_account_trusted: bool,
        takeover_request: Option<bool>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<SessionId>, SlotAdmissionConflict> {
        use crate::ports::transport::ConnectionPurpose;

        let guard = self.state.lock().expect("host state mutex poisoned");
        // 持锁复核动态同账号信任，消除认证通过到槽位准入之间的策略热撤销 TOCTOU。
        let is_same_account_trusted =
            is_same_account_trusted && guard.policy.is_same_account_trusted_peer(peer_id, now);
        if purpose == ConnectionPurpose::StandaloneApp
            && let Some((id, _)) = claim
            && guard
                .revoked_app_claims
                .iter()
                .any(|(peer, revoked)| peer == peer_id && *revoked == id)
        {
            return Err(SlotAdmissionConflict {
                holder_name: String::new(),
                takeover_allowed: false,
                reason: "单应用会话已由被控端撤权".into(),
                permission_denied: true,
            });
        }

        let takeover_policy_enabled = guard.policy.allow_same_account_takeover;
        if takeover_request.is_some() && (!takeover_policy_enabled || !is_same_account_trusted) {
            return Err(SlotAdmissionConflict {
                holder_name: String::new(),
                takeover_allowed: false,
                reason: "被控端未开启同账号接管或当前设备非同账号受信任设备，禁止接管".into(),
                permission_denied: true,
            });
        }

        let mut replaced = Vec::new();
        for entry in guard
            .sessions
            .values()
            .filter(|entry| entry.record.owns_interactive_slot())
        {
            let owner = &entry.record;
            let same_peer = owner.peer_endpoint == *peer_id;
            let both_desktop_video = owner.is_desktop_video_session()
                && owner.connection_purpose == ConnectionPurpose::Desktop
                && purpose == ConnectionPurpose::Desktop;

            if same_peer {
                if owner.connection_purpose != purpose {
                    if takeover_request == Some(true) && owner.is_desktop_video_session() {
                        replaced.push(owner.session_id);
                    }
                    continue;
                }
                if claim.is_some_and(|(id, generation)| {
                    id == owner.logical_session_id && generation > owner.session_generation
                }) {
                    replaced.push(owner.session_id);
                    continue;
                }
                if takeover_request.is_some() {
                    replaced.push(owner.session_id);
                    continue;
                }
                return Err(SlotAdmissionConflict {
                    holder_name: owner.client_name.clone(),
                    takeover_allowed: takeover_policy_enabled && is_same_account_trusted,
                    reason: format!(
                        "SessionConflict {{ active_kind: {:?} }}",
                        owner.connection_purpose
                    ),
                    permission_denied: false,
                });
            }

            let owner_holds_exclusive_vdd = entry.display_slots.is_super_screen_active();
            let can_coexist_without_takeover = both_desktop_video
                && !owner_holds_exclusive_vdd
                && claim.is_none_or(|(id, _)| id != owner.logical_session_id);

            if let Some(force_replace_desktop) = takeover_request {
                if !can_coexist_without_takeover
                    || (force_replace_desktop && owner.is_same_account_trusted)
                {
                    if owner.is_same_account_trusted {
                        replaced.push(owner.session_id);
                        continue;
                    }
                    return Err(SlotAdmissionConflict {
                        holder_name: owner.client_name.clone(),
                        takeover_allowed: false,
                        reason: "当前占用交互桌面的会话不属于同账号受信任设备，禁止抢占".into(),
                        permission_denied: true,
                    });
                }
                continue;
            }

            if can_coexist_without_takeover {
                continue;
            }

            let allow_cross_peer_takeover =
                takeover_policy_enabled && is_same_account_trusted && owner.is_same_account_trusted;
            return Err(SlotAdmissionConflict {
                holder_name: owner.client_name.clone(),
                takeover_allowed: allow_cross_peer_takeover,
                reason: format!(
                    "SessionConflict {{ active_kind: {:?} }}",
                    owner.connection_purpose
                ),
                permission_denied: false,
            });
        }
        Ok(replaced)
    }

    /// 桌面协商成功后才交接常驻屏或还原旧屏。跨设备接管与 `StandaloneApp` 接管持有虚拟屏的桌面会话均先彻底释放/还原旧屏，
    /// 避免 DXGI 句柄冲突或 `slot_registry` 永久残留。
    pub(crate) fn commit_admission(
        &self,
        replaced: &[SessionId],
        mut incoming: ActiveHostSession,
    ) -> Result<(HostSessionRecord, Vec<ActiveHostSession>), AppError> {
        let hardware =
            (incoming.record.is_desktop_video_session() || !replaced.is_empty()).then(|| {
                self.virtual_display_op_lock
                    .lock()
                    .expect("virtual display op mutex poisoned")
            });
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(hardware) = &hardware {
            let single_same_peer = replaced.len() == 1
                && guard.sessions.get(&replaced[0]).is_some_and(|owner| {
                    owner.record.peer_endpoint == incoming.record.peer_endpoint
                });
            if guard.keep_virtual_displays_on_disconnect
                && incoming.record.is_desktop_video_session()
                && (replaced.is_empty() || single_same_peer)
            {
                let state = &mut *guard;
                state.handover_retained_displays(replaced.first().copied(), &mut incoming)?;
            } else {
                let mut torn_down_sessions: Vec<(SessionId, Vec<VirtualDisplayHandle>, Vec<u16>)> =
                    Vec::new();
                for &id in replaced {
                    let teardown = {
                        let state = &mut *guard;
                        state.sessions.get_mut(&id).map(|owner| {
                            let handles = state
                                .slot_registry
                                .claim_owned_handles_for_teardown(id, &mut owner.display_slots);
                            let snapshot = exclusive_snapshot(&handles, &state.config.displays);
                            (handles, snapshot)
                        })
                    };
                    if let Some((handles, snapshot)) = teardown
                        && !handles.is_empty()
                    {
                        let detached_snapshot = handles.clone();
                        guard.controlled_topology_transitions =
                            guard.controlled_topology_transitions.saturating_add(1);
                        drop(guard);
                        let _topology_fence = CommitTopologyTransitionGuard { orchestrator: self };
                        let restore_res = self.restore_claimed_displays(
                            hardware,
                            handles,
                            RestorePolicy::Reconnect(id),
                            snapshot,
                        );
                        drop(_topology_fence);
                        guard = self.state.lock().expect("host state mutex poisoned");
                        match restore_res {
                            Ok(resolved_detached_ids) => {
                                torn_down_sessions.push((
                                    id,
                                    detached_snapshot,
                                    resolved_detached_ids,
                                ));
                            }
                            Err(err) => {
                                let state = &mut *guard;
                                for (prev_id, prev_handles, prev_detached_ids) in torn_down_sessions
                                {
                                    if let Some(owner) = state.sessions.get_mut(&prev_id) {
                                        for handle in &prev_handles {
                                            owner.unsubscribe_if_absent(
                                                handle.display_id,
                                                &state.config.displays,
                                            );
                                        }
                                        let _ = reconcile_restored_displays(
                                            owner,
                                            &prev_detached_ids,
                                            &state.config.capabilities,
                                            &state.config.displays,
                                        );
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }
        let mut evicted = Vec::new();
        for &id in replaced {
            if let Some(stale) = guard.remove_session(id) {
                evicted.push(stale);
            }
        }
        let record = incoming.record.clone();
        guard.sessions.insert(record.session_id, incoming);
        Ok((record, evicted))
    }

    /// 优雅通知并关闭所有已被原子摘出的旧连接；跨设备接管时下发 `SessionTakenOver`（或兼容 `SessionClosing`）以抑制旧端自动重连。
    pub(crate) async fn retire_evicted_sessions(
        evicted: Vec<ActiveHostSession>,
        incoming_peer: &EndpointIdentity,
        by_client_name: &str,
        deadline: ShutdownDeadline,
    ) {
        use nndesk_protocol::{ControlMessage, FEAT_SAME_ACCOUNT_TAKEOVER};

        for stale in evicted {
            let is_cross_peer = stale.record.peer_endpoint != *incoming_peer;
            let close_until = deadline
                .as_instant()
                .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
            if is_cross_peer {
                let reason = format!("会话已被您的另一台设备（{by_client_name}）接管");
                let supports_takeover = stale
                    .peer_capabilities_ext
                    .as_ref()
                    .is_some_and(|ext| (ext.feature_bits & FEAT_SAME_ACCOUNT_TAKEOVER) != 0);
                let notice = if supports_takeover {
                    ControlMessage::SessionTakenOver {
                        by_client_name: by_client_name.to_owned(),
                        reason: reason.clone(),
                    }
                } else {
                    ControlMessage::SessionClosing {
                        reason: reason.clone(),
                    }
                };
                let _ = tokio::time::timeout(
                    SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
                    stale.transport.send_control(&notice),
                )
                .await;
            }
            let close_label = if is_cross_peer {
                "taken over by same-account trusted device"
            } else {
                "superseded by authenticated reconnect"
            };
            let _ = tokio::time::timeout(
                SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
                stale.transport.close(close_label, close_until),
            )
            .await;
        }
    }
}

impl HostInternalState {
    /// 协商写完前不能拆旧屏，只从拓扑副本中排除即将卸载的设备，保留其他桌面会话的在线屏幕。
    pub(crate) fn displays_for_admission(
        &self,
        replaced: &[SessionId],
        incoming_peer: &EndpointIdentity,
    ) -> Vec<DisplayDescriptor> {
        let mut displays = self.config.displays.clone();
        for &id in replaced {
            let Some(owner) = self.sessions.get(&id) else {
                continue;
            };
            let keep_for_same_peer = self.keep_virtual_displays_on_disconnect
                && owner.record.peer_endpoint == *incoming_peer;
            if keep_for_same_peer {
                continue;
            }
            let handles = owner.display_slots.active_handles();
            let mut detached = resolve_detached_display_ids_in_topology(&displays, &handles);
            if let Some(snapshot) = exclusive_snapshot(&handles, &displays) {
                detached.push(snapshot.id);
            }
            purge_detached_virtual_displays(&mut displays, &self.last_physical_displays, &detached);
        }
        displays
    }

    /// 在副本上合并旧连接和暂存池，按实时设备名核验并完成全部订阅后再发布归属，避免失败时丢失旧槽位。
    fn handover_retained_displays(
        &mut self,
        replaced: Option<SessionId>,
        incoming: &mut ActiveHostSession,
    ) -> Result<(), AppError> {
        let mut registry = self.slot_registry.clone();
        let mut retained = self.retained_virtual_displays.clone();
        if let Some(id) = replaced
            && let Some(owner) = self.sessions.get(&id)
        {
            let mut slots = owner.display_slots.clone();
            let owned = registry.claim_owned_handles_for_teardown(id, &mut slots);
            retain_unique(&mut retained, owned);
        }
        if incoming.record.granted_mode == AccessMode::FullControl && !retained.is_empty() {
            let id = incoming.record.session_id;
            let (adopted, remaining, discarded) = incoming.display_slots.adopt_retained_handles(
                retained,
                &self.config.displays,
                &registry.occupied_slots_excluding(id),
                registry.has_other_session_super_screen(id),
                registry.has_other_session_virtual_displays(id),
            );
            for handle in adopted {
                incoming.display_slots.subscribe_display(
                    handle.display_id,
                    incoming.record.current_profile.clone(),
                )?;
                registry.record_attached(id, &handle);
            }
            incoming.record.subscribed_displays =
                incoming.display_slots.subscribed_displays().clone();
            self.discarded_retained_displays.extend(discarded);
            retained = remaining;
        }
        self.slot_registry = registry;
        self.retained_virtual_displays = retained;
        Ok(())
    }
}
