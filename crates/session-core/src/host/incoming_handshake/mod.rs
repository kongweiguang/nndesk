//! 被控端入站 P2P 握手流水线：防爆破预检、协议版本 v3 强门禁、挑战响应认证与首轮流协商。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::{DateTime, Utc};
use nndesk_proto::{AccessDecision, AccessMode, SessionId};
use nndesk_proto::{
    ControlMessage, MAX_TAKEOVER_NAME_BYTES, PROTOCOL_VERSION, truncate_utf8_bytes,
};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        auth::{generate_challenge_nonce, negotiate_stream_parameters},
        display_slots::SessionVirtualDisplaySlots,
        host_orchestrator::{ActiveHostSession, HostSessionOrchestrator, HostSessionRecord},
    },
    ports::{
        storage::clean_peer_display_name_for_os,
        transport::{ConnectionPurpose, PeerTransport},
    },
    viewer::handshake::{recv_control_with_deadline, send_control_with_deadline},
};

impl HostSessionOrchestrator {
    /// 在准入锁内校验重连代次，协商写完才交接槽位；单应用和免视频工具都不能触发屏幕清理或订阅。
    ///
    /// 设计原因：在发送 `AuthChallenge` 前完成空验证方式预检并直接下发可读中文拒绝原因，避免向主控端
    /// 发出空 `methods` 列表；预检与提交阶段分别通过 `resolve_now` 获取基准时间与最新判定时间，并在
    /// `verify_and_extract_bootstrap` 持锁复算实时策略、挑战白名单与方法白名单，防止握手窗口期内
    /// 开关变更、凭据过期或权限撤销造成绕过或误记防爆破失败。
    pub async fn handle_incoming_peer(
        &self,
        transport: Box<dyn PeerTransport>,
        now: DateTime<Utc>,
        deadline: ShutdownDeadline,
    ) -> Result<HostSessionRecord, AppError> {
        let transport: Arc<dyn PeerTransport> = Arc::from(transport);
        let peer_id = transport.remote_endpoint_id();

        let peer_lock = self.peer_handshake_mutex(&peer_id);
        let lock_budget = deadline.remaining();
        if lock_budget.is_zero() {
            let _ = transport
                .close("handshake deadline expired", deadline.as_instant())
                .await;
            return Err(AppError::Timeout("入站握手前已到达截止时间".to_owned()));
        }
        let _peer_handshake_guard = match tokio::time::timeout(lock_budget, peer_lock.lock()).await
        {
            Ok(guard) => guard,
            Err(_) => {
                let _ = transport
                    .close("handshake lock timeout", deadline.as_instant())
                    .await;
                return Err(AppError::Timeout("等待同对端并发握手互斥锁超时".to_owned()));
            }
        };

        let check_now = self.resolve_now(now);
        let precheck = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match guard.brute_force.check_allowed(&peer_id, check_now) {
                Ok(()) => {
                    let decision = guard.policy.evaluate_peer(&peer_id, check_now);
                    let methods = build_allowed_methods(&decision, &guard, check_now);
                    let empty_methods_reason =
                        empty_auth_methods_reason(&decision, &methods, &guard);
                    Ok((decision, methods, empty_methods_reason))
                }
                Err(lockout_err) => Err(lockout_err),
            }
        };

        let (decision, methods, empty_methods_reason) = match precheck {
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

        if let Some(reason) = empty_methods_reason {
            reject_and_close(
                &transport,
                reason.clone(),
                "no auth methods available",
                deadline,
            )
            .await;
            return Err(AppError::AuthFailed(reason));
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

        let verify_now = self.resolve_now(now);
        let bootstrap = self.verify_and_extract_bootstrap(VerifyBootstrapInput {
            peer_id: &peer_id,
            offered_methods: &methods,
            nonce: &nonce,
            proof: &proof,
            requested_mode: hello.requested_mode,
            now: verify_now,
        });

        let (granted_mode, is_same_account_trusted) = match bootstrap {
            AuthBootstrapOutcome::Verified {
                granted_mode,
                is_same_account_trusted,
            } => (granted_mode, is_same_account_trusted),
            AuthBootstrapOutcome::Denied { reason } => {
                reject_and_close(&transport, reason.clone(), "access denied", deadline).await;
                return Err(AppError::PermissionDenied(reason));
            }
            AuthBootstrapOutcome::Rejected { reason } => {
                reject_and_close(&transport, reason.clone(), "auth failed", deadline).await;
                return Err(AppError::AuthFailed(reason));
            }
        };
        let purpose = transport.connection_purpose();
        let standalone = purpose == ConnectionPurpose::StandaloneApp;
        let desktop_video = !standalone && !hello.capabilities.supported_codecs.is_empty();
        let interactive = standalone || desktop_video;
        if standalone && (granted_mode != AccessMode::FullControl || !(self.interactive_desktop)())
        {
            let reason = "独立应用需要完全控制权限和已解锁的交互桌面".to_owned();
            reject_and_close(&transport, reason.clone(), "app unavailable", deadline).await;
            return Err(AppError::PermissionDenied(reason));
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

        let mut claim = None;
        let mut initial_peer_capabilities_ext = None;
        let mut takeover_intent = super::slot_ownership::TakeoverIntent::None;
        let requested_profile = loop {
            match recv_control_with_deadline(&transport, deadline).await? {
                ControlMessage::SessionReconnectClaim {
                    logical_session_id,
                    session_generation,
                } if interactive
                    && claim.is_none()
                    && !logical_session_id.is_nil()
                    && session_generation > 0 =>
                {
                    claim = Some((logical_session_id, session_generation));
                }
                ControlMessage::PeerCapabilitiesExt {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                } if initial_peer_capabilities_ext.is_none() => {
                    if !standalone {
                        transport.configure_p2p_upgrade(feature_bits);
                    }
                    initial_peer_capabilities_ext = Some(crate::PeerCapabilitiesExtInfo {
                        feature_bits,
                        hw_encode,
                        capture_backend,
                    });
                }
                ControlMessage::SessionTakeoverRequest {
                    force_replace_desktop,
                } if interactive && !takeover_intent.is_requested() => {
                    takeover_intent = if force_replace_desktop {
                        super::slot_ownership::TakeoverIntent::ForceReplaceDesktop
                    } else {
                        super::slot_ownership::TakeoverIntent::CheckOnly
                    };
                }
                ControlMessage::UpdateProfile(profile) => {
                    profile.validate()?;
                    break profile;
                }
                _ => {
                    let reason = "无效或重复的重连声明或协商消息".to_owned();
                    reject_and_close(&transport, reason.clone(), "invalid negotiation", deadline)
                        .await;
                    return Err(AppError::AuthFailed(reason));
                }
            }
        };

        let admission = if interactive {
            Some(
                tokio::time::timeout(deadline.remaining(), self.admission.lock())
                    .await
                    .map_err(|_| AppError::Timeout("等待交互桌面准入超时".into()))?,
            )
        } else {
            None
        };
        if standalone && !(self.interactive_desktop)() {
            let reason = "交互桌面已锁定或断开".to_owned();
            reject_and_close(&transport, reason.clone(), "desktop locked", deadline).await;
            return Err(AppError::PermissionDenied(reason));
        }
        let replaced = if interactive {
            match self.check_slot_owner_with_takeover(
                &peer_id,
                purpose,
                claim,
                is_same_account_trusted,
                takeover_intent,
                self.resolve_now(now),
            ) {
                Ok(owners) => owners,
                Err(conflict) => {
                    // 先发结构化 SessionTakeoverConflict（旧端容错解码自动跳过未知变体 77），
                    // 再紧跟传统 AuthResult { accepted: false } 兜底，确保新旧主控端 100% 互通。
                    let _ = send_control_with_deadline(
                        &transport,
                        &ControlMessage::SessionTakeoverConflict(
                            nndesk_proto::SessionTakeoverConflict {
                                holder_name: truncate_utf8_bytes(
                                    &conflict.holder_name,
                                    MAX_TAKEOVER_NAME_BYTES,
                                ),
                                takeover_allowed: conflict.takeover_allowed,
                                reason: conflict.reason.clone(),
                            },
                        ),
                        deadline,
                    )
                    .await;
                    reject_and_close(
                        &transport,
                        conflict.reason.clone(),
                        "session conflict",
                        deadline,
                    )
                    .await;
                    return Err(conflict.into_app_error());
                }
            }
        } else {
            Vec::new()
        };
        if desktop_video {
            self.cleanup_retained_virtual_displays_if_disabled();
        }
        let (
            displays,
            host_caps,
            host_os,
            host_name,
            platform_capabilities,
            max_replaced_gen_for_claim,
        ) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let displays = if standalone {
                Vec::new()
            } else {
                guard.displays_for_admission(&replaced, &peer_id)
            };
            let max_replaced_gen_for_claim = claim.and_then(|(claimed_id, _)| {
                replaced
                    .iter()
                    .filter_map(|id| guard.sessions.get(id))
                    .filter(|entry| {
                        entry.record.peer_endpoint == peer_id
                            && entry.record.logical_session_id == claimed_id
                    })
                    .map(|entry| entry.record.session_generation)
                    .max()
            });
            (
                displays,
                guard.config.capabilities.clone(),
                guard.config.host_os,
                guard.config.host_name.clone(),
                guard.platform_capabilities.clone(),
                max_replaced_gen_for_claim,
            )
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
        if !standalone {
            send_control_with_deadline(
                &transport,
                &ControlMessage::DisplayTopology(displays),
                deadline,
            )
            .await?;
        }
        send_control_with_deadline(
            &transport,
            &ControlMessage::NegotiateStream(negotiated.clone()),
            deadline,
        )
        .await?;

        let display_slots = if desktop_video {
            SessionVirtualDisplaySlots::with_primary_subscription(
                negotiated.display_id,
                requested_profile.clone(),
            )
        } else {
            SessionVirtualDisplaySlots::default()
        };
        let session_id = SessionId::new();
        let (logical_session_id, session_generation) = match claim {
            Some((claimed_id, claimed_gen)) => {
                let next_gen = max_replaced_gen_for_claim
                    .map_or(claimed_gen, |prev| claimed_gen.max(prev.saturating_add(1)));
                (claimed_id, next_gen)
            }
            None => (session_id.0, 1),
        };
        let client_name = clean_peer_display_name_for_os(&hello.client_name, hello.os);
        let record = HostSessionRecord {
            session_id,
            logical_session_id,
            session_generation,
            connection_purpose: purpose,
            peer_endpoint: peer_id,
            client_name,
            client_os: hello.os,
            auth_method: proof.method,
            is_same_account_trusted,
            granted_mode,
            active_display_id: negotiated.display_id,
            negotiated,
            peer_capabilities: hello.capabilities,
            initial_profile: requested_profile.clone(),
            current_profile: requested_profile.clone(),
            last_committed_profile: requested_profile.clone(),
            last_committed_effective_fallback: None,
            subscribed_displays: display_slots.subscribed_displays().clone(),
            force_relay: false,
            selected_audio_output_device: None,
            selected_audio_input_device: None,
            accepted_at: now,
        };

        let incoming = ActiveHostSession {
            record,
            transport: Arc::clone(&transport),
            display_slots,
            prefer_hardware_codec: true,
            peer_capabilities_ext: initial_peer_capabilities_ext,
            effective_fallback: None,
            media_revision: 0,
            rollback_snapshot: None,
            explicit_display_selection_revision: 0,
            pending_explicit_display_selection_revision: None,
        };
        let (record, evicted) = match self.commit_admission(&replaced, incoming) {
            Ok(committed) => committed,
            Err(err) => {
                let _ = transport
                    .close("display recovery failed", deadline.as_instant())
                    .await;
                return Err(err);
            }
        };
        drop(admission);
        if !evicted.is_empty() {
            Self::retire_evicted_sessions(
                evicted,
                &record.peer_endpoint,
                &record.client_name,
                deadline,
            )
            .await;
        }
        Ok(record)
    }
}

mod bootstrap;
pub(crate) use bootstrap::pin_params_for_policy;
use bootstrap::{
    AuthBootstrapOutcome, VerifyBootstrapInput, build_allowed_methods, empty_auth_methods_reason,
    reject_and_close,
};
