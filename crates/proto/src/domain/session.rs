//! 远程会话聚合根与显式状态机：封装合法状态转移表、单调代次防串扰与权限热切守卫。
//!
//! @author kongweiguang

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::domain::stream::{
    AccessMode, ChromaSubsampling, ColorDepth, CursorMode, QualityPreset, StreamProfile,
    TelemetrySnapshot, TransportPathKind, VideoCodecKind,
};
use crate::domain::{
    device::{DeviceId, EndpointIdentity},
    error::DomainError,
};

/// 自动重连次数默认上限，避免认证失败或远端永久离线时无限循环重试。
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;

/// 单次远程桌面会话的唯一标识。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// 生成新的会话唯一标识。
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// 单调递增会话代次：所有异步回执、解码帧、输入事件与重连回调必须校验代次，拒绝迟到结果覆盖新会话。
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
pub struct SessionGeneration(pub u64);

impl SessionGeneration {
    /// 返回下一个单调递增的代次值，使用饱和加法避免极端溢出回绕。
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// 判断传入代次是否与当前活跃代次完全匹配。
    pub fn is_current(self, candidate: Self) -> bool {
        self == candidate
    }
}

/// 远程桌面会话生命周期显式阶段。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionPhase {
    Idle,
    ResolvingPeer,
    ConnectingTransport,
    Authenticating,
    NegotiatingStream,
    Streaming,
    Reconnecting { attempt: u32 },
    Disconnecting,
    Closed,
    Failed,
}

impl SessionPhase {
    /// 判断是否允许从当前阶段合法转移至目标阶段，所有状态跳转必须经过此单一真值表。
    pub fn can_transition_to(self, next: Self) -> bool {
        match (self, next) {
            (Self::Idle, Self::ResolvingPeer | Self::ConnectingTransport | Self::Closed) => true,
            (
                Self::ResolvingPeer,
                Self::ConnectingTransport | Self::Disconnecting | Self::Failed | Self::Closed,
            ) => true,
            (
                Self::ConnectingTransport,
                Self::Authenticating
                | Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Authenticating,
                Self::NegotiatingStream | Self::Disconnecting | Self::Failed | Self::Closed,
            ) => true,
            (
                Self::NegotiatingStream,
                Self::Streaming
                | Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Streaming,
                Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Reconnecting { attempt },
                Self::Reconnecting {
                    attempt: next_attempt,
                },
            ) => next_attempt == attempt.saturating_add(1),
            (
                Self::Reconnecting { .. },
                Self::ResolvingPeer
                | Self::ConnectingTransport
                | Self::Authenticating
                | Self::NegotiatingStream
                | Self::Streaming
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (Self::Disconnecting, Self::Closed | Self::Failed) => true,
            (
                Self::Closed | Self::Failed,
                Self::Idle | Self::ResolvingPeer | Self::ConnectingTransport,
            ) => true,
            (Self::Failed, Self::Closed) => true,
            _ => false,
        }
    }

    /// 判断会话是否处于终态（已关闭或已失败）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Failed)
    }

    /// 判断会话当前是否处于活跃推流阶段。
    pub fn is_streaming(self) -> bool {
        matches!(self, Self::Streaming)
    }
}

impl fmt::Display for SessionPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::ResolvingPeer => f.write_str("ResolvingPeer"),
            Self::ConnectingTransport => f.write_str("ConnectingTransport"),
            Self::Authenticating => f.write_str("Authenticating"),
            Self::NegotiatingStream => f.write_str("NegotiatingStream"),
            Self::Streaming => f.write_str("Streaming"),
            Self::Reconnecting { attempt } => write!(f, "Reconnecting(attempt={attempt})"),
            Self::Disconnecting => f.write_str("Disconnecting"),
            Self::Closed => f.write_str("Closed"),
            Self::Failed => f.write_str("Failed"),
        }
    }
}

/// 合法状态转移结果记录，供应用层发布事件与审计日志。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionTransition {
    pub from: SessionPhase,
    pub to: SessionPhase,
    pub generation: SessionGeneration,
}

/// 远程桌面会话聚合根，持有显式状态机、单调代次、权限模式、热切换画质配置与最新遥测。
#[derive(Clone, Debug)]
pub struct RemoteSession {
    id: SessionId,
    device_id: Option<DeviceId>,
    target_endpoint: EndpointIdentity,
    generation: SessionGeneration,
    phase: SessionPhase,
    access_mode: AccessMode,
    profile: StreamProfile,
    telemetry: TelemetrySnapshot,
    max_reconnect_attempts: u32,
    last_error: Option<String>,
    connected_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

impl RemoteSession {
    /// 构造处于 `Idle` 初始态的会话聚合，并先校验初始 `StreamProfile` 合法性。
    pub fn new(
        target_endpoint: EndpointIdentity,
        device_id: Option<DeviceId>,
        access_mode: AccessMode,
        profile: StreamProfile,
        now: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        profile.validate()?;
        Ok(Self {
            id: SessionId::new(),
            device_id,
            target_endpoint,
            generation: SessionGeneration(1),
            phase: SessionPhase::Idle,
            access_mode,
            profile,
            telemetry: TelemetrySnapshot::default(),
            max_reconnect_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            last_error: None,
            connected_at: None,
            updated_at: now,
        })
    }

    /// 返回会话唯一标识。
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// 返回关联的设备簿主键（临时协助会话可为空）。
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// 返回目标对端节点标识。
    pub fn target_endpoint(&self) -> &EndpointIdentity {
        &self.target_endpoint
    }

    /// 返回当前活跃会话代次。
    pub fn generation(&self) -> SessionGeneration {
        self.generation
    }

    /// 返回当前会话生命周期阶段。
    pub fn phase(&self) -> SessionPhase {
        self.phase
    }

    /// 返回当前生效的权限模式（可能被被控端安全策略降级为 `ViewOnly`）。
    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    /// 返回当前生效的串流画质档位。
    pub fn profile(&self) -> &StreamProfile {
        &self.profile
    }

    /// 返回最新通过代次校验的遥测快照。
    pub fn telemetry(&self) -> &TelemetrySnapshot {
        &self.telemetry
    }

    /// 返回最近一次失败原因摘要（若存在）。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 返回首次进入 `Streaming` 的时间戳，供会话顶栏实时计时器使用。
    pub fn connected_at(&self) -> Option<DateTime<Utc>> {
        self.connected_at
    }

    /// 返回最后一次状态更新时间。
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    /// 判断输入代次是否仍属于当前活跃会话。
    pub fn is_generation_current(&self, candidate: SessionGeneration) -> bool {
        self.generation.is_current(candidate)
    }

    /// 判断当前是否允许向远端发送键鼠注入事件：仅在 `Streaming` 且 `FullControl` 时放行。
    pub fn can_send_input(&self) -> bool {
        self.phase == SessionPhase::Streaming && self.access_mode == AccessMode::FullControl
    }

    /// 配置自动重连最大尝试次数（至少为 1），供测试与用户策略定制。
    pub fn set_max_reconnect_attempts(&mut self, max_attempts: u32) -> Result<(), DomainError> {
        if max_attempts == 0 {
            return Err(DomainError::invalid_argument(
                "max_reconnect_attempts",
                "最大重连次数至少为 1",
            ));
        }
        self.max_reconnect_attempts = max_attempts;
        Ok(())
    }

    /// 启动一次新的连接流程：先校验状态转移合法性，再清空历史错误并在从终态重启时递增代次。
    pub fn begin_connect(&mut self, now: DateTime<Utc>) -> Result<SessionTransition, DomainError> {
        if !self.phase.can_transition_to(SessionPhase::ResolvingPeer) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: SessionPhase::ResolvingPeer.to_string(),
            });
        }
        if self.phase.is_terminal() {
            self.generation = self.generation.next();
        }
        self.last_error = None;
        self.transition_to(SessionPhase::ResolvingPeer, now)
    }

    /// 校验并推进到下一个合法生命周期阶段，进入 `Streaming` 时记录建链时间。
    pub fn transition_to(
        &mut self,
        next: SessionPhase,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        if !self.phase.can_transition_to(next) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: next.to_string(),
            });
        }
        let from = self.phase;
        self.phase = next;
        self.updated_at = now;
        if next == SessionPhase::Streaming && self.connected_at.is_none() {
            self.connected_at = Some(now);
        }
        Ok(SessionTransition {
            from,
            to: next,
            generation: self.generation,
        })
    }

    /// 进入或递增重连阶段，同时推进 `SessionGeneration` 防止旧连接迟到帧污染新连接。
    pub fn enter_reconnecting(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let next_attempt = match self.phase {
            SessionPhase::Reconnecting { attempt } => attempt.saturating_add(1),
            _ => 1,
        };
        if next_attempt > self.max_reconnect_attempts {
            return Err(DomainError::PolicyDenied {
                reason: format!("已达到最大自动重连次数 {}", self.max_reconnect_attempts),
            });
        }
        let target = SessionPhase::Reconnecting {
            attempt: next_attempt,
        };
        if !self.phase.can_transition_to(target) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: target.to_string(),
            });
        }
        let from = self.phase;
        self.generation = self.generation.next();
        self.phase = target;
        self.last_error = Some(reason.into());
        self.updated_at = now;
        Ok(SessionTransition {
            from,
            to: target,
            generation: self.generation,
        })
    }

    /// 启动优雅断开流程并立即递增代次，确保断连过程中的残留回调与解码帧立刻失效。
    pub fn begin_disconnect(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Disconnecting) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Disconnecting.to_string(),
            });
        }
        self.generation = self.generation.next();
        self.phase = SessionPhase::Disconnecting;
        self.updated_at = now;
        Ok(SessionTransition {
            from,
            to: SessionPhase::Disconnecting,
            generation: self.generation,
        })
    }

    /// 标记会话进入已关闭终态并清空当前连接计时；若未经过 `Disconnecting` 则同时递增代次。
    pub fn mark_closed(&mut self, now: DateTime<Utc>) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Closed) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Closed.to_string(),
            });
        }
        if from != SessionPhase::Disconnecting {
            self.generation = self.generation.next();
        }
        let transition = self.transition_to(SessionPhase::Closed, now)?;
        self.connected_at = None;
        Ok(transition)
    }

    /// 标记会话失败、递增代次屏蔽旧回调并保留可读失败原因，禁止吞错。
    pub fn mark_failed(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Failed) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Failed.to_string(),
            });
        }
        self.generation = self.generation.next();
        let transition = self.transition_to(SessionPhase::Failed, now)?;
        self.last_error = Some(reason.into());
        self.connected_at = None;
        Ok(transition)
    }

    /// 按被控端鉴权回执更新最终授予的访问模式（例如由 `FullControl` 降级为 `ViewOnly`）。
    pub fn apply_granted_access_mode(&mut self, granted: AccessMode, now: DateTime<Utc>) {
        self.access_mode = granted;
        self.updated_at = now;
    }

    /// 热更新串流画质配置，终态会话禁止修改；支持在 `Streaming` 中零断连生效。
    pub fn update_profile(
        &mut self,
        profile: StreamProfile,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.phase.is_terminal() {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: "UpdateProfile".to_owned(),
            });
        }
        profile.validate()?;
        self.profile = profile;
        self.updated_at = now;
        Ok(())
    }

    /// 写入最新遥测快照；终态会话直接拒绝，活跃态严格校验代次以拒绝历史连接迟到数据。
    pub fn record_telemetry(
        &mut self,
        generation: SessionGeneration,
        snapshot: TelemetrySnapshot,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.phase.is_terminal() {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: "RecordTelemetry".to_owned(),
            });
        }
        if !self.is_generation_current(generation) {
            return Err(DomainError::StaleGeneration {
                current: self.generation.0,
                received: generation.0,
            });
        }
        self.telemetry = snapshot;
        self.updated_at = now;
        Ok(())
    }
}
