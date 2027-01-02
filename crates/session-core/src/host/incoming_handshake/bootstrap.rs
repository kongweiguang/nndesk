//! 入站握手凭据核验、挑战方式筛选与拒绝回包辅助。
//!
//! @author kongweiguang

use std::sync::Arc;

use chrono::{DateTime, Utc};
use nndesk_proto::{
    AccessDecision, AccessMode, AuthMethod, ControlMessage, EndpointIdentity, PinRotationPolicy,
};

use crate::{
    executor::ShutdownDeadline,
    host::{
        auth::HostAuthVerifier,
        host_orchestrator::{AssistAuthMode, HostInternalState, HostSessionOrchestrator},
    },
    ports::transport::PeerTransport,
    viewer::handshake::send_control_with_deadline,
};

impl HostSessionOrchestrator {
    /// 持锁执行最终凭据核验与权限裁定，并防范握手窗口期内策略或鉴权模式热切换导致的越权。
    ///
    /// 设计原因：预检与收到 `AuthResponse` 之间未持有 `self.state` 锁，期间宿主机可能关闭入站协助、
    /// 撤销信任、切换 `assist_auth_mode` 或使临时 PIN 过期；因此在核验前基于 `input.now` 重算
    /// `live_decision` 与 `live_methods`，同时校验所选方式必须先存在于原挑战 `offered_methods`。
    /// 取舍：若 `!method_in_challenge` 则视为非法提交并计入防爆破失败；若 `method_in_challenge` 但
    /// `!method_still_allowed` 或 `live_decision` 已转为 `Denied`，则按窗口期策略/凭据撤销拒绝且
    /// 不计入防爆破失败，避免正常用户在宿主切换开关或 PIN 刚好过期时被误锁定。
    pub(super) fn verify_and_extract_bootstrap(
        &self,
        input: VerifyBootstrapInput<'_>,
    ) -> AuthBootstrapOutcome {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let live_decision = guard.policy.evaluate_peer(input.peer_id, input.now);
        if let AccessDecision::Denied { reason } = live_decision {
            return AuthBootstrapOutcome::Denied { reason };
        }
        let live_methods = build_allowed_methods(&live_decision, &guard, input.now);
        let method_in_challenge = input.offered_methods.contains(&input.proof.method);
        let method_still_allowed = live_methods.contains(&input.proof.method);
        if !method_in_challenge {
            let policy_snapshot = guard.policy.clone();
            guard
                .brute_force
                .record_failure(input.peer_id, &policy_snapshot, input.now);
            return AuthBootstrapOutcome::Rejected {
                reason: "被控端未启用所选鉴权方式".to_owned(),
            };
        }
        if !method_still_allowed {
            let reason = empty_auth_methods_reason(&live_decision, &live_methods, &guard)
                .unwrap_or_else(|| "所选鉴权方式已被被控端关闭或当前不可用".to_owned());
            return AuthBootstrapOutcome::Rejected { reason };
        }

        let verifier: &dyn HostAuthVerifier = self.verifier.as_ref();
        let unattended_secret = guard.unattended_secret.as_deref().filter(|s| !s.is_empty());
        let ok = verifier.verify_proof(
            input.peer_id,
            input.nonce,
            input.proof,
            guard.temporary_pin.as_ref(),
            unattended_secret,
            input.now,
        );
        if !ok {
            let policy_snapshot = guard.policy.clone();
            guard
                .brute_force
                .record_failure(input.peer_id, &policy_snapshot, input.now);
            AuthBootstrapOutcome::Rejected {
                reason: "凭据错误或临时 PIN 已过期".to_owned(),
            }
        } else {
            guard.brute_force.record_success(input.peer_id);
            if input.proof.method == AuthMethod::TemporaryPin
                && let Some(pin) = guard.temporary_pin.as_mut()
            {
                let code = pin.code().to_owned();
                let _ = pin.verify_and_consume(&code, input.now);
            }
            let max_mode = match live_decision {
                AccessDecision::TrustedDirect { granted_mode } => granted_mode,
                AccessDecision::RequireAuthentication { max_mode, .. } => max_mode,
                AccessDecision::Denied { .. } => AccessMode::ViewOnly,
            };
            let granted = guard
                .policy
                .resolve_granted_mode(input.requested_mode, max_mode);
            let is_same_account_trusted = input.proof.method == AuthMethod::TrustedPeerKey
                && guard
                    .policy
                    .is_same_account_trusted_peer(input.peer_id, input.now);
            AuthBootstrapOutcome::Verified {
                granted_mode: granted,
                is_same_account_trusted,
            }
        }
    }
}

pub(super) struct VerifyBootstrapInput<'a> {
    pub(super) peer_id: &'a EndpointIdentity,
    pub(super) offered_methods: &'a [AuthMethod],
    pub(super) nonce: &'a [u8; 32],
    pub(super) proof: &'a nndesk_proto::AuthProof,
    pub(super) requested_mode: AccessMode,
    pub(super) now: DateTime<Utc>,
}

pub(super) enum AuthBootstrapOutcome {
    Verified {
        granted_mode: AccessMode,
        is_same_account_trusted: bool,
    },
    Denied {
        reason: String,
    },
    Rejected {
        reason: String,
    },
}

/// 在截止时间内尽力向客户端下发可读中文拒绝原因并优雅关闭传输。
pub(super) async fn reject_and_close(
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

/// 根据准入决策、`AssistAuthMode` 门控与当前仍有效的凭据组装允许的鉴权方式列表。
///
/// 设计原因：当外部远程协助关闭（`!state.policy.allow_incoming`）且对端属于受信任设备时，仅开放
/// `TrustedPeerKey`，防止混入临时 PIN 或无人值守密码旁路；无人值守方式则直接以 `assist_auth_mode`
/// 与非空 `unattended_secret` 作为唯一门控依据，消除对冗余布尔位的依赖。
pub(super) fn build_allowed_methods(
    decision: &AccessDecision,
    state: &HostInternalState,
    now: DateTime<Utc>,
) -> Vec<AuthMethod> {
    if matches!(decision, AccessDecision::Denied { .. }) {
        return Vec::new();
    }
    let mut methods = Vec::new();
    if matches!(decision, AccessDecision::TrustedDirect { .. }) {
        methods.push(AuthMethod::TrustedPeerKey);
        if !state.policy.allow_incoming {
            return methods;
        }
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
    if unattended_allowed
        && state
            .unattended_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    {
        methods.push(AuthMethod::UnattendedPassword);
    }
    methods
}

/// 在要求外部鉴权但可用验证方式列表为空时生成明确的中文拒绝原因，避免发送空 `AuthChallenge`。
///
/// 设计原因：区分“仅无人值守密码接入但尚未设置密码”与“当前无可用的外部验证方式”，便于主控端
/// 直接向用户展示可操作提示，而不是在收到空方法列表后才报泛化错误。
/// 约束：仅当 `decision` 为 `RequireAuthentication` 且 `methods` 为空时返回 `Some(reason)`。
pub(super) fn empty_auth_methods_reason(
    decision: &AccessDecision,
    methods: &[AuthMethod],
    state: &HostInternalState,
) -> Option<String> {
    if !matches!(decision, AccessDecision::RequireAuthentication { .. }) || !methods.is_empty() {
        return None;
    }
    let reason = if state.assist_auth_mode == AssistAuthMode::UnattendedOnly
        && state
            .unattended_secret
            .as_ref()
            .is_none_or(|s| s.is_empty())
    {
        "被控端已设为仅无人值守密码接入，但尚未设置无人值守密码"
    } else {
        "被控端当前无可用的外部验证方式"
    };
    Some(reason.to_owned())
}

/// 将领域 `PinRotationPolicy` 映射为 `(ttl_secs, single_use)` 参数对。
pub(crate) fn pin_params_for_policy(policy: PinRotationPolicy) -> (u64, bool) {
    match policy {
        PinRotationPolicy::EveryMinutes(minutes) => (
            u64::from(minutes).saturating_mul(60).clamp(60, 86_400),
            false,
        ),
        PinRotationPolicy::PerSession => (1_800, true),
        PinRotationPolicy::Disabled => (86_400, false),
    }
}
