//! 主控端会话编排器：负责建链、鉴权、流协商、代次防串扰、多屏订阅快照与有界断开回收。
//!
//! @author kongweiguang

mod handshake_flow;
mod types;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, atomic::AtomicU32},
    time::Instant,
};

use chrono::Utc;
use nndesk_domain::{
    AccessMode, DeviceId, EndpointIdentity, RemoteSession, SessionGeneration, SessionPhase,
    StreamProfile, TelemetrySnapshot, VideoCodecKind,
};
use nndesk_protocol::{ControlMessage, DisplayDescriptor, ReliableInputEvent, StreamNegotiation};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerTransport, TransportEndpoint},
};

pub(crate) use types::ViewerRuntimeState;
pub use types::{
    OLD_TRANSPORT_MICRO_TIMEOUT, ViewerConnectOptions, ViewerConnectRequest, ViewerSessionSnapshot,
};

/// 主控端远程会话用例编排器，串行推进状态机并与 `PeerTransport` 协作执行四平面协议。
pub struct ViewerSessionOrchestrator {
    pub(crate) endpoint: Arc<dyn TransportEndpoint>,
    pub(crate) state: Mutex<ViewerRuntimeState>,
    pub(crate) mouse_seq: AtomicU32,
}

impl ViewerSessionOrchestrator {
    /// 基于初始目标与画质档位创建处于 `Idle` 状态的会话编排器。
    pub fn new(
        endpoint: Arc<dyn TransportEndpoint>,
        target_endpoint: EndpointIdentity,
        device_id: Option<DeviceId>,
        access_mode: AccessMode,
        profile: StreamProfile,
    ) -> Result<Self, AppError> {
        let session =
            RemoteSession::new(target_endpoint, device_id, access_mode, profile, Utc::now())?;
        Ok(Self {
            endpoint,
            state: Mutex::new(ViewerRuntimeState {
                session,
                transport: None,
                negotiated: None,
                negotiation_revision: 0,
                local_supports_hevc: true,
                local_supports_yuv444: false,
                local_supports_hdr10: false,
                displays: Vec::new(),
                active_display_id: None,
                subscribed_displays: BTreeSet::new(),
                force_relay: false,
                remote_os: None,
                remote_host_name: None,
                remote_capabilities: None,
                remote_capabilities_ext: None,
                last_takeover_conflict: None,
            }),
            mouse_seq: AtomicU32::new(1),
        })
    }

    /// 读取最近一次建链协商因交互槽位冲突收到的结构化接管详情（供 UI 展示确认弹窗）。
    pub fn last_takeover_conflict(&self) -> Option<nndesk_protocol::SessionTakeoverConflict> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_takeover_conflict
            .clone()
    }

    /// 返回当前会话只读快照，供 GPUI 会话窗顶栏、控制中心与 HUD 消费。
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.snapshot_locked(&guard)
    }

    /// 获取当前活跃传输连接引用，供媒体解码管线读取 Plane 2 视频帧与 Plane 1 音频包。
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .transport
            .clone()
    }

    /// 采样底层本机端点当前已观测到的直连地址列表，供遥测按活跃路径域提取本机（控制端）真实 IP。
    pub fn local_direct_addrs(&self) -> Vec<String> {
        self.endpoint.local_direct_addrs()
    }

    /// 执行完整建链生命周期：先脱离终态并推进代次，再更新画质档位、建链、鉴权、流协商并进入 `Streaming`。
    pub async fn connect(
        &self,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.connect_with_options(request, ViewerConnectOptions::default(), deadline)
            .await
    }

    /// 带扩展能力声明与显式同账号接管选项的建链入口。
    pub async fn connect_with_options(
        &self,
        request: ViewerConnectRequest,
        options: ViewerConnectOptions,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let expected_gen = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let now = Utc::now();
            let transition = guard.session.begin_connect(now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard.local_supports_hevc = request
                .capabilities
                .supported_codecs
                .contains(&VideoCodecKind::Hevc);
            guard.local_supports_yuv444 = request.capabilities.supports_yuv444;
            guard.local_supports_hdr10 = request.capabilities.supports_hdr10;
            guard.last_takeover_conflict = None;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, now)?;
            transition.generation
        };

        self.run_handshake_pipeline(request, options, expected_gen, deadline)
            .await
    }

    /// 在断线或网络切换后推进会话代次、更新最新画质档位、尽力释放修饰键并执行有界重连。
    pub async fn reconnect(
        &self,
        reason: impl Into<String>,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.reconnect_with_options(reason, request, ViewerConnectOptions::default(), deadline)
            .await
    }

    /// 带扩展接管选项的重连入口，保持与 `connect_with_options` 行为一致。
    pub async fn reconnect_with_options(
        &self,
        reason: impl Into<String>,
        request: ViewerConnectRequest,
        options: ViewerConnectOptions,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let (old_transport, should_release_modifiers, next_gen) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let now = Utc::now();
            let can_input = guard.session.can_send_input();
            let transition = guard.session.enter_reconnecting(reason, now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard.local_supports_hevc = request
                .capabilities
                .supported_codecs
                .contains(&VideoCodecKind::Hevc);
            guard.local_supports_yuv444 = request.capabilities.supports_yuv444;
            guard.local_supports_hdr10 = request.capabilities.supports_hdr10;
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.remote_os = None;
            guard.remote_host_name = None;
            guard.remote_capabilities = None;
            guard.remote_capabilities_ext = None;
            guard.last_takeover_conflict = None;
            (guard.transport.take(), can_input, transition.generation)
        };

        if let Some(transport) = old_transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            let close_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
            if !close_budget.is_zero() {
                let close_until = deadline.as_instant().min(Instant::now() + close_budget);
                let _ = tokio::time::timeout(
                    close_budget,
                    transport.close("reconnecting", close_until),
                )
                .await;
            }
        }

        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_generation(&guard.session, next_gen)?;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, Utc::now())?;
        }

        self.run_handshake_pipeline(request, options, next_gen, deadline)
            .await
    }

    /// 按会话代次写入最新遥测指标，拒绝任何来自历史连接的迟到遥测数据。
    pub fn record_telemetry(
        &self,
        generation: SessionGeneration,
        snapshot: TelemetrySnapshot,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .session
            .record_telemetry(generation, snapshot, Utc::now())?;
        Ok(())
    }

    /// 按会话代次动态更新远端推送的最新显示器拓扑。
    pub fn update_displays(
        &self,
        generation: SessionGeneration,
        displays: Vec<DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_generation(&guard.session, generation)?;
        if let Some(active_id) = guard.active_display_id
            && !displays.is_empty()
            && !displays.iter().any(|d| d.id == active_id)
        {
            guard.active_display_id = displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .map(|d| d.id);
        }
        guard
            .subscribed_displays
            .retain(|id| displays.is_empty() || displays.iter().any(|d| d.id == *id));
        guard.displays = displays;
        Ok(())
    }

    /// 按会话代次动态更新远端热切编码器/色度/分辨率后的最新流协商参数。
    pub fn update_negotiated(
        &self,
        generation: SessionGeneration,
        negotiated: StreamNegotiation,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_generation(&guard.session, generation)?;
        guard.active_display_id = Some(negotiated.display_id);
        guard.subscribed_displays.insert(negotiated.display_id);
        guard.negotiated = Some(negotiated);
        guard.negotiation_revision = guard.negotiation_revision.saturating_add(1);
        Ok(())
    }

    /// 有界优雅断开（对 `Disconnecting`/终态幂等）：递增代次、尽力释放修饰键并在共享截止时间内关闭传输；
    /// 即使处于 `Failed`/`Closed` 终态早退也同步清零 `last_takeover_conflict`，避免显式关闭失败会话后残留旧冲突上下文。
    pub async fn disconnect(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (transport, should_release_modifiers, already_closing) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let phase = guard.session.phase();
            if phase.is_terminal() {
                guard.last_takeover_conflict = None;
                return Ok(self.snapshot_locked(&guard));
            }
            if phase == SessionPhase::Idle {
                guard.last_takeover_conflict = None;
                guard.session.mark_closed(Utc::now())?;
                return Ok(self.snapshot_locked(&guard));
            }
            let can_input = guard.session.can_send_input();
            let already_closing = phase == SessionPhase::Disconnecting;
            if !already_closing {
                guard.session.begin_disconnect(Utc::now())?;
            }
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.force_relay = false;
            guard.last_takeover_conflict = None;
            (guard.transport.take(), can_input, already_closing)
        };

        if let Some(transport) = transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            if !deadline.is_expired() {
                let closing_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    closing_budget,
                    transport.send_control(&ControlMessage::SessionClosing {
                        reason: reason.to_owned(),
                    }),
                )
                .await;
            }
            let _ = transport.close(reason, deadline.as_instant()).await;
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !already_closing && guard.session.phase() == SessionPhase::Disconnecting {
            guard.session.mark_closed(Utc::now())?;
        }
        Ok(self.snapshot_locked(&guard))
    }
}
