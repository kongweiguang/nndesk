//! 被控端会话编排器：管理活跃会话、观看模式门禁、多槽位虚拟屏与多屏订阅编排及有界回收。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessMode, AccessPolicy, BruteForceGuard, ChromaSubsampling, ColorDepth, DeviceOs,
    EndpointIdentity, SessionId, StreamProfile, TemporaryPin, VideoCodecKind,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, StreamNegotiation,
};

use crate::{
    host::{
        auth::HostAuthVerifier, display_slots::SessionVirtualDisplaySlots,
        virtual_display_registry::VirtualDisplaySlotRegistry,
    },
    ports::{
        media::{DisplayInfo, VirtualDisplayHandle, VirtualDisplayPort},
        transport::PeerTransport,
    },
};

/// 宿主显示器枚举依赖。
///
/// 设计原因：真实 DXGI/SCK 枚举只能在桌面宿主执行，而无桌面验收测试与无头场景需要一套与虚拟屏端口
/// 自洽的可见设备快照，才能在同一个控制闭环里验证“创建设备后系统真实可见”后的编号重绑。
/// 约束：仅由组合根注入，必须返回与句柄令牌设备名一致的稳定编号，不得按临时号猜测身份。
pub type DisplayEnumerator = Arc<dyn Fn() -> Vec<DisplayInfo> + Send + Sync>;

pub use nndesk_domain::AssistAuthMode;

/// 被控端静态能力与初始显示器配置。
#[derive(Clone, Debug)]
pub struct HostSessionConfig {
    pub host_name: String,
    pub host_os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub displays: Vec<DisplayDescriptor>,
    pub default_profile: StreamProfile,
}

/// 已通过鉴权并建立协商的活跃入站会话记录。
#[derive(Clone, Debug)]
pub struct HostSessionRecord {
    pub session_id: SessionId,
    pub logical_session_id: uuid::Uuid,
    pub session_generation: u64,
    pub connection_purpose: crate::ports::transport::ConnectionPurpose,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub auth_method: AuthMethod,
    /// 本会话是否通过同账号动态信任（`is_dynamic_same_account_trust_label` + `TrustedPeerKey`）接入。
    pub is_same_account_trusted: bool,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub peer_capabilities: CodecCapabilities,
    pub initial_profile: StreamProfile,
    pub current_profile: StreamProfile,
    /// 最近一次真正成功提交的媒体配置，绝不被尚未完成重建的候选 profile 覆盖。
    pub last_committed_profile: StreamProfile,
    /// 与 last_committed_profile 配套的运行期降级约束，仅在真正提交成功时更新。
    pub last_committed_effective_fallback: Option<EffectiveStreamConstraint>,
    pub active_display_id: u16,
    pub subscribed_displays: BTreeMap<u16, StreamProfile>,
    pub force_relay: bool,
    pub selected_audio_output_device: Option<String>,
    pub selected_audio_input_device: Option<String>,
    pub accepted_at: DateTime<Utc>,
}

impl HostSessionRecord {
    /// 同一设备重编号时只迁移目标，保留已协商的分辨率和编码参数，避免拓扑尚未刷新时重新选屏。
    fn remap_active_display(&mut self, display_id: u16) {
        self.active_display_id = display_id;
        self.negotiated.display_id = display_id;
    }

    /// 只有桌面视频可以唤屏、枚举设备和挂载虚拟显示器。
    pub fn is_desktop_video_session(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::Desktop
            && !self.peer_capabilities.supported_codecs.is_empty()
    }

    /// 应用即使尚未绑定窗口也独占交互桌面，轻量工具不占位。
    pub fn owns_interactive_slot(&self) -> bool {
        self.connection_purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp
            || self.is_desktop_video_session()
    }
}

/// 会话级已生效编码回退约束：在显式更换编解码/硬软编偏好、拓扑重探或新会话前，
/// 常规码率/帧率更新不得把已降级会话重新算回不可用的高保真格式。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveStreamConstraint {
    pub codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub reasons: Vec<String>,
}

/// 最后成功提交的媒体配置及当前候选 revision fence，供提交与回滚围栏共同使用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedHostMediaProfile {
    pub profile: StreamProfile,
    pub effective_fallback: Option<EffectiveStreamConstraint>,
    pub revision: u64,
}

/// 单次 UpdateProfile 的原子安装结果，组合根不得再另取快照或自行推算候选 revision。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostMediaProfileTransaction {
    pub snapshot: CommittedHostMediaProfile,
    pub candidate_revision: u64,
    pub candidate_profile: StreamProfile,
    /// 安装事务时刻的会话硬/软编偏好快照，用于并发 `SetHardwareCodec` 交叠时识别是否需重算候选协商。
    pub candidate_prefer_hardware_codec: bool,
    /// 安装事务时刻的前置 `current_profile` 快照，保证延迟重算与安装瞬间遵循同一编码切换语义。
    pub candidate_previous_profile: StreamProfile,
    /// 候选安装瞬间的独立协商快照，后续已提交 profile 的恢复不得覆盖它。
    pub candidate_negotiation: StreamNegotiation,
}

/// 生效流更新的提交语义；格式恢复与候选 profile 提升必须由不同分支处理。
#[derive(Clone, Copy)]
enum EffectiveStreamUpdate<'a> {
    Legacy,
    ProfileRevision(u64),
    CommittedProfile(&'a StreamProfile),
}

pub(crate) struct ActiveHostSession {
    pub record: HostSessionRecord,
    pub transport: Arc<dyn PeerTransport>,
    pub display_slots: SessionVirtualDisplaySlots,
    pub prefer_hardware_codec: bool,
    pub peer_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
    pub effective_fallback: Option<EffectiveStreamConstraint>,
    pub media_revision: u64,
    pub rollback_snapshot: Option<CommittedHostMediaProfile>,
    /// 显式切屏或虚拟屏主动切换接受时单调递增；运行期自动恢复与拓扑重编号绝不修改此字段。
    pub explicit_display_selection_revision: u64,
    /// 已受理但尚未在物理采集运行器上落地/回退结算的显式 `SwitchDisplay` 修订号。
    pub pending_explicit_display_selection_revision: Option<u64>,
}

/// A的已提交格式恢复与B候选交叠时，只写A的last-committed fallback，完整保留B的运行协商状态。
///
/// 返回值仅供 A 的恢复调用方使用；它不是当前候选 B 的 negotiation，也不得写回候选共享字段。
fn commit_committed_format_during_candidate(
    entry: &mut ActiveHostSession,
    effective: StreamNegotiation,
) -> StreamNegotiation {
    let mut merged = effective;
    if let Some(previous) = entry.record.last_committed_effective_fallback.clone() {
        for reason in previous.reasons {
            if !merged.adjustment_reasons.contains(&reason) {
                merged.adjustment_reasons.push(reason);
            }
        }
    }
    let constraint = EffectiveStreamConstraint {
        codec: merged.selected_codec,
        chroma: merged.chroma,
        color_depth: merged.color_depth,
        reasons: merged.adjustment_reasons.clone(),
    };
    entry.record.last_committed_effective_fallback = Some(constraint);
    merged
}

pub(crate) struct HostInternalState {
    pub policy: AccessPolicy,
    pub assist_auth_mode: AssistAuthMode,
    pub platform_capabilities: HostPlatformCapabilities,
    pub brute_force: BruteForceGuard,
    pub temporary_pin: Option<TemporaryPin>,
    pub unattended_secret: Option<Vec<u8>>,
    pub config: HostSessionConfig,
    pub topology_generation: u64,
    pub topology_reset_generation: u64,
    /// 当前在途的受控显示拓扑变更计数（挂载/卸载/还原虚拟屏及 Windows 息屏防窥切换）。
    pub controlled_topology_transitions: usize,
    /// 受控拓扑变更提前取消或息屏防窥生效后，允许一次身份变化的漂移提交触发注入器重置的截止时刻。
    pub controlled_topology_reset_deadline: Option<std::time::Instant>,
    pub last_physical_displays: Vec<DisplayDescriptor>,
    pub slot_registry: VirtualDisplaySlotRegistry,
    pub keep_virtual_displays_on_disconnect: bool,
    pub retained_virtual_displays: Vec<VirtualDisplayHandle>,
    pub discarded_retained_displays: Vec<VirtualDisplayHandle>,
    pub sessions: HashMap<SessionId, ActiveHostSession>,
    pub clipboard_owners: HashMap<EndpointIdentity, SessionId>,
    pub revoked_app_claims: VecDeque<(EndpointIdentity, uuid::Uuid)>,
    pub replaced_app_sessions: VecDeque<(SessionId, EndpointIdentity, uuid::Uuid)>,
}

impl HostInternalState {
    /// 递增全局显示器拓扑代际；仅当显式虚拟屏/独占切换或物理恢复允许重置注入器身份映射时，
    /// 在同一把状态锁内同步推进 `topology_reset_generation`，防止后台漂移探测误清冲突隔离状态。
    /// 拆分字段版本供已可变借用 `state.sessions` 的控制路由复用同一原子规则。
    pub(crate) fn bump_topology_fields(
        topology_generation: &mut u64,
        topology_reset_generation: &mut u64,
        allow_injector_reset: bool,
    ) -> u64 {
        *topology_generation = topology_generation.saturating_add(1);
        if allow_injector_reset {
            *topology_reset_generation = *topology_generation;
        }
        *topology_generation
    }

    /// 递增全局显示器拓扑代际并按需同步推进重置代际。
    pub(crate) fn bump_topology_generation_with_reset(
        &mut self,
        allow_injector_reset: bool,
    ) -> u64 {
        Self::bump_topology_fields(
            &mut self.topology_generation,
            &mut self.topology_reset_generation,
            allow_injector_reset,
        )
    }

    /// 递增全局显示器拓扑代际，供多会话拓扑送达追踪与异步枚举过期快照拦截使用。
    /// 默认不推进 `topology_reset_generation`，确保普通或后台漂移更新保留注入器冲突隔离。
    pub(crate) fn bump_topology_generation(&mut self) -> u64 {
        self.bump_topology_generation_with_reset(false)
    }

    /// 保留最近的单应用物理编号供主动踢出定位；普通断线本身不撤权。
    pub(crate) fn remove_session(&mut self, session_id: SessionId) -> Option<ActiveHostSession> {
        let session = self.sessions.remove(&session_id)?;
        self.clipboard_owners
            .retain(|_, owner| *owner != session_id);
        if session.record.connection_purpose
            == crate::ports::transport::ConnectionPurpose::StandaloneApp
        {
            if self.replaced_app_sessions.len() == 4096 {
                self.replaced_app_sessions.pop_front();
            }
            self.replaced_app_sessions.push_back((
                session.record.session_id,
                session.record.peer_endpoint.clone(),
                session.record.logical_session_id,
            ));
        }
        Some(session)
    }
}

/// 受控拓扑变更在途取消或息屏防窥后，允许后续一次身份变化漂移提交触发注入器重置的默认时间窗。
pub const DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(10);

/// 受控显示拓扑变更围栏守卫：持有期间暂停后台漂移提交，避免与显式虚拟屏/恢复操作竞态导致代际失效或身份表污染。
///
/// 设计原因与取舍：析构时使用 `unwrap_or_else(|p| p.into_inner())` 并做 `saturating_sub(1)`，
/// 确保异步任务取消或栈展开时也能安全释放围栏且不触发二次 panic。
pub struct ControlledTopologyTransitionGuard {
    orchestrator: Arc<HostSessionOrchestrator>,
}

impl Drop for ControlledTopologyTransitionGuard {
    /// 释放一次受控显示拓扑变更围栏，支持嵌套守卫安全回落至零。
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

/// 校验显示器拓扑快照的完整性与身份唯一性，供显式控制提交与后台漂移提交共用。
fn validate_display_descriptors(displays: &[DisplayDescriptor]) -> bool {
    !displays.is_empty()
        && !displays.iter().enumerate().any(|(index, display)| {
            display.name.trim().is_empty()
                || display.width == 0
                || display.height == 0
                || displays[..index].iter().any(|other| {
                    other.id == display.id || other.name.eq_ignore_ascii_case(&display.name)
                })
        })
}

/// 判断前后两份拓扑快照是否存在显示器数量或 `(id, normalized_name)` 身份集合变化。
///
/// 设计原因：纯分辨率缩放不改变屏幕身份，不应消耗待重置窗口或清除注入器冲突隔离；
/// 仅当屏幕增删、重排或被新设备接管编号时才允许晋升为注入器拓扑重置。
fn displays_have_identity_change(
    previous: &[DisplayDescriptor],
    next: &[DisplayDescriptor],
) -> bool {
    if previous.len() != next.len() {
        return true;
    }
    let mut prev_ids: Vec<(u16, String)> = previous
        .iter()
        .map(|d| (d.id, d.name.trim().to_ascii_lowercase()))
        .collect();
    let mut next_ids: Vec<(u16, String)> = next
        .iter()
        .map(|d| (d.id, d.name.trim().to_ascii_lowercase()))
        .collect();
    prev_ids.sort();
    next_ids.sort();
    prev_ids != next_ids
}

/// 被控端核心编排器：强制执行访问策略、防爆破锁定、能力协商、多槽位虚拟屏归属隔离与同对端重连顶替回收。
pub struct HostSessionOrchestrator {
    pub(crate) admission: tokio::sync::Mutex<()>,
    pub(crate) interactive_desktop: fn() -> bool,
    pub(crate) virtual_display_op_lock: Mutex<()>,
    pub(crate) peer_handshake_locks: Mutex<HashMap<EndpointIdentity, Weak<tokio::sync::Mutex<()>>>>,
    pub(crate) state: Mutex<HostInternalState>,
    pub(crate) verifier: Arc<dyn HostAuthVerifier>,
    pub(crate) virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    pub(crate) display_enumerator: Option<DisplayEnumerator>,
    pub(crate) clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
}

mod config;
mod pending_attach;
mod rollback;
mod sessions;
mod topology;

pub use pending_attach::{InPlaceResizeRollback, PendingDisplayAttach};
