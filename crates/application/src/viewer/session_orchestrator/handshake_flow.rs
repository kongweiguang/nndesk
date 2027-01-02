//! 主控端会话编排器握手流水线、代次守卫与快照投影辅助方法。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::Utc;
use nndesk_domain::{AccessMode, RemoteSession, SessionGeneration, SessionPhase};
use nndesk_protocol::{ControlMessage, PeerCapabilitiesExtInfo};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    ports::transport::PeerTransport,
    viewer::handshake::{
        execute_viewer_auth, execute_viewer_stream_negotiation_with_conflict,
        send_control_with_deadline,
    },
};

use super::{
    ViewerSessionOrchestrator,
    types::{
        ViewerConnectOptions, ViewerConnectRequest, ViewerRuntimeState, ViewerSessionSnapshot,
    },
};

impl ViewerSessionOrchestrator {
    /// 首次登记逻辑身份，重连只递增代次，禁止以设备身份隐式抢占；显式接管需由调用方在 `options` 中声明。
    pub(super) async fn run_handshake_pipeline(
        &self,
        request: ViewerConnectRequest,
        options: ViewerConnectOptions,
        expected_gen: SessionGeneration,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let transport: Arc<dyn PeerTransport> = match self
            .endpoint
            .connect(request.target.clone(), deadline.as_instant())
            .await
        {
            Ok(conn) => Arc::from(conn),
            Err(err) => {
                self.mark_failed_if_current(expected_gen, err.to_string());
                return Err(err);
            }
        };

        if let Err(err) = self.transition_if_current(expected_gen, SessionPhase::Authenticating) {
            let _ = transport
                .close("generation superseded", deadline.as_instant())
                .await;
            return Err(err);
        }

        let mut takeover_conflict = None;
        let handshake_result = async {
            let granted_mode = execute_viewer_auth(&transport, &request, deadline).await?;
            self.transition_if_current(expected_gen, SessionPhase::NegotiatingStream)?;
            if !request.capabilities.supported_codecs.is_empty() {
                let logical_session_id = self.snapshot().session_id.0;
                send_control_with_deadline(
                    &transport,
                    &ControlMessage::SessionReconnectClaim {
                        logical_session_id,
                        session_generation: expected_gen.0,
                    },
                    deadline,
                )
                .await?;
            }
            if options.force_takeover && !request.capabilities.supported_codecs.is_empty() {
                send_control_with_deadline(
                    &transport,
                    &ControlMessage::SessionTakeoverRequest {
                        force_replace_desktop: true,
                    },
                    deadline,
                )
                .await?;
            }
            let bootstrap = execute_viewer_stream_negotiation_with_conflict(
                &transport,
                &request,
                &mut takeover_conflict,
                deadline,
            )
            .await?;
            Ok::<_, AppError>((granted_mode, bootstrap))
        }
        .await;

        if let Some(conflict) = takeover_conflict {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.session.is_generation_current(expected_gen) {
                guard.last_takeover_conflict = Some(conflict);
            }
        }

        match handshake_result {
            Ok((granted_mode, bootstrap)) => {
                let commit_result = {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    match self.ensure_generation(&guard.session, expected_gen) {
                        Ok(()) => guard
                            .session
                            .transition_to(SessionPhase::Streaming, Utc::now())
                            .map(|_| {
                                guard
                                    .session
                                    .apply_granted_access_mode(granted_mode, Utc::now());
                                guard.active_display_id = Some(bootstrap.negotiated.display_id);
                                guard.subscribed_displays.clear();
                                guard
                                    .subscribed_displays
                                    .insert(bootstrap.negotiated.display_id);
                                guard.displays = bootstrap.displays;
                                guard.negotiated = Some(bootstrap.negotiated);
                                guard.negotiation_revision =
                                    guard.negotiation_revision.saturating_add(1);
                                guard.remote_os = bootstrap.remote_os;
                                guard.remote_host_name = bootstrap.remote_host_name;
                                guard.remote_capabilities = bootstrap.remote_capabilities;
                                guard.remote_capabilities_ext = bootstrap.remote_capabilities_ext;
                                guard.transport = Some(Arc::clone(&transport));
                                self.snapshot_locked(&guard)
                            })
                            .map_err(AppError::from),
                        Err(err) => Err(err),
                    }
                };
                match commit_result {
                    Ok(snapshot) => Ok(snapshot),
                    Err(err) => {
                        let _ = transport
                            .close("generation superseded", deadline.as_instant())
                            .await;
                        Err(err)
                    }
                }
            }
            Err(err) => {
                let _ = transport
                    .close("handshake failed", deadline.as_instant())
                    .await;
                self.mark_failed_if_current(expected_gen, err.to_string());
                Err(err)
            }
        }
    }

    /// 校验控制权限与会话阶段并返回活跃传输句柄，供控制指令路径复用。
    pub(crate) fn require_control_transport(&self) -> Result<Arc<dyn PeerTransport>, AppError> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.session.access_mode() == AccessMode::ViewOnly {
            return Err(AppError::PermissionDenied(
                "当前为观看模式，禁止向远端执行控制操作".to_owned(),
            ));
        }
        if !guard.session.can_send_input() {
            return Err(AppError::InvalidState(format!(
                "当前阶段 {:?} 不允许发送远端控制指令",
                guard.session.phase()
            )));
        }
        guard
            .transport
            .clone()
            .ok_or_else(|| AppError::InvalidState("活动传输连接不存在".to_owned()))
    }

    /// 校验调用方携带的会话代次仍与当前会话一致，阻止历史连接回调串扰新代次。
    pub(crate) fn ensure_generation(
        &self,
        session: &RemoteSession,
        expected: SessionGeneration,
    ) -> Result<(), AppError> {
        if !session.is_generation_current(expected) {
            return Err(AppError::Cancelled(format!(
                "会话代次已更新（期望 {}，当前 {}）",
                expected.0,
                session.generation().0
            )));
        }
        Ok(())
    }

    /// 仅在期望代次仍为当前代次时推进状态机阶段。
    fn transition_if_current(
        &self,
        expected: SessionGeneration,
        next: SessionPhase,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_generation(&guard.session, expected)?;
        guard.session.transition_to(next, Utc::now())?;
        Ok(())
    }

    /// 仅在期望代次仍活跃且未处于终态时记录失败原因并进入终态。
    fn mark_failed_if_current(&self, expected: SessionGeneration, reason: String) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.session.is_generation_current(expected) && !guard.session.phase().is_terminal() {
            let _ = guard.session.mark_failed(reason, Utc::now());
        }
    }

    /// 在调用方已持有状态锁的前提下投影只读快照，避免重复加锁。
    pub(super) fn snapshot_locked(&self, guard: &ViewerRuntimeState) -> ViewerSessionSnapshot {
        ViewerSessionSnapshot {
            session_id: guard.session.id(),
            generation: guard.session.generation(),
            phase: guard.session.phase(),
            target_endpoint: guard.session.target_endpoint().clone(),
            access_mode: guard.session.access_mode(),
            profile: guard.session.profile().clone(),
            negotiated: guard.negotiated.clone(),
            negotiation_revision: guard.negotiation_revision,
            local_supports_hevc: guard.local_supports_hevc,
            local_supports_yuv444: guard.local_supports_yuv444,
            local_supports_hdr10: guard.local_supports_hdr10,
            displays: guard.displays.clone(),
            active_display_id: guard.active_display_id,
            subscribed_displays: guard.subscribed_displays.iter().copied().collect(),
            force_relay: guard.force_relay,
            remote_os: guard.remote_os,
            remote_host_name: guard.remote_host_name.clone(),
            remote_capabilities: guard.remote_capabilities.clone(),
            remote_video_capabilities: guard
                .remote_capabilities_ext
                .as_ref()
                .and_then(PeerCapabilitiesExtInfo::host_video_capabilities),
            telemetry: guard.session.telemetry().clone(),
            last_error: guard.session.last_error().map(str::to_owned),
        }
    }
}
