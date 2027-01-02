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
    AuthMethod, AuthProof, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, StreamNegotiation,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::HostAuthVerifier,
        control_router::{recompute_session_negotiation, reconcile_restored_displays},
        display_slots::{SessionVirtualDisplaySlots, rewrite_handle_device_rebinding},
        incoming_handshake::pin_params_for_policy,
        virtual_display_registry::{VirtualDisplaySlotRegistry, extract_physical_displays},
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

/// 远程协助鉴权方式门控策略：严格约束入站连接允许使用的交互式认证方式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AssistAuthMode {
    TempPinOnly,
    UnattendedOnly,
    #[default]
    Both,
}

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

impl HostSessionOrchestrator {
    /// 创建被控端编排器，注入安全策略、本机能力配置、鉴权核验器与可选多槽位虚拟屏端口。
    ///
    /// 设计原因：在构造阶段即由 `policy.allow_unattended` 推导初始 `assist_auth_mode`（`Both` 或
    /// `TempPinOnly`），避免早期硬编码 `Both` 导致策略与运行态鉴权门控出现初始不一致。
    /// 约束：策略与默认流配置必须先通过领域校验；此后运行期由 `assist_auth_mode` 作为权威门控。
    pub fn new(
        policy: AccessPolicy,
        config: HostSessionConfig,
        verifier: Arc<dyn HostAuthVerifier>,
        virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    ) -> Result<Self, AppError> {
        policy.validate()?;
        config.default_profile.validate()?;
        let last_physical_displays = extract_physical_displays(&config.displays);
        let assist_auth_mode = if policy.allow_unattended {
            AssistAuthMode::Both
        } else {
            AssistAuthMode::TempPinOnly
        };
        Ok(Self {
            admission: tokio::sync::Mutex::new(()),
            interactive_desktop: || false,
            virtual_display_op_lock: Mutex::new(()),
            peer_handshake_locks: Mutex::new(HashMap::new()),
            state: Mutex::new(HostInternalState {
                policy,
                assist_auth_mode,
                platform_capabilities: HostPlatformCapabilities::default(),
                brute_force: BruteForceGuard::new(),
                temporary_pin: None,
                unattended_secret: None,
                config,
                topology_generation: 1,
                topology_reset_generation: 0,
                controlled_topology_transitions: 0,
                controlled_topology_reset_deadline: None,
                last_physical_displays,
                slot_registry: VirtualDisplaySlotRegistry::new(),
                keep_virtual_displays_on_disconnect: false,
                retained_virtual_displays: Vec::new(),
                discarded_retained_displays: Vec::new(),
                sessions: HashMap::new(),
                clipboard_owners: HashMap::new(),
                revoked_app_claims: VecDeque::new(),
                replaced_app_sessions: VecDeque::new(),
            }),
            verifier,
            virtual_display_port,
            display_enumerator: None,
            clock: None,
        })
    }

    /// 组合根注入宿主显示器枚举依赖，使无桌面验收与真实 DXGI 枚举复用同一套显示控制闭环。
    pub fn with_display_enumerator(mut self, enumerate: DisplayEnumerator) -> Self {
        self.display_enumerator = Some(enumerate);
        self
    }

    /// 返回注入的显示器枚举依赖；生产组合根未注入时由调用方回退到系统枚举。
    pub fn display_enumerator(&self) -> Option<DisplayEnumerator> {
        self.display_enumerator.clone()
    }

    /// 组合根注入实时检查，避免把启动时未锁屏误当成永久授权。
    pub fn with_interactive_desktop(mut self, check: fn() -> bool) -> Self {
        self.interactive_desktop = check;
        self
    }

    /// 组合根注入实时时钟回调，使异步握手在跨网络往返阶段能读取最新时间而非入站快照时间。
    ///
    /// 设计原因：保留入站方法签名中的 `now` 参数以兼容确定性单测；生产组合根注入实时时钟后，
    /// 预检与最终核验可分别读取最新时间戳，避免等待对端报文期间临时 PIN 或信任过期判定滞后。
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// 解析当前阶段应采用的时间戳：若已注入实时时钟则调用时钟回调，否则回退到 `fallback`。
    pub(super) fn resolve_now(&self, fallback: DateTime<Utc>) -> DateTime<Utc> {
        self.clock.as_ref().map_or(fallback, |clock| clock())
    }

    /// 热更新远程协助鉴权模式（`TempPinOnly` / `UnattendedOnly` / `Both`）。
    ///
    /// 设计原因：确立 `assist_auth_mode` 为运行态唯一权威，并在同一把状态锁内同步维护派生位
    /// `policy.allow_unattended`，使 `AccessPolicy::evaluate_peer` 的确认提示语义与门控保持一致。
    /// 取舍：以 `assist_auth_mode` 反向覆盖 `policy.allow_unattended`，避免外部双写时产生状态脑裂。
    pub fn set_assist_auth_mode(&self, mode: AssistAuthMode) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.assist_auth_mode = mode;
        guard.policy.allow_unattended =
            matches!(mode, AssistAuthMode::UnattendedOnly | AssistAuthMode::Both);
    }

    /// 查询当前生效的远程协助鉴权模式。
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .assist_auth_mode
    }

    /// 热更新宿主机平台能力与缺失权限声明。
    pub fn set_platform_capabilities(&self, capabilities: HostPlatformCapabilities) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .platform_capabilities = capabilities;
    }

    /// 查询当前缓存的宿主机平台能力矩阵快照。
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .platform_capabilities
            .clone()
    }

    /// 热更新「断开远控后保留虚拟显示器」开关（默认关闭）。
    ///
    /// 设计意图：开启后远控会话断开（含同对端重连顶替）不再自动卸载该会话挂载的虚拟屏，
    /// 而是将句柄暂存于 `retained_virtual_displays` 供后续重连自动重新纳管，满足服务器常驻高分桌面需求。
    pub fn set_keep_virtual_displays_on_disconnect(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keep_virtual_displays_on_disconnect = enabled;
        if !enabled {
            self.cleanup_retained_virtual_displays_if_disabled();
        }
    }

    /// 查询当前「断开远控后保留虚拟显示器」开关状态。
    pub fn keep_virtual_displays_on_disconnect(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keep_virtual_displays_on_disconnect
    }

    /// 返回当前因断开保留而暂存、等待下次重连纳管的虚拟显示器句柄快照。
    pub fn retained_virtual_displays(&self) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retained_virtual_displays
            .clone()
    }

    /// 取出并清空重连纳管时因设备已离线或失效而被丢弃的保留虚拟显示器句柄列表，供宿主日志/诊断显式记录。
    pub fn take_discarded_retained_displays(&self) -> Vec<VirtualDisplayHandle> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .discarded_retained_displays,
        )
    }

    /// 轮换本机 6 位临时协助 PIN 并返回新 PIN。
    pub fn rotate_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<TemporaryPin, AppError> {
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 按当前 `AccessPolicy.pin_rotation` 策略签发并替换本机 6 位临时协助 PIN。
    pub fn rotate_temporary_pin_with_policy(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 检查当前临时 PIN 是否仍有效；若缺失、已过期或已被单次消耗则自动按策略轮换。
    pub fn ensure_fresh_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pin) = guard.temporary_pin.as_ref()
            && pin.is_active(now)
        {
            return Ok(pin.clone());
        }
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 配置或清除无人值守模式核验密钥。
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unattended_secret = secret;
    }

    /// 查询当前是否已配置非空无人值守接入密钥。
    ///
    /// 设计原因：统一将 `None` 与空字节切片视为未配置，供预检与宿主状态诊断复用同一口径，不暴露密钥内容。
    /// 约束：仅反映密钥是否存在，不替代 `assist_auth_mode` 的模式启用判断。
    pub fn has_unattended_secret(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .unattended_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    }

    /// 使用当前运行时密钥和鉴权策略核验无人值守 proof，不修改 PIN、会话或暴力破解计数。
    ///
    /// 设计原因：直接以 `assist_auth_mode`（`UnattendedOnly | Both`）作为唯一模式门控并校验非空
    /// `unattended_secret`，消除对派生位 `policy.allow_unattended` 的冗余依赖，避免脑裂导致误拒或误放。
    /// 约束：供诊断与端到端回归复用与真实握手相同的 verifier，清除或置空密钥后旧 proof 必然失败。
    pub fn verify_unattended_proof(
        &self,
        peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        now: DateTime<Utc>,
    ) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let method_allowed = proof.method == AuthMethod::UnattendedPassword
            && matches!(
                guard.assist_auth_mode,
                AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
            );
        let secret = guard.unattended_secret.as_deref().filter(|s| !s.is_empty());
        method_allowed
            && secret.is_some()
            && self
                .verifier
                .verify_proof(peer, nonce, proof, None, secret, now)
    }

    /// 更新运行期安全访问策略。
    ///
    /// 设计原因：保留调用方更新的 `allow_incoming`、`trusted_peers`、`pin_rotation` 等字段，
    /// 同时强制将 `policy.allow_unattended` 维持与当前 `assist_auth_mode` 一致，防止外部同步旧
    /// `AccessPolicy` 快照时把 `allow_unattended` 覆盖回 `false` 造成策略脑裂。
    /// 约束：调用前仍需满足 `AccessPolicy::validate` 校验；若需调整无人值守启用状态应调用 `set_assist_auth_mode`。
    pub fn update_access_policy(&self, mut policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        policy.allow_unattended = matches!(
            guard.assist_auth_mode,
            AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
        );
        guard.policy = policy;
        Ok(())
    }

    /// 返回当前生效的安全访问策略快照。
    pub fn access_policy(&self) -> AccessPolicy {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .policy
            .clone()
    }

    /// 返回被控端当前宣告的编码器能力矩阵。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .capabilities
            .clone()
    }

    /// 热更新被控端宣告的编码器与音频设备能力矩阵。
    pub fn update_host_capabilities(&self, capabilities: CodecCapabilities) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .capabilities = capabilities;
    }

    /// 热更新被控端对外通告的计算机显示名称（用于用户修改本机名称后同步后续 `HostInfo`）。
    pub fn update_host_name(&self, host_name: impl Into<String>) {
        let next = host_name.into();
        let trimmed = next.trim();
        if !trimmed.is_empty() {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .config
                .host_name = trimmed.chars().take(64).collect();
        }
    }

    /// 查询被控端当前对外通告的计算机显示名称。
    pub fn host_name(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .host_name
            .clone()
    }

    /// 按稳定设备名原子迁移槽位、订阅与主流编号，避免旧编号被其他屏幕复用后串流，并同步重算活跃屏的 `StreamNegotiation` 分辨率。
    pub fn update_displays(&self, displays: Vec<DisplayDescriptor>) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let rebindings = self.take_port_device_rebindings();
        Self::apply_displays_locked(&mut guard, displays, &rebindings, false);
    }

    /// 在拓扑对齐前消费端口侧 PnP 重启产生的设备名映射，保持旧名句柄不会与新拓扑错配。
    fn take_port_device_rebindings(&self) -> Vec<(String, String)> {
        self.virtual_display_port
            .as_ref()
            .map(|port| port.take_device_rebindings())
            .unwrap_or_default()
    }

    /// 返回当前全局显示器拓扑快照及其单调递增代际，供多会话同步与过期枚举校验使用。
    pub fn displays_with_generation(&self) -> (u64, Vec<DisplayDescriptor>) {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (guard.topology_generation, guard.config.displays.clone())
    }

    /// 在同一把状态锁内原子读取当前拓扑代际、最近一次显式允许重置注入器的代际及显示器快照，
    /// 避免两次独立加锁拼装出跨代际的重置判定。
    pub fn displays_with_generation_and_reset(&self) -> (u64, u64, Vec<DisplayDescriptor>) {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (
            guard.topology_generation,
            guard.topology_reset_generation,
            guard.config.displays.clone(),
        )
    }

    /// 判断指定会话当前是否仍处于活跃会话表中。
    pub fn is_session_active(&self, session_id: SessionId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .contains_key(&session_id)
    }

    /// 开启一次受控显示拓扑变更围栏，持有期间后台漂移提交将被延后直至守卫析构。
    ///
    /// 设计原因：挂载独占虚拟屏、卸载或还原拓扑期间若并发执行后台分辨率漂移探测，
    /// 会提前推进 `topology_generation` 使显式提交失配，并把尚未对齐的 `(display_id, device_name)`
    /// 写入 `DisplayInputTopologyCache` 触发不可逆冲突隔离。
    pub fn begin_controlled_topology_transition(
        self: &Arc<Self>,
    ) -> ControlledTopologyTransitionGuard {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_transitions =
            guard.controlled_topology_transitions.saturating_add(1);
        ControlledTopologyTransitionGuard {
            orchestrator: Arc::clone(self),
        }
    }

    /// 登记一个有限的待重置时间窗，允许后续一次检测到显示器身份变化的漂移提交重置注入器拓扑映射。
    ///
    /// 取舍：多个受控变更重叠时取最晚截止时刻，避免短窗口提前覆盖长窗口。
    pub fn mark_controlled_topology_reset_pending(&self, window: std::time::Duration) {
        let candidate = std::time::Instant::now() + window;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_reset_deadline = match guard.controlled_topology_reset_deadline {
            Some(prev) => Some(prev.max(candidate)),
            None => Some(candidate),
        };
    }

    /// 查询当前是否仍有受控显示拓扑变更在途。
    pub fn is_controlled_topology_transition_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .controlled_topology_transitions
            > 0
    }

    /// 异步分辨率漂移枚举完成后的条件提交：
    /// 仅当 `session_id` 仍有效、`topology_generation == expected_generation` 且无在途受控拓扑变更时才提交；
    /// 若存在未过期的受控变更待重置窗口且本次检测到显示器身份变化，则仅放行一次 `allow_injector_reset = true`
    /// 并立即消费截止时刻，防止后续常规漂移误清注入器冲突隔离。
    pub fn try_commit_drifted_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        if !validate_display_descriptors(&displays) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_generation {
            return None;
        }
        if !guard.sessions.contains_key(&session_id) {
            return None;
        }
        if guard.controlled_topology_transitions > 0 {
            return None;
        }
        let allow_injector_reset = match guard.controlled_topology_reset_deadline {
            Some(deadline) if std::time::Instant::now() >= deadline => {
                guard.controlled_topology_reset_deadline = None;
                false
            }
            Some(_) if displays_have_identity_change(&guard.config.displays, &displays) => {
                guard.controlled_topology_reset_deadline = None;
                true
            }
            _ => false,
        };
        let rebindings = self.take_port_device_rebindings();
        Some(Self::apply_displays_locked(
            &mut guard,
            displays,
            &rebindings,
            allow_injector_reset,
        ))
    }

    /// 锁内原子刷新缓存拓扑、对齐全部活跃/暂存虚拟屏编号、重算活跃会话协商参数并递增拓扑代际。
    ///
    /// 设备名重绑定必须严格先于 `reconcile_display_ids` 应用：PnP 重启后旧 `\\.\DISPLAY#`
    /// 可能已被新屏占用，若先按编号/旧名对齐会把句柄和订阅误绑到另一块显示输出。
    fn apply_displays_locked(
        guard: &mut HostInternalState,
        displays: Vec<DisplayDescriptor>,
        rebindings: &[(String, String)],
        allow_injector_reset: bool,
    ) -> u64 {
        let physical = extract_physical_displays(&displays);
        if !physical.is_empty() {
            guard.last_physical_displays = physical;
        }
        for entry in guard.sessions.values_mut() {
            entry.display_slots.apply_device_rebindings(rebindings);
        }
        for handle in &mut guard.retained_virtual_displays {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
        let host_caps = guard.config.capabilities.clone();
        for entry in guard.sessions.values_mut() {
            let remapped = entry.display_slots.reconcile_display_ids(&displays);
            if !remapped.is_empty() {
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                if let Some(&(_, new_active)) = remapped
                    .iter()
                    .find(|&&(old_id, _)| old_id == entry.record.active_display_id)
                {
                    let old_active = entry.record.active_display_id;
                    entry.record.remap_active_display(new_active);
                    if new_active != old_active {
                        // 虚拟屏重映射改变了逻辑活跃 ID，须同步推进显式切屏修订号并作废旧 ID 的排队标记，
                        // 防止此前挂起的 SwitchDisplay(旧虚拟屏 ID) 误清或覆写重映射后的会话状态。
                        entry.explicit_display_selection_revision =
                            entry.explicit_display_selection_revision.wrapping_add(1);
                        entry.pending_explicit_display_selection_revision = None;
                    }
                }
            }
            if displays
                .iter()
                .any(|d| d.id == entry.record.active_display_id)
            {
                recompute_session_negotiation(entry, None, &host_caps, &displays, None);
            }
        }
        // 同步按稳定设备名对齐暂存的常驻虚拟屏句柄编号，防止重编号后旧 ID 被其他虚拟屏复用导致误清。
        for handle in &mut guard.retained_virtual_displays {
            if let Some(dev) = handle.device_name()
                && let Some(live) = displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            {
                handle.display_id = live.id;
            }
        }
        guard.config.displays = displays;
        if allow_injector_reset {
            guard.controlled_topology_reset_deadline = None;
        }
        guard.bump_topology_generation_with_reset(allow_injector_reset)
    }

    /// 读取本次挂载完成后的原始句柄与代际，避免将两次独立读取拼成不同版本的状态。
    pub fn active_display_attachment(
        &self,
        session_id: SessionId,
    ) -> Option<(u64, VirtualDisplayHandle)> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let mut handles = entry
            .display_slots
            .active_handles()
            .into_iter()
            .filter(|handle| handle.display_id == entry.record.active_display_id);
        let handle = handles.next()?;
        handles
            .next()
            .is_none()
            .then_some((guard.topology_generation, handle))
    }

    /// 核验采集 runner 实际确认的显示器身份与拓扑代际后，更新会话主流及协商编号。
    ///
    /// 设计原因：驱动可能在枚举与切屏确认之间重编号；只有同一拓扑代际中唯一匹配目标设备名的实际编号
    /// 才能进入注入器、拓扑广播与成功回执，过期或身份不符的确认一律拒绝。
    pub fn confirm_topology_display_switch(
        &self,
        session_id: SessionId,
        expected_topology_generation: u64,
        expected_active_display_id: Option<u16>,
        requested_display_id: u16,
        actual_display_id: u16,
        expected_device_name: &str,
    ) -> Option<StreamNegotiation> {
        let expected_name = expected_device_name.trim();
        if expected_name.is_empty() {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_topology_generation {
            return None;
        }
        let mut matches = guard
            .config
            .displays
            .iter()
            .filter(|display| display.name.trim().eq_ignore_ascii_case(expected_name));
        let actual = matches.next()?;
        if actual.id != actual_display_id || matches.next().is_some() {
            return None;
        }
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if expected_active_display_id
            .is_some_and(|expected| entry.record.active_display_id != expected)
        {
            return None;
        }
        if actual_display_id != requested_display_id {
            let conflicting_handle = entry
                .display_slots
                .active_handles()
                .into_iter()
                .find(|handle| handle.display_id == requested_display_id)
                .is_some_and(|handle| {
                    handle
                        .device_name()
                        .is_some_and(|name| !name.eq_ignore_ascii_case(expected_name))
                });
            if conflicting_handle {
                return None;
            }
            entry
                .display_slots
                .rebind_display_id(requested_display_id, actual_display_id);
        }
        let old_active = entry.record.active_display_id;
        if old_active != actual_display_id {
            let profile = entry
                .display_slots
                .subscribed_displays()
                .get(&old_active)
                .cloned()
                .unwrap_or_else(|| entry.record.current_profile.clone());
            entry
                .display_slots
                .subscribe_display(actual_display_id, profile)
                .ok()?;
            entry.display_slots.unsubscribe_display(old_active);
            entry.record.active_display_id = actual_display_id;
        }
        entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// 周期广播只同步整份拓扑，不因用户在同一拓扑上手动切屏而失效。
    pub fn session_has_topology(&self, session_id: SessionId, generation: u64) -> bool {
        self.control_target_current(session_id, generation, None)
    }

    /// 手动切屏不推进拓扑代际，异步挂载和关屏还须在同一锁内核对主流目标，避免切回旧屏。
    pub fn control_target_current(
        &self,
        session_id: SessionId,
        generation: u64,
        target: Option<u16>,
    ) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.topology_generation == generation
            && guard
                .sessions
                .get(&session_id)
                .is_some_and(|entry| target.is_none_or(|id| entry.record.active_display_id == id))
    }

    /// 关屏时槽位可能随拓扑提交重新编号，必须从同一代际的会话记录读取真实主流目标。
    pub fn control_switch_target(&self, session_id: SessionId, generation: u64) -> Option<u16> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let active = guard.sessions.get(&session_id)?.record.active_display_id;
        (guard.topology_generation == generation
            && guard
                .config
                .displays
                .iter()
                .any(|display| display.id == active))
        .then_some(active)
    }

    /// 枚举期间可能已关屏或换主屏。全部前置条件与重绑、拓扑提交在同一临界区完成，拒绝时不产生局部写入。
    ///
    /// 重排处理：真实主机在追加虚拟屏时会把既有屏整体重排（A: 2 -> 3、新屏 B 占 2），
    /// 因此这里不再按“目标编号是否已被其他句柄占用”拒绝，而是要求按完整且唯一的设备身份
    /// 先规划出全部句柄的目标编号，再由 `apply_displays_locked` 在同一临界区原子迁移；
    /// 身份缺失/重名、旧编号本身重合或重排后仍重复时计划不成立，保持拒绝，不放宽校验。
    pub fn try_commit_control_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
        attachment: Option<(&VirtualDisplayHandle, u16)>,
    ) -> Option<u64> {
        self.try_commit_control_displays_with_reset(
            session_id,
            expected_generation,
            displays,
            attachment,
            false,
        )
    }

    /// 与 `try_commit_control_displays` 共用全部前置校验与临界区，仅在显式虚拟屏/独占切换或物理恢复时
    /// 传入 `allow_injector_reset = true`，在同一把状态锁内同步推进 `topology_reset_generation`。
    pub fn try_commit_control_displays_with_reset(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
        attachment: Option<(&VirtualDisplayHandle, u16)>,
        allow_injector_reset: bool,
    ) -> Option<u64> {
        if !validate_display_descriptors(&displays) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_generation {
            return None;
        }
        let entry = guard.sessions.get_mut(&session_id)?;
        if let Some((handle, target)) = attachment {
            let handles = entry.display_slots.active_handles();
            let selected = displays.iter().find(|display| display.id == target)?;
            if entry.record.active_display_id != handle.display_id
                || !handles.contains(handle)
                || !selected.is_virtual
                || handle
                    .device_name()
                    .is_some_and(|name| !name.eq_ignore_ascii_case(&selected.name))
            {
                return None;
            }
            let plan = entry.display_slots.plan_display_rebind(&displays)?;
            let planned = plan
                .iter()
                .find(|(old, _)| *old == handle.display_id)
                .map(|(_, new)| *new)?;
            if planned != target {
                return None;
            }
        }
        let rebindings = self.take_port_device_rebindings();
        Some(Self::apply_displays_locked(
            &mut guard,
            displays,
            &rebindings,
            allow_injector_reset,
        ))
    }

    /// 在同一次临界区内读取会话主流身份、协商参数、当前拓扑与已登记句柄，供挂载尝试建立失败回滚基线。
    ///
    /// 设计原因：主流编号可能被后续热插拔屏复用，只记编号会在失败回滚时切到另一块屏；
    /// 基线必须同时携带设备身份、协商参数与拓扑快照，回滚才能按操作类型精确还原。
    pub fn display_attach_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<(Option<DisplayDescriptor>, Vec<VirtualDisplayHandle>)> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let active = guard
            .config
            .displays
            .iter()
            .find(|display| display.id == entry.record.active_display_id)
            .cloned();
        Some((active, entry.display_slots.active_handles()))
    }

    /// 读取完整挂载基线（含当前拓扑快照与会话协商参数），供 `PendingDisplayAttach` 区分原地 resize 回滚。
    fn display_attach_full_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<DisplayAttachFullBaseline> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let active = guard
            .config
            .displays
            .iter()
            .find(|display| display.id == entry.record.active_display_id)
            .cloned();
        Some(DisplayAttachFullBaseline {
            restore_active: active,
            before: entry.display_slots.active_handles(),
            before_displays: guard.config.displays.clone(),
            restore_negotiated: entry.record.negotiated.clone(),
        })
    }

    /// 取出最近一次虚拟屏挂载/改分辨率操作分类，供 `PendingDisplayAttach` 在控制消息执行后记录。
    fn take_last_virtual_display_attach_op(
        &self,
        session_id: SessionId,
    ) -> Option<super::display_slots::VirtualDisplayAttachOp> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .get_mut(&session_id)
            .and_then(|entry| entry.display_slots.take_last_attach_op())
    }

    /// 原地改分辨率轮询超时回滚：绝不卸载已有虚拟屏（即使经历过经校验的 PnP 改名），
    /// 仅在拓扑代际、槽位归属与句柄身份仍匹配时尽力将虚拟屏切回原分辨率，并恢复会话 `active_display_id` 与协商参数。
    ///
    /// 设计原因与约束：
    /// - 以 `(slot, mode, token)` 而非 `display_id` 校验证据链：当 `topology_visible == true` 时，
    ///   拓扑提交可能已将句柄编号重绑为真实 `real_dxgi_id`，按编号比对会导致合法回滚误判为过期；
    /// - 调用外部 `resize_virtual_display` 前后分别持锁校验并在 OS 调用期间释放 `state` 锁，
    ///   同时维持 `virtual_display_op_lock -> state` 单向锁序，防止迟到回滚覆盖并发替换的新屏；
    /// - 仅在 `topology_visible && resized_back` 时同步还原缓存拓扑分辨率，避免驱动未回切却伪造旧模式。
    pub fn rollback_unconfirmed_in_place_resize(
        &self,
        params: InPlaceResizeRollback<'_>,
    ) -> Result<(), AppError> {
        let InPlaceResizeRollback {
            session_id,
            expected_topology_generation,
            topology_visible,
            previous,
            current,
            before_displays,
            restore_active,
            restore_negotiated,
        } = params;
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let owns_current = |guard: &HostInternalState| {
            if expected_topology_generation
                .is_some_and(|expected| guard.topology_generation != expected)
            {
                return false;
            }
            let Some(entry) = guard.sessions.get(&session_id) else {
                return false;
            };
            guard.slot_registry.owns(session_id, current)
                && entry.display_slots.active_handles().iter().any(|h| {
                    h.slot == current.slot && h.mode == current.mode && h.token == current.token
                })
        };
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !owns_current(&guard) {
                return Ok(());
            }
        }
        // 先尝试按操作前拓扑里记录的旧分辨率把虚拟屏切回原模式（不卸载屏）。
        let previous_mode = previous
            .device_name()
            .and_then(|dev| {
                before_displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            })
            .or_else(|| {
                current.device_name().and_then(|dev| {
                    before_displays
                        .iter()
                        .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                })
            })
            .map(|d| {
                (
                    d.width,
                    d.height,
                    if d.refresh_hz == 0 { 60 } else { d.refresh_hz },
                )
            });
        let resized_back = if let (Some(port), Some((prev_w, prev_h, prev_hz))) =
            (self.virtual_display_port.as_deref(), previous_mode)
            && prev_w > 0
            && prev_h > 0
        {
            port.resize_virtual_display(current, prev_w, prev_h, prev_hz)
                .is_ok_and(|res| res.is_some())
        } else {
            false
        };

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !owns_current(&guard) {
            return Ok(());
        }
        if topology_visible
            && resized_back
            && let Some((prev_w, prev_h, prev_hz)) = previous_mode
        {
            let target_idx = current
                .device_name()
                .and_then(|dev| {
                    guard
                        .config
                        .displays
                        .iter()
                        .position(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                })
                .or_else(|| {
                    previous.device_name().and_then(|dev| {
                        guard
                            .config
                            .displays
                            .iter()
                            .position(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                    })
                });
            if let Some(idx) = target_idx {
                let display = &mut guard.config.displays[idx];
                display.width = prev_w;
                display.height = prev_h;
                display.refresh_hz = prev_hz;
            }
        }
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        if !topology_visible
            && current.display_id != previous.display_id
            && entry
                .display_slots
                .rebind_display_id(current.display_id, previous.display_id)
        {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        }
        let previous_active = restore_active
            .and_then(|expected| {
                (!expected.name.trim().is_empty())
                    .then_some(expected)
                    .and_then(|expected| {
                        displays
                            .iter()
                            .find(|display| display.name.eq_ignore_ascii_case(&expected.name))
                            .map(|display| display.id)
                    })
            })
            .or_else(|| {
                current.device_name().and_then(|dev| {
                    displays
                        .iter()
                        .find(|display| {
                            display.is_virtual && display.name.eq_ignore_ascii_case(dev)
                        })
                        .map(|display| display.id)
                })
            });
        if let Some(previous_active) = previous_active {
            entry.record.active_display_id = previous_active;
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        if let Some(prev_negotiated) = restore_negotiated {
            let mut restored = prev_negotiated.clone();
            restored.display_id = entry.record.active_display_id;
            entry.record.negotiated = restored;
        }
        guard.bump_topology_generation();
        Ok(())
    }

    /// 定向回收本次未被系统确认的虚拟屏挂载，并把会话主流交还挂载前的屏幕。
    ///
    /// 设计原因：驱动已建屏但枚举始终看不到目标时，临时号会作为会话主流长期留在槽位表中，
    /// 客户端重试会不断占用新槽位。回收范围严格限定为“挂载前快照之外新增且尚未进入拓扑”的唯一句柄，
    /// 并按槽位、工作模式与令牌定位，不用可能重排或复用的编号猜设备；已确认设备（编号可能已被重排）、
    /// 被同槽新请求替换的句柄、归属已转移的槽位与其他会话的屏幕一律保留。
    /// 驱动卸载失败时保留句柄作为还原/断线清理的重试依据，并先把主流交还原屏，避免拖垮会话。
    /// 交还主流按设备身份（名称）核对，旧编号被热插拔屏复用时不会切到另一块屏；
    /// 回收成功会推进拓扑代际，使已发出的在途枚举快照失效，无法把刚回收的屏重新广播。
    /// 调用方必须已持有该会话的异步显示操作锁，使“新增句柄差集”仍能准确代表本次请求。
    pub fn rollback_unconfirmed_attachment(
        &self,
        session_id: SessionId,
        before: &[VirtualDisplayHandle],
        restore_active: Option<&DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let Some(current) = guard.sessions.get(&session_id).and_then(|entry| {
            SessionVirtualDisplaySlots::newly_attached_handle(
                before,
                &entry.display_slots.active_handles(),
            )
        }) else {
            return Ok(());
        };
        // 身份不确定（无设备名）时不回收：无法证明该屏未被确认，交由还原/断线清理按令牌处理。
        let Some(device) = current.device_name() else {
            return Ok(());
        };
        // 已确认：同一设备的在线虚拟屏已在拓扑中，即使编号被重排也属于已确认设备，不能拆除。
        let confirmed = displays
            .iter()
            .any(|display| display.is_virtual && device.eq_ignore_ascii_case(&display.name));
        if confirmed || !guard.slot_registry.owns(session_id, &current) {
            return Ok(());
        }
        let detached_id = current.display_id;
        let detached = match guard.sessions.get_mut(&session_id) {
            Some(entry) => match self.virtual_display_port.as_deref() {
                // 按（槽位 + 模式 + 令牌）定向卸载：即使临时号已与别的屏重号，也只拆本次尝试创建的那一块。
                Some(port) => entry.display_slots.detach_exact(port, &current),
                None => Err(AppError::InvalidState(
                    "当前主机未启用虚拟显示器能力".to_owned(),
                )),
            },
            None => return Ok(()),
        };
        let removed = matches!(&detached, Ok(true));
        if removed {
            guard
                .slot_registry
                .release_detached_handle(session_id, &current);
            // 拆除成功立即推进代际与重置代际：即使后续主流收敛失败，已发出的在途枚举快照也不能再把该屏广播回来，
            // 同时允许后续恢复的物理拓扑干净重置注入器设备身份映射。
            guard.bump_topology_generation_with_reset(true);
        }
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        // 主流只在仍指向本次未确认屏时交还；按设备名核对，避免旧编号被热插拔屏复用时切到另一块屏。
        if entry.record.active_display_id == detached_id
            && let Some(previous) = restore_active.and_then(|expected| {
                (!expected.name.trim().is_empty())
                    .then_some(expected)
                    .and_then(|expected| {
                        displays
                            .iter()
                            .find(|display| display.name.eq_ignore_ascii_case(&expected.name))
                            .map(|display| display.id)
                    })
            })
        {
            entry.record.active_display_id = previous;
            // 回滚未确认挂载的虚拟屏改变了逻辑主屏，同步推进修订并清除旧的排队显式切屏标记。
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        let detached_ids: Vec<u16> = removed.then_some(detached_id).into_iter().collect();
        reconcile_restored_displays(entry, &detached_ids, &host_caps, &displays)?;
        detached.map(|_| ())
    }

    /// 只在拓扑代际与本次句柄都未变化时回收未绑定采集 runner 的挂载，允许清理已可见但未绑定的屏幕。
    ///
    /// 设计原因：拓扑可见、runner 已绑定和对端已收到广播是三个独立事实；未绑定屏应按句柄令牌精确卸载，
    /// 并以代际拒绝迟到回滚，避免触碰后来替换、重编号或被其他会话接管的设备。
    pub fn rollback_unbound_attachment(
        &self,
        session_id: SessionId,
        expected_topology_generation: u64,
        handle: &VirtualDisplayHandle,
        restore_active: Option<&DisplayDescriptor>,
    ) -> Result<bool, AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_topology_generation {
            return Ok(false);
        }
        let Some(current) = guard.sessions.get(&session_id).and_then(|entry| {
            entry
                .display_slots
                .active_handles()
                .into_iter()
                .find(|active| active == handle)
        }) else {
            return Ok(false);
        };
        if !guard.slot_registry.owns(session_id, &current) {
            return Ok(false);
        }
        let old_displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let detached_id = current.display_id;
        let Some(port) = self.virtual_display_port.as_deref() else {
            return Err(AppError::InvalidState(
                "当前主机未启用虚拟显示器能力".to_owned(),
            ));
        };
        let removed = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(session_id.to_string()))?
            .display_slots
            .detach_exact(port, &current)?;
        if !removed {
            return Ok(false);
        }
        guard
            .slot_registry
            .release_detached_handle(session_id, &current);
        let mut refreshed = old_displays;
        if let Some(device_name) = current.device_name() {
            refreshed.retain(|display| {
                !display.is_virtual || !display.name.eq_ignore_ascii_case(device_name)
            });
        } else {
            refreshed.retain(|display| display.id != detached_id || !display.is_virtual);
        }
        if let Some(previous_id) = restore_active.and_then(|expected| {
            (!expected.name.trim().is_empty())
                .then_some(expected.name.as_str())
                .and_then(|name| {
                    let mut matches = refreshed
                        .iter()
                        .filter(|display| display.name.eq_ignore_ascii_case(name));
                    let id = matches.next()?.id;
                    matches.next().is_none().then_some(id)
                })
        }) && let Some(entry) = guard.sessions.get_mut(&session_id)
            && entry.record.active_display_id == detached_id
        {
            let profile = entry
                .display_slots
                .subscribed_displays()
                .get(&detached_id)
                .cloned()
                .unwrap_or_else(|| entry.record.current_profile.clone());
            entry.display_slots.unsubscribe_display(detached_id);
            entry
                .display_slots
                .subscribe_display(previous_id, profile)?;
            entry.record.active_display_id = previous_id;
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        Self::apply_displays_locked(&mut guard, refreshed.clone(), &[], true);
        if let Some(entry) = guard.sessions.get_mut(&session_id) {
            reconcile_restored_displays(entry, &[detached_id], &host_caps, &refreshed)?;
        }
        Ok(true)
    }

    /// 独立重绑也要使并发枚举的旧代际失效，避免后续快照覆盖主流编号。
    pub fn rebind_virtual_display_id(
        &self,
        session_id: SessionId,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if !Self::rebind_locked(entry, old_display_id, new_display_id) {
            return false;
        }
        guard.bump_topology_generation();
        true
    }

    /// 重绑与拓扑提交共享已有锁，避免中途释放锁暴露不一致的订阅与主流编号。
    fn rebind_locked(
        entry: &mut ActiveHostSession,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        let rebound = entry
            .display_slots
            .rebind_display_id(old_display_id, new_display_id);
        if rebound {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
            if entry.record.active_display_id == old_display_id {
                entry.record.remap_active_display(new_display_id);
                if new_display_id != old_display_id {
                    // 独立重绑将逻辑活跃 ID 迁至新编号，同步推进修订号并清除旧编号排队显式切屏标记，
                    // 避免过期的旧 ID 切屏任务继续持有或清除 pending 围栏。
                    entry.explicit_display_selection_revision =
                        entry.explicit_display_selection_revision.wrapping_add(1);
                    entry.pending_explicit_display_selection_revision = None;
                }
            }
        }
        rebound
    }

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

    /// 获取或惰性创建按 `peer_id` 隔离的异步握手互斥锁，并自动回收已无活跃握手的弱引用条目。
    ///
    /// 设计原因：同一主控端并发重连时必须串行化完整握手至会话登记，确保后一条连接在鉴权后必然顶替前一条会话，
    /// 彻底根治双活跃视频会话与双编码泵竞态；采用 `Weak` 存储防止海量随机 `EndpointIdentity` 造成内存泄漏。
    pub(crate) fn peer_handshake_mutex(
        &self,
        peer_id: &EndpointIdentity,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .peer_handshake_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.get(peer_id).and_then(Weak::upgrade) {
            return existing;
        }
        guard.retain(|_, weak| weak.strong_count() > 0);
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(peer_id.clone(), Arc::downgrade(&mutex));
        mutex
    }

    /// 撤权与准入串行，旧编号只映射同一对端及逻辑会话；记录限最近 4096 项。
    pub async fn revoke_standalone_session(&self, session_id: SessionId) -> Option<SessionId> {
        let _admission = self.admission.lock().await;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let claim = state
            .sessions
            .get(&session_id)
            .map(|session| &session.record)
            .filter(|record| {
                record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
            })
            .map(|record| (record.peer_endpoint.clone(), record.logical_session_id))
            .or_else(|| {
                state
                    .replaced_app_sessions
                    .iter()
                    .find(|(id, _, _)| *id == session_id)
                    .map(|(_, peer, logical)| (peer.clone(), *logical))
            })?;
        let active = state
            .sessions
            .values()
            .find(|session| {
                session.record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
                    && session.record.peer_endpoint == claim.0
                    && session.record.logical_session_id == claim.1
            })
            .map(|session| session.record.session_id);
        if !state.revoked_app_claims.contains(&claim) {
            if state.revoked_app_claims.len() == 4096 {
                state.revoked_app_claims.pop_front();
            }
            state.revoked_app_claims.push_back(claim);
        }
        active
    }

    /// 断开并回收单个入站会话（被动断网/通道结束路径）：移出活跃表、按常驻开关策略处理虚拟屏，再有界关闭底层传输。
    pub async fn disconnect_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        self.disconnect_session_inner(session_id, reason, deadline, false)
            .await
    }

    /// 主动踢出先封禁单应用逻辑身份并定位最新连接，桌面则只强制卸载指定会话的虚拟屏。
    pub async fn revoke_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        let revoke = self.revoke_standalone_session(session_id);
        let target = tokio::time::timeout(deadline.remaining(), revoke)
            .await
            .map_err(|_| AppError::Timeout("等待交互会话撤权超时".into()))?
            .unwrap_or(session_id);
        self.disconnect_session_inner(target, reason, deadline, true)
            .await
    }

    /// 先在硬件锁内摘除会话并交接槽位，再无锁关闭传输；驱动失败也要关闭连接并优先反馈清理错误。
    async fn disconnect_session_inner(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
        force_restore: bool,
    ) -> Result<bool, AppError> {
        let Some((session, restore)) = self.remove_session_and_restore(session_id, force_restore)
        else {
            return Ok(false);
        };
        let close = session.transport.close(reason, deadline.as_instant()).await;
        restore.and(close)?;
        Ok(true)
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.slot_registry.clear_all();
            guard.retained_virtual_displays.clear();
            if !guard.last_physical_displays.is_empty() {
                guard.config.displays = guard.last_physical_displays.clone();
            } else {
                guard.config.displays.retain(|d| !d.is_virtual);
            }
            guard.bump_topology_generation_with_reset(true);
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for mut session in drained {
            {
                let _vdd_guard = self
                    .virtual_display_op_lock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let _ = session.display_slots.restore_all_for_session(port);
                }
            }
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
        }

        let restore_all_res = {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.virtual_display_port
                .as_ref()
                .map_or(Ok(()), |port| port.restore_all())
        };
        restore_all_res?;
        Ok(())
    }
}

/// 挂载前一次临界区内读取的完整会话基线，供 `PendingDisplayAttach` 精确回滚原地改分辨率与新建挂载。
struct DisplayAttachFullBaseline {
    restore_active: Option<DisplayDescriptor>,
    before: Vec<VirtualDisplayHandle>,
    before_displays: Vec<DisplayDescriptor>,
    restore_negotiated: StreamNegotiation,
}

/// 一次虚拟屏挂载或原地改分辨率尝试的状态记录：分别追踪拓扑可见、采集绑定与对端送达三态。
///
/// 设计原因：拓扑提交后 runner 绑定仍可能失败，而 runner 已绑定后广播暂时失败绝不能拆除仍在工作的屏幕；
/// 同时，原地改分辨率（`InPlaceResize`）超时只允许回切旧分辨率与会话状态，绝不得误走 `rollback_unbound_attachment`
/// 或 `rollback_unconfirmed_attachment` 卸载已有在线虚拟屏。
#[derive(Clone, Debug, Default)]
pub struct PendingDisplayAttach {
    before: Vec<VirtualDisplayHandle>,
    before_displays: Vec<DisplayDescriptor>,
    restore_active: Option<DisplayDescriptor>,
    restore_negotiated: Option<StreamNegotiation>,
    attachment: Option<VirtualDisplayHandle>,
    topology_generation: Option<u64>,
    op: Option<super::display_slots::VirtualDisplayAttachOp>,
    topology_visible: bool,
    capture_bound: bool,
    peer_delivered: bool,
}

/// 原地改分辨率超时回滚所需的拓扑快照与句柄证据上下文。
pub struct InPlaceResizeRollback<'a> {
    pub session_id: SessionId,
    pub expected_topology_generation: Option<u64>,
    pub topology_visible: bool,
    pub previous: &'a VirtualDisplayHandle,
    pub current: &'a VirtualDisplayHandle,
    pub before_displays: &'a [DisplayDescriptor],
    pub restore_active: Option<&'a DisplayDescriptor>,
    pub restore_negotiated: Option<&'a StreamNegotiation>,
}

impl PendingDisplayAttach {
    /// 在同一次临界区内读取挂载前主流身份、协商参数、拓扑快照与已登记句柄，并初始化三态跟踪字段。
    pub fn begin(host: &HostSessionOrchestrator, session_id: SessionId) -> Self {
        match host.display_attach_full_baseline(session_id) {
            Some(base) => Self {
                before: base.before,
                before_displays: base.before_displays,
                restore_active: base.restore_active,
                restore_negotiated: Some(base.restore_negotiated),
                attachment: None,
                topology_generation: None,
                op: None,
                topology_visible: false,
                capture_bound: false,
                peer_delivered: false,
            },
            None => Self::default(),
        }
    }

    /// 记录当前尝试的精确虚拟屏句柄与其拓扑代际，供失败时拒绝迟到回滚。
    pub fn observe_attachment(&mut self, generation: u64, handle: VirtualDisplayHandle) {
        self.topology_generation = Some(generation);
        self.attachment = Some(handle);
    }

    /// 在控制消息完成驱动挂载/改分辨率后，记录本次明确的操作分类（`Create` / `Replace` / `InPlaceResize`）。
    pub fn observe_attached(&mut self, host: &HostSessionOrchestrator, session_id: SessionId) {
        self.op = host.take_last_virtual_display_attach_op(session_id);
    }

    /// 本次尝试是否走了原地改分辨率路径（用于指导轮询校验期望新分辨率并区分超时回滚策略）。
    pub fn is_in_place_resize(&self) -> bool {
        matches!(
            self.op,
            Some(super::display_slots::VirtualDisplayAttachOp::InPlaceResize { .. })
        )
    }

    /// 记录拓扑可见性，单独保留其代际以支持可见但未绑定的屏幕定向回收或原地模式回切。
    pub fn observe_topology_visibility(&mut self, generation: Option<u64>) {
        if let Some(generation) = generation {
            self.topology_generation = Some(generation);
            self.topology_visible = true;
        }
    }

    /// 记录 runner 已成功确认绑定；此状态决定是否允许回滚本次新屏或原地改分辨率。
    pub fn observe_capture_binding(&mut self, bound: bool) {
        self.capture_bound |= bound;
    }

    /// 记录对端是否收到拓扑；送达失败不清除已经成功的采集绑定。
    pub fn observe_peer_delivery(&mut self, delivered: bool) {
        self.peer_delivered |= delivered;
    }

    /// 本次挂载是否已进入当前被控端拓扑。
    pub fn is_topology_visible(&self) -> bool {
        self.topology_visible
    }

    /// 本次屏幕是否已成功绑定采集 runner，可据此区分可见与可用。
    pub fn is_capture_bound(&self) -> bool {
        self.capture_bound
    }

    /// 对端是否至少收到一次本次挂载拓扑。
    pub fn is_peer_delivered(&self) -> bool {
        self.peer_delivered
    }

    /// 仅回滚尚未绑定采集 runner 的尝试：已绑定屏即使送达失败也保留；
    /// 原地改分辨率仅回切旧分辨率与会话状态且绝不拆屏；新建/替换才按代际与句柄定向回收。
    pub fn rollback(
        &self,
        host: &HostSessionOrchestrator,
        session_id: SessionId,
    ) -> Result<(), AppError> {
        if self.capture_bound {
            return Ok(());
        }
        if let Some(super::display_slots::VirtualDisplayAttachOp::InPlaceResize {
            previous,
            current,
        }) = &self.op
        {
            return host.rollback_unconfirmed_in_place_resize(InPlaceResizeRollback {
                session_id,
                expected_topology_generation: self.topology_generation,
                topology_visible: self.topology_visible,
                previous,
                current,
                before_displays: &self.before_displays,
                restore_active: self.restore_active.as_ref(),
                restore_negotiated: self.restore_negotiated.as_ref(),
            });
        }
        if let (Some(handle), Some(generation)) = (&self.attachment, self.topology_generation) {
            host.rollback_unbound_attachment(
                session_id,
                generation,
                handle,
                self.restore_active.as_ref(),
            )?;
            return Ok(());
        }
        host.rollback_unconfirmed_attachment(session_id, &self.before, self.restore_active.as_ref())
    }
}
