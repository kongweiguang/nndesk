//! 被控端已建链会话可靠控制消息路由：执行 `FullControl` 权限门禁、跨会话槽位归属校验的多槽位虚拟屏挂载/拔除与单连接多屏订阅。
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, SessionId, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{
    CodecCapabilities, ControlMessage, DisplayDescriptor, KeyState, StreamNegotiation,
};

use nndesk_protocol::ReliableInputEvent;

use crate::{
    error::AppError,
    host::{
        auth::{
            apply_software_codec_clamp, fit_dimensions_within_caps, negotiate_stream_for_display,
        },
        host_orchestrator::{
            ActiveHostSession, CommittedHostMediaProfile, HostMediaProfileTransaction,
        },
    },
};

/// 虚拟屏挂载三阶段请求参数包，避免多参数签名触发 clippy 警告。
struct VirtualDisplayAttachRequest<'a> {
    session_id: SessionId,
    message: &'a ControlMessage,
    requested_slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mode: VirtualDisplayMode,
    make_primary: bool,
    permission_label: &'static str,
}

/// 读取最后成功提交的媒体配置及当前候选 revision fence，二者故意独立，避免候选B污染已提交A。
fn committed_media_snapshot(entry: &ActiveHostSession) -> CommittedHostMediaProfile {
    CommittedHostMediaProfile {
        profile: entry.record.last_committed_profile.clone(),
        effective_fallback: entry.record.last_committed_effective_fallback.clone(),
        revision: entry.media_revision,
    }
}

/// 在调用方持有的同一把 state lock 内原子安装候选，并返回该次安装的精确事务。
///
/// 订阅只会因 profile 非法而失败，因此先完成校验和订阅；成功返回的事务绝不会出现
/// “候选已安装但调用方拿不到 revision”的半状态。单应用会话保持原有不重算主流的行为。
fn apply_media_profile_update(
    entry: &mut ActiveHostSession,
    profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
    standalone_app: bool,
) -> Result<HostMediaProfileTransaction, AppError> {
    profile.validate()?;
    if !standalone_app {
        let active_display_id = entry.record.active_display_id;
        entry
            .display_slots
            .subscribe_display(active_display_id, profile.clone())?;
    }

    let previous = entry.record.current_profile.clone();
    let candidate_prefer_hardware_codec = entry.prefer_hardware_codec;
    let snapshot = committed_media_snapshot(entry);
    let candidate_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = Some(snapshot.clone());
    entry.media_revision = candidate_revision;
    entry.record.current_profile = profile.clone();
    if !standalone_app
        && (previous.preferred_codec != profile.preferred_codec
            || previous.chroma != profile.chroma
            || previous.color_depth != profile.color_depth)
    {
        entry.effective_fallback = None;
    }

    // 候选协商在同一把锁内从候选 profile 计算并快照，单应用仅返回事务而不写回原有主流状态。
    let candidate_negotiation =
        negotiate_session_stream(entry, profile, Some(&previous), host_caps, displays, None);
    if !standalone_app {
        entry.record.negotiated = candidate_negotiation.clone();
        entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    }
    Ok(HostMediaProfileTransaction {
        snapshot,
        candidate_revision,
        candidate_profile: profile.clone(),
        candidate_prefer_hardware_codec,
        candidate_previous_profile: previous,
        candidate_negotiation,
    })
}

/// 恢复最后成功提交的配置；调用方必须已经完成自己事务的 revision 围栏。
fn restore_committed_media_profile(
    entry: &mut ActiveHostSession,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let restore_profile = entry.record.last_committed_profile.clone();
    let restore_fallback = entry.record.last_committed_effective_fallback.clone();
    let active_display_id = entry.record.active_display_id;
    if entry
        .display_slots
        .subscribe_display(active_display_id, restore_profile.clone())
        .is_err()
    {
        return false;
    }
    entry.record.current_profile = restore_profile;
    entry.effective_fallback = restore_fallback;
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    // 回滚本身推进 revision fence，确保失败候选的迟到 commit 无法再次生效。
    entry.media_revision = entry.media_revision.wrapping_add(1);
    entry.rollback_snapshot = None;
    recompute_session_negotiation(entry, Some(candidate_profile), host_caps, displays, None);
    true
}

/// 旧快照 API 的兼容围栏；新调用方应使用事务 API 的精确 candidate_revision，而不使用此处启发式。
fn rollback_media_profile_entry(
    entry: &mut ActiveHostSession,
    snapshot: &CommittedHostMediaProfile,
    candidate_profile: &StreamProfile,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    let revision_matches = entry.media_revision == snapshot.revision
        || entry.media_revision == snapshot.revision.wrapping_add(1);
    if !revision_matches || &entry.record.current_profile != candidate_profile {
        return false;
    }
    restore_committed_media_profile(entry, candidate_profile, host_caps, displays)
}

/// 事务回滚只接受当前 revision 与 candidate_revision 完全相等，不根据 snapshot revision 推测候选代次。
fn rollback_media_profile_transaction_entry(
    entry: &mut ActiveHostSession,
    transaction: &HostMediaProfileTransaction,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> bool {
    if entry.media_revision != transaction.candidate_revision {
        return false;
    }
    restore_committed_media_profile(entry, &transaction.candidate_profile, host_caps, displays)
}

/// 运行期自动恢复对账读取的会话显式切屏基线快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeDisplayRecoveryBaseline {
    pub active_display_id: u16,
    pub explicit_selection_revision: u64,
    pub has_pending_explicit_selection: bool,
}

/// 运行期显示恢复原子确认结果：区分成功提交、被更新显式切屏取代与拓扑代次/身份过期。
#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeDisplayRecoveryConfirmOutcome {
    Confirmed(StreamNegotiation),
    Superseded,
    StaleTopology,
}

/// 运行期显示恢复协商发送/重试校验结果。
#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeRecoveryNegotiationOutcome {
    Ready {
        topology_generation: u64,
        negotiation: StreamNegotiation,
    },
    DeferTopologyMismatch,
    Superseded,
}

impl ActiveHostSession {
    /// 驱动可能先于拓扑刷新就卸载本会话的临时屏。仅当编号未被在线屏占用时，才能直接退订旧编号。
    pub(super) fn unsubscribe_if_absent(
        &mut self,
        display_id: u16,
        displays: &[DisplayDescriptor],
    ) {
        if !displays.iter().any(|display| display.id == display_id) {
            self.display_slots.unsubscribe_display(display_id);
        }
    }
}

/// 批量还原与重连回滚共用同一收尾逻辑，部分卸载成功时旧连接也必须切回在线屏并同步主流参数。
pub(super) fn reconcile_restored_displays(
    entry: &mut ActiveHostSession,
    detached_ids: &[u16],
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    for &display_id in detached_ids {
        entry.display_slots.unsubscribe_display(display_id);
    }
    let active = entry.record.active_display_id;
    if detached_ids.contains(&active) || !displays.iter().any(|display| display.id == active) {
        select_fallback_display(entry, displays)?;
        // 还原或回滚切换了逻辑主屏，必须同步推进显式修订并清掉旧的目标排队标记，
        // 防止此前挂起的 SwitchDisplay(已卸载虚拟屏) 永久阻塞后续自动恢复。
        entry.explicit_display_selection_revision =
            entry.explicit_display_selection_revision.wrapping_add(1);
        entry.pending_explicit_display_selection_revision = None;
    }
    entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
    recompute_session_negotiation(entry, None, host_caps, displays, None);
    Ok(())
}

/// 重连时独占超级屏可能是唯一订阅，回退只为在线目标补齐缺失的主流订阅，保留已有分窗的画质设置。
fn select_fallback_display(
    entry: &mut ActiveHostSession,
    displays: &[DisplayDescriptor],
) -> Result<(), AppError> {
    let target = entry
        .display_slots
        .active_handles()
        .iter()
        .rev()
        .find_map(|handle| {
            let name = handle.device_name()?;
            displays
                .iter()
                .find(|display| display.is_virtual && display.name.eq_ignore_ascii_case(name))
        })
        .or_else(|| displays.iter().find(|d| d.is_primary && !d.is_virtual))
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first());
    if let Some(display) = target
        && !entry
            .display_slots
            .subscribed_displays()
            .contains_key(&display.id)
    {
        entry
            .display_slots
            .subscribe_display(display.id, entry.record.current_profile.clone())?;
    }
    entry.record.active_display_id = target.map_or(0, |display| display.id);
    Ok(())
}

/// 按指定 profile 纯计算会话协商，供候选事务快照与正式写回共用同一套钳制和回退规则。
/// 拓扑尚未回报的显式虚拟屏几何也走同一等比尺寸函数，避免该瞬时路径重新引入独立宽高钳制。
fn negotiate_session_stream(
    entry: &ActiveHostSession,
    profile: &StreamProfile,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) -> StreamNegotiation {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            (negotiated.width, negotiated.height) = fit_dimensions_within_caps(
                w,
                h,
                entry
                    .record
                    .peer_capabilities
                    .max_width
                    .min(host_caps.max_width),
                entry
                    .record
                    .peer_capabilities
                    .max_height
                    .min(host_caps.max_height),
            );
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, profile);
    }
    if let Some(constraint) = &entry.effective_fallback {
        negotiated.selected_codec = constraint.codec;
        negotiated.chroma = constraint.chroma;
        negotiated.color_depth = constraint.color_depth;
        for reason in &constraint.reasons {
            if !negotiated.adjustment_reasons.contains(reason) {
                negotiated.adjustment_reasons.push(reason.clone());
            }
        }
    }
    negotiated
}

/// 统一重算并写回会话权威 `StreamNegotiation`：保证切屏/挂载虚拟屏后 `negotiated.display_id`
/// 始终与 `active_display_id` 严格一致（绝不在拓扑尚未刷新时闪回 `0`），并在软编模式下强制钳制为 H.264 8-bit。
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let negotiated = negotiate_session_stream(
        entry,
        &entry.record.current_profile,
        previous_profile,
        host_caps,
        displays_snapshot,
        explicit_geometry,
    );
    entry.record.negotiated = negotiated;
}

/// 判定一条可靠输入事件是否代表真实前台交互：只有按下/文本/滚轮才能转移剪贴板归属，
/// 释放类事件（含 `ReleaseAllModifiers`）必须保持现有归属不动。
fn claims_clipboard_ownership(event: &ReliableInputEvent) -> bool {
    match event {
        ReliableInputEvent::Key { state, .. } | ReliableInputEvent::MouseButton { state, .. } => {
            *state == KeyState::Pressed
        }
        ReliableInputEvent::UnicodeText { .. } | ReliableInputEvent::MouseWheel { .. } => true,
        ReliableInputEvent::ReleaseAllModifiers => false,
    }
}

/// 强制校验当前会话具有 `FullControl` 权限，拒绝 `ViewOnly` 修改被控端任何状态。
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "观看模式会话禁止{action}"
        )));
    }
    Ok(())
}

mod dispatch;
mod profile;
mod recovery;
mod virtual_display_attach;
mod virtual_display_restore;
