//! 被控端会话编排器：处理入站握手、防爆破准入、观看模式门禁、单会话回收与虚拟屏拓扑还原。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessDecision, AccessMode, AccessPolicy, BruteForceGuard, DeviceOs, EndpointIdentity,
    SessionId, StreamProfile, TemporaryPin,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, ControlMessage, DisplayDescriptor, HostPlatformCapabilities,
    PROTOCOL_VERSION, StreamNegotiation,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::auth::{HostAuthVerifier, generate_challenge_nonce, negotiate_stream_parameters},
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::PeerTransport,
    },
    viewer::handshake::{recv_control_with_deadline, send_control_with_deadline},
};

/// 远程协助鉴权方式门控策略：严格约束入站连接允许使用的交互式认证方式，
/// 根治切换为 `UnattendedOnly` 后仍可凭内存残留临时 PIN 登录的安全漏洞。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AssistAuthMode {
    /// 仅允许 6 位临时验证码（即使已配置无人值守密码也绝不放行密码鉴权）。
    TempPinOnly,
    /// 仅允许固定无人值守密码（即使内存中存在未过期临时 PIN 也绝不放行 PIN 鉴权）。
    UnattendedOnly,
    /// 临时验证码与无人值守密码两者均可（默认兼容既有会话与测试）。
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
    pub peer_endpoint: EndpointIdentity,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub peer_capabilities: CodecCapabilities,
    pub initial_profile: StreamProfile,
    pub active_display_id: u16,
    pub accepted_at: DateTime<Utc>,
}

struct ActiveHostSession {
    record: HostSessionRecord,
    transport: Arc<dyn PeerTransport>,
    virtual_display: Option<VirtualDisplayHandle>,
}

struct HostInternalState {
    policy: AccessPolicy,
    assist_auth_mode: AssistAuthMode,
    platform_capabilities: HostPlatformCapabilities,
    brute_force: BruteForceGuard,
    temporary_pin: Option<TemporaryPin>,
    unattended_secret: Option<Vec<u8>>,
    config: HostSessionConfig,
    sessions: HashMap<SessionId, ActiveHostSession>,
}

/// 被控端核心编排器：强制执行访问策略、防爆破锁定、能力协商、多客户端隔离与虚拟屏还原。
pub struct HostSessionOrchestrator {
    state: Mutex<HostInternalState>,
    verifier: Arc<dyn HostAuthVerifier>,
    virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
}

impl HostSessionOrchestrator {
    /// 创建被控端编排器，注入安全策略、本机能力配置、鉴权核验器与可选虚拟屏端口。
    pub fn new(
        policy: AccessPolicy,
        config: HostSessionConfig,
        verifier: Arc<dyn HostAuthVerifier>,
        virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
    ) -> Result<Self, AppError> {
        policy.validate()?;
        config.default_profile.validate()?;
        Ok(Self {
            state: Mutex::new(HostInternalState {
                policy,
                assist_auth_mode: AssistAuthMode::Both,
                platform_capabilities: HostPlatformCapabilities::default(),
                brute_force: BruteForceGuard::new(),
                temporary_pin: None,
                unattended_secret: None,
                config,
                sessions: HashMap::new(),
            }),
            verifier,
            virtual_display_port,
        })
    }

    /// 热更新远程协助鉴权模式（`TempPinOnly` / `UnattendedOnly` / `Both`），立即作用于后续全部入站握手。
    pub fn set_assist_auth_mode(&self, mode: AssistAuthMode) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.assist_auth_mode = mode;
    }

    /// 查询当前生效的远程协助鉴权模式。
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode
    }

    /// 热更新宿主机平台能力与缺失权限声明，供握手通过后通过 `ControlMessage::HostInfo` 如实下发。
    pub fn set_platform_capabilities(&self, capabilities: HostPlatformCapabilities) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.platform_capabilities = capabilities;
    }

    /// 查询当前缓存的宿主机平台能力矩阵快照。
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities
            .clone()
    }

    /// 轮换本机 6 位临时协助 PIN 并返回新 PIN 供远程协助页展示。
    pub fn rotate_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<TemporaryPin, AppError> {
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 按当前 `AccessPolicy.pin_rotation` 策略签发并替换本机 6 位临时协助 PIN。
    ///
    /// 设计约束：`EveryMinutes(m)` 严格采用 `m * 60` 秒有效期；`PerSession` 设为单次消费并配合后台自动补发；
    /// `Disabled` 设为 24 小时并在临期自动续签，杜绝“30 分钟后静默永久失效”断链。
    pub fn rotate_temporary_pin_with_policy(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let (ttl_secs, single_use) = pin_params_for_policy(guard.policy.pin_rotation);
        let pin = TemporaryPin::generate_from_entropy(entropy, now, ttl_secs, single_use)?;
        guard.temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 检查当前临时 PIN 是否仍有效且未临期；若缺失、已过期或已被单次会话消耗，则按策略即时自动轮换。
    pub fn ensure_fresh_temporary_pin(
        &self,
        entropy: [u8; 8],
        now: DateTime<Utc>,
    ) -> Result<TemporaryPin, AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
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

    /// 配置或清除无人值守模式核验密钥（由基础设施层 Vault 解密后注入内存）。
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.unattended_secret = secret;
    }

    /// 更新运行期安全访问策略（先校验不变量再原子替换）。
    pub fn update_access_policy(&self, policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.policy = policy;
        Ok(())
    }

    /// 返回当前生效的安全访问策略快照，供组合根叠加同账号免 PIN 信任节点。
    pub fn access_policy(&self) -> AccessPolicy {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .policy
            .clone()
    }

    /// 返回被控端当前宣告的编码器能力矩阵，供推流中热切 `UpdateProfile` 执行能力钳制。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities
            .clone()
    }

    /// 在虚拟显示器激活或物理拓扑恢复后原子刷新被控端显示器清单。
    pub fn update_displays(&self, displays: Vec<DisplayDescriptor>) {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.config.displays = displays;
    }

    /// 返回当前被控端已缓存的显示器拓扑快照。
    pub fn displays(&self) -> Vec<DisplayDescriptor> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .displays
            .clone()
    }

    /// 查询指定活跃会话当前绑定的目标显示器标识。
    pub fn active_display_id(&self, session_id: SessionId) -> Option<u16> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.active_display_id)
    }

    /// 返回当前所有活跃入站会话快照。
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        guard
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// 接入一条新的入站 P2P 连接并完成全量握手、防爆破校验、鉴权、拓扑同步与流协商。
    pub async fn handle_incoming_peer(
        &self,
        transport: Box<dyn PeerTransport>,
        now: DateTime<Utc>,
        deadline: ShutdownDeadline,
    ) -> Result<HostSessionRecord, AppError> {
        let transport: Arc<dyn PeerTransport> = Arc::from(transport);
        let peer_id = transport.remote_endpoint_id();

        let precheck = {
            let guard = self.state.lock().expect("host state mutex poisoned");
            match guard.brute_force.check_allowed(&peer_id, now) {
                Ok(()) => {
                    let decision = guard.policy.evaluate_peer(&peer_id, now);
                    let methods = build_allowed_methods(&decision, &guard, now);
                    Ok((decision, methods))
                }
                Err(lockout_err) => Err(lockout_err),
            }
        };

        let (decision, methods) = match precheck {
            Ok(ok) => ok,
            Err(lockout_err) => {
                reject_and_close(
                    &transport,
                    lockout_err.to_string(),
                    "auth locked out",
                    deadline,
                )
                .await;
                return Err(AppError::Domain(lockout_err));
            }
        };

        if let AccessDecision::Denied { reason } = decision {
            reject_and_close(&transport, reason.clone(), "access denied", deadline).await;
            return Err(AppError::PermissionDenied(reason));
        }

        let hello = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::Hello(hello) => hello,
            other => {
                let _ = transport
                    .close("unexpected hello", deadline.as_instant())
                    .await;
                return Err(AppError::Transport(format!("期望 Hello，收到 {other:?}")));
            }
        };

        if hello.protocol_version != PROTOCOL_VERSION {
            let reason = format!(
                "协议版本不兼容：主机 v{PROTOCOL_VERSION}，客户端 v{}",
                hello.protocol_version
            );
            reject_and_close(&transport, reason, "version mismatch", deadline).await;
            return Err(AppError::AuthFailed("协议版本不兼容".to_owned()));
        }

        let nonce = generate_challenge_nonce();
        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthChallenge {
                nonce,
                methods: methods.clone(),
            },
            deadline,
        )
        .await?;

        let proof = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::AuthResponse(proof) => proof,
            other => {
                let _ = transport
                    .close("unexpected auth", deadline.as_instant())
                    .await;
                return Err(AppError::AuthFailed(format!(
                    "期望 AuthResponse，收到 {other:?}"
                )));
            }
        };

        let (
            verified,
            granted_mode,
            displays,
            host_caps,
            default_profile,
            host_os,
            host_name,
            platform_capabilities,
        ) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let method_allowed = methods.contains(&proof.method);
            let ok = method_allowed
                && self.verifier.verify_proof(
                    &peer_id,
                    &nonce,
                    &proof,
                    guard.temporary_pin.as_ref(),
                    guard.unattended_secret.as_deref(),
                    now,
                );
            if !ok {
                let policy_snapshot = guard.policy.clone();
                guard
                    .brute_force
                    .record_failure(&peer_id, &policy_snapshot, now);
                (
                    false,
                    AccessMode::ViewOnly,
                    Vec::new(),
                    guard.config.capabilities.clone(),
                    guard.config.default_profile.clone(),
                    guard.config.host_os,
                    guard.config.host_name.clone(),
                    guard.platform_capabilities.clone(),
                )
            } else {
                guard.brute_force.record_success(&peer_id);
                if proof.method == AuthMethod::TemporaryPin
                    && let Some(pin) = guard.temporary_pin.as_mut()
                {
                    let code = pin.code().to_owned();
                    let _ = pin.verify_and_consume(&code, now);
                }
                let max_mode = match decision {
                    AccessDecision::TrustedDirect { granted_mode } => granted_mode,
                    AccessDecision::RequireAuthentication { max_mode, .. } => max_mode,
                    AccessDecision::Denied { .. } => AccessMode::ViewOnly,
                };
                let granted = guard
                    .policy
                    .resolve_granted_mode(hello.requested_mode, max_mode);
                (
                    true,
                    granted,
                    guard.config.displays.clone(),
                    guard.config.capabilities.clone(),
                    guard.config.default_profile.clone(),
                    guard.config.host_os,
                    guard.config.host_name.clone(),
                    guard.platform_capabilities.clone(),
                )
            }
        };

        if !verified {
            reject_and_close(
                &transport,
                "凭据错误或临时 PIN 已过期".to_owned(),
                "auth failed",
                deadline,
            )
            .await;
            return Err(AppError::AuthFailed("凭据错误或临时 PIN 已过期".to_owned()));
        }

        send_control_with_deadline(
            &transport,
            &ControlMessage::AuthResult {
                accepted: true,
                reason: None,
                granted_mode,
            },
            deadline,
        )
        .await?;

        let requested_profile = match recv_control_with_deadline(&transport, deadline).await? {
            ControlMessage::UpdateProfile(profile) => {
                profile.validate()?;
                profile
            }
            _ => default_profile,
        };

        let negotiated = negotiate_stream_parameters(
            &requested_profile,
            &hello.capabilities,
            &host_caps,
            &displays,
        );

        send_control_with_deadline(
            &transport,
            &ControlMessage::HostInfo {
                host_os,
                host_name,
                capabilities: platform_capabilities,
            },
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::DisplayTopology(displays),
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::NegotiateStream(negotiated.clone()),
            deadline,
        )
        .await?;

        let record = HostSessionRecord {
            session_id: SessionId::new(),
            peer_endpoint: peer_id,
            granted_mode,
            active_display_id: negotiated.display_id,
            negotiated,
            peer_capabilities: hello.capabilities,
            initial_profile: requested_profile,
            accepted_at: now,
        };

        let mut guard = self.state.lock().expect("host state mutex poisoned");
        guard.sessions.insert(
            record.session_id,
            ActiveHostSession {
                record: record.clone(),
                transport,
                virtual_display: None,
            },
        );
        Ok(record)
    }

    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 的一切宿主变更指令，避免虚屏句柄泄漏与单会话僵尸残留。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some(removed) = guard.sessions.remove(&session_id) else {
                return Ok(());
            };
            drop(guard);
            if removed.record.granted_mode == AccessMode::FullControl {
                let _ = input_injector.release_all_modifiers();
            }
            if let (Some(port), Some(handle)) =
                (self.virtual_display_port.as_ref(), removed.virtual_display)
            {
                port.restore_physical_topology(&handle)?;
            }
            return Ok(());
        }

        let entry = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                Ok(())
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                require_full_control(entry.record.granted_mode, "变更远端显示器拓扑")?;
                let port = self.virtual_display_port.as_ref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                // 先还原该会话此前激活的虚拟显示器，仅在还原成功或句柄已不存在时才清除引用，防止失败丢失句柄。
                if let Some(previous) = entry.virtual_display.as_ref() {
                    match port.restore_physical_topology(previous) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            entry.virtual_display = None;
                        }
                        Err(err) => return Err(err),
                    }
                }
                let handle = port.create_or_activate(VirtualDisplaySpec {
                    width: *width,
                    height: *height,
                    refresh_hz: *refresh_hz,
                    make_primary: *make_primary,
                })?;
                entry.record.active_display_id = handle.display_id;
                entry.virtual_display = Some(handle);
                Ok(())
            }
            ControlMessage::RestoreDisplays => {
                require_full_control(entry.record.granted_mode, "还原远端显示器拓扑")?;
                if let (Some(port), Some(handle)) = (
                    self.virtual_display_port.as_ref(),
                    entry.virtual_display.as_ref(),
                ) {
                    match port.restore_physical_topology(handle) {
                        Ok(()) => {
                            entry.virtual_display = None;
                        }
                        Err(AppError::NotFound(_)) => {
                            entry.virtual_display = None;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
            }
            ControlMessage::SetDisplayMode { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器分辨率")
            }
            ControlMessage::SetDisplayScale { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器缩放比例")
            }
            ControlMessage::LaunchRemoteApp { .. } => {
                require_full_control(entry.record.granted_mode, "启动被控端快速启动应用")
            }
            ControlMessage::PowerAction(_) => {
                require_full_control(entry.record.granted_mode, "执行远端电源或安全组合键动作")
            }
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "写入被控端剪贴板")
            }
            _ => Ok(()),
        }
    }

    /// 断开并彻底回收单个入站会话：移出活跃表、在截止时间内关闭传输并还原该会话的虚拟显示器。
    pub async fn disconnect_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        let removed = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.sessions.remove(&session_id)
        };
        let Some(session) = removed else {
            return Ok(false);
        };
        let _ = session.transport.close(reason, deadline.as_instant()).await;
        if let (Some(port), Some(handle)) =
            (self.virtual_display_port.as_ref(), session.virtual_display)
        {
            port.restore_physical_topology(&handle)?;
        }
        Ok(true)
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for session in drained {
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
            if let (Some(port), Some(handle)) =
                (self.virtual_display_port.as_ref(), session.virtual_display)
            {
                let _ = port.restore_physical_topology(&handle);
            }
        }

        if let Some(port) = self.virtual_display_port.as_ref() {
            port.restore_all()?;
        }
        Ok(())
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

/// 在截止时间内尽力向客户端下发可读中文拒绝原因并优雅关闭传输，避免客户端看到裸断连。
async fn reject_and_close(
    transport: &Arc<dyn PeerTransport>,
    reason: String,
    close_reason: &str,
    deadline: ShutdownDeadline,
) {
    let _ = send_control_with_deadline(
        transport,
        &ControlMessage::AuthResult {
            accepted: false,
            reason: Some(reason),
            granted_mode: AccessMode::ViewOnly,
        },
        deadline,
    )
    .await;
    let _ = transport.close(close_reason, deadline.as_instant()).await;
}

/// 根据准入决策、`AssistAuthMode` 门控与当前时刻仍有效的凭据组装允许的鉴权方式列表，
/// 严格过滤被模式禁用的认证通道及已过期/已消耗 PIN。
fn build_allowed_methods(
    decision: &AccessDecision,
    state: &HostInternalState,
    now: DateTime<Utc>,
) -> Vec<AuthMethod> {
    let mut methods = Vec::new();
    if matches!(decision, AccessDecision::TrustedDirect { .. }) {
        methods.push(AuthMethod::TrustedPeerKey);
    }
    let pin_allowed = matches!(
        state.assist_auth_mode,
        AssistAuthMode::TempPinOnly | AssistAuthMode::Both
    );
    if pin_allowed
        && state
            .temporary_pin
            .as_ref()
            .is_some_and(|pin| pin.is_active(now))
    {
        methods.push(AuthMethod::TemporaryPin);
    }
    let unattended_allowed = matches!(
        state.assist_auth_mode,
        AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
    );
    if unattended_allowed && state.policy.allow_unattended && state.unattended_secret.is_some() {
        methods.push(AuthMethod::UnattendedPassword);
    }
    methods
}

/// 将领域 `PinRotationPolicy` 映射为 `(ttl_secs, single_use)` 参数对。
fn pin_params_for_policy(policy: nndesk_domain::PinRotationPolicy) -> (u64, bool) {
    match policy {
        nndesk_domain::PinRotationPolicy::EveryMinutes(minutes) => (
            u64::from(minutes).saturating_mul(60).clamp(60, 86_400),
            false,
        ),
        nndesk_domain::PinRotationPolicy::PerSession => (1_800, true),
        nndesk_domain::PinRotationPolicy::Disabled => (86_400, false),
    }
}
