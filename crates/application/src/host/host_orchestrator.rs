//! 被控端会话编排器：管理活跃会话、观看模式门禁、多槽位虚拟屏与多屏订阅编排及有界回收。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccessMode, AccessPolicy, BruteForceGuard, DeviceOs, EndpointIdentity, SessionId,
    StreamProfile, TemporaryPin,
};
use nndesk_protocol::{
    CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities, StreamNegotiation,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::HostAuthVerifier, control_router::recompute_session_negotiation,
        display_slots::SessionVirtualDisplaySlots, incoming_handshake::pin_params_for_policy,
    },
    ports::{
        media::{VirtualDisplayHandle, VirtualDisplayPort},
        transport::PeerTransport,
    },
};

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
    pub peer_endpoint: EndpointIdentity,
    pub granted_mode: AccessMode,
    pub negotiated: StreamNegotiation,
    pub peer_capabilities: CodecCapabilities,
    pub initial_profile: StreamProfile,
    pub current_profile: StreamProfile,
    pub active_display_id: u16,
    pub subscribed_displays: BTreeMap<u16, StreamProfile>,
    pub force_relay: bool,
    pub selected_audio_output_device: Option<String>,
    pub selected_audio_input_device: Option<String>,
    pub accepted_at: DateTime<Utc>,
}

pub(crate) struct ActiveHostSession {
    pub record: HostSessionRecord,
    pub transport: Arc<dyn PeerTransport>,
    pub display_slots: SessionVirtualDisplaySlots,
    pub prefer_hardware_codec: bool,
}

pub(crate) struct HostInternalState {
    pub policy: AccessPolicy,
    pub assist_auth_mode: AssistAuthMode,
    pub platform_capabilities: HostPlatformCapabilities,
    pub brute_force: BruteForceGuard,
    pub temporary_pin: Option<TemporaryPin>,
    pub unattended_secret: Option<Vec<u8>>,
    pub config: HostSessionConfig,
    pub sessions: HashMap<SessionId, ActiveHostSession>,
}

/// 被控端核心编排器：强制执行访问策略、防爆破锁定、能力协商、多槽位虚拟屏与多屏分窗隔离。
pub struct HostSessionOrchestrator {
    pub(crate) state: Mutex<HostInternalState>,
    pub(crate) verifier: Arc<dyn HostAuthVerifier>,
    pub(crate) virtual_display_port: Option<Arc<dyn VirtualDisplayPort>>,
}

impl HostSessionOrchestrator {
    /// 创建被控端编排器，注入安全策略、本机能力配置、鉴权核验器与可选多槽位虚拟屏端口。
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

    /// 热更新远程协助鉴权模式（`TempPinOnly` / `UnattendedOnly` / `Both`）。
    pub fn set_assist_auth_mode(&self, mode: AssistAuthMode) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode = mode;
    }

    /// 查询当前生效的远程协助鉴权模式。
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .assist_auth_mode
    }

    /// 热更新宿主机平台能力与缺失权限声明。
    pub fn set_platform_capabilities(&self, capabilities: HostPlatformCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities = capabilities;
    }

    /// 查询当前缓存的宿主机平台能力矩阵快照。
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .platform_capabilities
            .clone()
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
            .expect("host state mutex poisoned")
            .temporary_pin = Some(pin.clone());
        Ok(pin)
    }

    /// 按当前 `AccessPolicy.pin_rotation` 策略签发并替换本机 6 位临时协助 PIN。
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

    /// 检查当前临时 PIN 是否仍有效；若缺失、已过期或已被单次消耗则自动按策略轮换。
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

    /// 配置或清除无人值守模式核验密钥。
    pub fn set_unattended_secret(&self, secret: Option<Vec<u8>>) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .unattended_secret = secret;
    }

    /// 更新运行期安全访问策略。
    pub fn update_access_policy(&self, policy: AccessPolicy) -> Result<(), AppError> {
        policy.validate()?;
        self.state.lock().expect("host state mutex poisoned").policy = policy;
        Ok(())
    }

    /// 返回当前生效的安全访问策略快照。
    pub fn access_policy(&self) -> AccessPolicy {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .policy
            .clone()
    }

    /// 返回被控端当前宣告的编码器能力矩阵。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities
            .clone()
    }

    /// 热更新被控端宣告的编码器与音频设备能力矩阵。
    pub fn update_host_capabilities(&self, capabilities: CodecCapabilities) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .capabilities = capabilities;
    }

    /// 在虚拟显示器增删或物理拓扑恢复后原子刷新被控端显示器清单。
    pub fn update_displays(&self, displays: Vec<DisplayDescriptor>) {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .config
            .displays = displays;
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

    /// 查询指定活跃会话当前绑定的目标主显示器标识。
    pub fn active_display_id(&self, session_id: SessionId) -> Option<u16> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.record.active_display_id)
    }

    /// 查询指定会话已激活的全部多槽位虚拟显示器句柄快照。
    pub fn session_virtual_displays(&self, session_id: SessionId) -> Vec<VirtualDisplayHandle> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.active_handles())
            .unwrap_or_default()
    }

    /// 查询指定会话当前所有单连接分窗订阅的 `(display_id -> StreamProfile)` 映射。
    pub fn subscribed_displays(&self, session_id: SessionId) -> BTreeMap<u16, StreamProfile> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.display_slots.subscribed_displays().clone())
            .unwrap_or_default()
    }

    /// 返回当前所有活跃入站会话快照。
    pub fn active_sessions(&self) -> Vec<HostSessionRecord> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .values()
            .map(|entry| entry.record.clone())
            .collect()
    }

    /// 显式同步指定会话的硬/软编解码偏好（含软编重建失败回滚场景），并重算返回权威 `StreamNegotiation`。
    pub fn set_session_hardware_codec(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Option<StreamNegotiation> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        entry.prefer_hardware_codec = enabled;
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// 查询指定会话当前的硬/软编解码偏好（默认 `true`）。
    pub fn session_prefers_hardware_codec(&self, session_id: SessionId) -> Option<bool> {
        self.state
            .lock()
            .expect("host state mutex poisoned")
            .sessions
            .get(&session_id)
            .map(|entry| entry.prefer_hardware_codec)
    }

    /// 断开并彻底回收单个入站会话：移出活跃表、在截止时间内关闭传输并还原该会话全部虚拟显示器槽位。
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
        let Some(mut session) = removed else {
            return Ok(false);
        };
        let _ = session.transport.close(reason, deadline.as_instant()).await;
        if let Some(port) = self.virtual_display_port.as_deref() {
            session.display_slots.restore_all_for_session(port)?;
        }
        Ok(true)
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for mut session in drained {
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
            if let Some(port) = self.virtual_display_port.as_deref() {
                let _ = session.display_slots.restore_all_for_session(port);
            }
        }

        if let Some(port) = self.virtual_display_port.as_ref() {
            port.restore_all()?;
        }
        Ok(())
    }
}
