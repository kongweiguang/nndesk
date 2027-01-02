//! 被控端编排器构造、鉴权凭据、策略与显示器元数据配置。
//!
//! @author kongweiguang

use super::{DisplayEnumerator, HostInternalState, HostSessionConfig, HostSessionOrchestrator};
use crate::{
    error::AppError,
    host::{
        auth::HostAuthVerifier,
        incoming_handshake::pin_params_for_policy,
        virtual_display_registry::{VirtualDisplaySlotRegistry, extract_physical_displays},
    },
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort},
};
use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessPolicy, AssistAuthMode, BruteForceGuard, EndpointIdentity, TemporaryPin,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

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
    pub(crate) fn resolve_now(&self, fallback: DateTime<Utc>) -> DateTime<Utc> {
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
    pub(super) fn take_port_device_rebindings(&self) -> Vec<(String, String)> {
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
}
