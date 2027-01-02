//! 安全策略领域模型：临时协助 PIN 轮换、受信任对端、准入决策与指数退避防爆破保护。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::{device::EndpointIdentity, error::DomainError, session::AccessMode};

/// 远程协助鉴权方式门控策略：唯一规范定义源，严格约束入站连接允许使用的交互式认证方式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AssistAuthMode {
    TempPinOnly,
    UnattendedOnly,
    #[default]
    Both,
}

/// 临时协助 PIN 的轮换策略。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PinRotationPolicy {
    Disabled,
    EveryMinutes(u32),
    PerSession,
}

/// 6 位数字临时协助 PIN，支持过期时间与一次性使用控制；通过外部熵源生成以保持领域纯度。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TemporaryPin {
    code: String,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    single_use: bool,
    consumed: bool,
}

impl TemporaryPin {
    /// 基于调用方注入的 8 字节密码学随机熵生成 6 位数字 PIN，避免领域层直接依赖操作系统随机数库。
    pub fn generate_from_entropy(
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<Self, DomainError> {
        if ttl_secs == 0 || ttl_secs > 86_400 {
            return Err(DomainError::invalid_argument(
                "ttl_secs",
                "临时 PIN 有效期必须在 1 秒到 24 小时之间",
            ));
        }
        let value = u64::from_le_bytes(entropy) % 1_000_000;
        let code = format!("{value:06}");
        let expires_at = now + Duration::seconds(ttl_secs as i64);
        Ok(Self {
            code,
            issued_at: now,
            expires_at,
            single_use,
            consumed: false,
        })
    }

    /// 返回 6 位临时 PIN 明文，供本机远程协助界面展示与复制。
    pub fn code(&self) -> &str {
        &self.code
    }

    /// 返回 PIN 签发时间。
    pub fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// 返回 PIN 过期时间。
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// 判断 PIN 在给定时刻是否仍未过期且未被消耗。
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        !self.consumed && now < self.expires_at
    }

    /// 使用恒定时间字节比较校验输入 PIN，避免早期返回泄露逐位匹配信息；单次模式通过后自动失效。
    pub fn verify_and_consume(
        &mut self,
        candidate: &str,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if !self.is_active(now) {
            return Err(DomainError::PinInvalidOrExpired);
        }
        let trimmed = candidate.trim();
        if !constant_time_eq(self.code.as_bytes(), trimmed.as_bytes()) {
            return Err(DomainError::PinInvalidOrExpired);
        }
        if self.single_use {
            self.consumed = true;
        }
        Ok(())
    }
}

/// 恒定时间字节切片比较，用于 PIN 和认证凭据比对，防止时序侧信道泄露。
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 同账号受控主机的动态信任展示标签。
pub const SAME_ACCOUNT_HOST_TRUST_LABEL: &str = "同账号信任设备";
/// 桌面端同账号移动主控的动态信任展示标签。
pub const SAME_ACCOUNT_MOBILE_TRUST_LABEL: &str = "同账号信任移动设备";
/// Host 侧同账号主控的动态信任展示标签。
pub const SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL: &str = "同账号信任主控端";

/// 判断展示标签是否属于可重算的动态同账号信任，供跨进程策略边界统一剥离。
pub fn is_dynamic_same_account_trust_label(label: &str) -> bool {
    matches!(
        label,
        SAME_ACCOUNT_HOST_TRUST_LABEL
            | SAME_ACCOUNT_MOBILE_TRUST_LABEL
            | SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL
    )
}

/// 受信任远端节点的长期授权记录，支持自动免确认接入、权限上限与撤销。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustRecord {
    pub peer_endpoint: EndpointIdentity,
    pub display_name: String,
    pub granted_mode: AccessMode,
    pub trusted_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked: bool,
}

impl TrustRecord {
    /// 判断信任记录在当前时刻是否有效（未撤销且未过期）。
    pub fn is_valid(&self, now: DateTime<Utc>) -> bool {
        if self.revoked {
            return false;
        }
        self.expires_at.is_none_or(|deadline| now < deadline)
    }
}

/// 单个对端的防爆破计数与锁定状态。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BruteForceRecord {
    pub consecutive_failures: u32,
    pub locked_until: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
}

/// 按对端 `EndpointIdentity` 维度隔离的防爆破指数退避守卫。
#[derive(Clone, Debug, Default)]
pub struct BruteForceGuard {
    records: BTreeMap<EndpointIdentity, BruteForceRecord>,
}

impl BruteForceGuard {
    /// 创建空的防爆破守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 在验证凭据前检查对端是否处于退避锁定期；若仍在锁定期则拒绝并给出剩余秒数。
    pub fn check_allowed(
        &self,
        peer: &EndpointIdentity,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        let Some(record) = self.records.get(peer) else {
            return Ok(());
        };
        if let Some(until) = record.locked_until
            && now < until
        {
            let retry_after_secs = (until - now).num_seconds().max(1) as u64;
            return Err(DomainError::AuthLockedOut { retry_after_secs });
        }
        Ok(())
    }

    /// 记录一次认证失败；超过阈值后按 3 倍指数退避锁定，上限由 `AccessPolicy` 封顶。
    pub fn record_failure(
        &mut self,
        peer: &EndpointIdentity,
        policy: &AccessPolicy,
        now: DateTime<Utc>,
    ) -> BruteForceRecord {
        let entry = self.records.entry(peer.clone()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_failure_at = Some(now);
        if entry.consecutive_failures >= policy.max_auth_failures_before_lockout {
            let exponent = entry
                .consecutive_failures
                .saturating_sub(policy.max_auth_failures_before_lockout)
                .min(8);
            let factor = 3u64.saturating_pow(exponent);
            let lockout_secs = policy
                .base_lockout_secs
                .saturating_mul(factor)
                .min(policy.max_lockout_secs);
            entry.locked_until = Some(now + Duration::seconds(lockout_secs as i64));
        }
        entry.clone()
    }

    /// 认证成功后立即清空该对端的失败计数与锁定状态。
    pub fn record_success(&mut self, peer: &EndpointIdentity) {
        self.records.remove(peer);
    }

    /// 查询对端当前的防爆破状态，供安全日志与单测断言。
    pub fn record_for(&self, peer: &EndpointIdentity) -> Option<&BruteForceRecord> {
        self.records.get(peer)
    }
}

/// 准入策略评估结果，明确区分放行模式与拒绝原因。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccessDecision {
    TrustedDirect {
        granted_mode: AccessMode,
    },
    RequireAuthentication {
        max_mode: AccessMode,
        require_user_confirm: bool,
    },
    Denied {
        reason: String,
    },
}

/// 被控端入站访问安全策略聚合。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccessPolicy {
    pub allow_incoming: bool,
    pub allow_unattended: bool,
    /// 是否允许同账号动态信任设备在发生会话冲突或显式请求时接管活跃交互会话（默认开启；陌生/本地手动信任设备始终禁止抢占）。
    #[serde(default = "default_allow_same_account_takeover")]
    pub allow_same_account_takeover: bool,
    pub require_confirmation_for_untrusted: bool,
    pub default_access_mode: AccessMode,
    pub pin_rotation: PinRotationPolicy,
    pub max_auth_failures_before_lockout: u32,
    pub base_lockout_secs: u64,
    pub max_lockout_secs: u64,
    pub trusted_peers: Vec<TrustRecord>,
}

const fn default_allow_same_account_takeover() -> bool {
    true
}

impl AccessPolicy {
    /// 校验安全策略参数合理性，避免误配置导致防爆破彻底失效或无限锁定。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.max_auth_failures_before_lockout == 0 {
            return Err(DomainError::invalid_argument(
                "max_auth_failures_before_lockout",
                "触发锁定的失败次数阈值至少为 1",
            ));
        }
        if self.base_lockout_secs == 0 || self.max_lockout_secs < self.base_lockout_secs {
            return Err(DomainError::invalid_argument(
                "lockout_secs",
                "退避锁定时间必须大于 0 且上限不低于基础值",
            ));
        }
        if let PinRotationPolicy::EveryMinutes(minutes) = self.pin_rotation
            && (minutes == 0 || minutes > 1_440)
        {
            return Err(DomainError::invalid_argument(
                "pin_rotation",
                "定时轮换周期必须在 1 到 1440 分钟之间",
            ));
        }
        Ok(())
    }

    /// 评估某对端节点的准入方式：已授权且未过期的信任设备（如同账号受信任设备）优先直接放行，
    /// 外部非信任节点再受 `allow_incoming`（允许他人远程协助）开关与鉴权策略门控。
    pub fn evaluate_peer(&self, peer: &EndpointIdentity, now: DateTime<Utc>) -> AccessDecision {
        if let Some(trust) = self
            .trusted_peers
            .iter()
            .find(|record| &record.peer_endpoint == peer && record.is_valid(now))
        {
            return AccessDecision::TrustedDirect {
                granted_mode: clamp_access_mode(trust.granted_mode, self.default_access_mode),
            };
        }
        if !self.allow_incoming {
            return AccessDecision::Denied {
                reason: "被控端已关闭他人远程协助".to_owned(),
            };
        }
        AccessDecision::RequireAuthentication {
            max_mode: self.default_access_mode,
            require_user_confirm: self.require_confirmation_for_untrusted && !self.allow_unattended,
        }
    }

    /// 判断指定对端在当前时刻是否属于**动态同账号受信任设备**。
    ///
    /// 安全边界：严格区分同账号动态信任（`is_dynamic_same_account_trust_label`）与本地手动信任的外部设备；
    /// 仅前者有资格在 `allow_same_account_takeover` 开启时发起跨设备会话接管。
    pub fn is_same_account_trusted_peer(
        &self,
        peer: &EndpointIdentity,
        now: DateTime<Utc>,
    ) -> bool {
        self.trusted_peers.iter().any(|record| {
            &record.peer_endpoint == peer
                && record.is_valid(now)
                && is_dynamic_same_account_trust_label(&record.display_name)
        })
    }

    /// 按请求模式与策略上限求交集：任何一方为 `ViewOnly` 时结果强制降级为 `ViewOnly`。
    pub fn resolve_granted_mode(
        &self,
        requested: AccessMode,
        max_allowed: AccessMode,
    ) -> AccessMode {
        clamp_access_mode(requested, max_allowed)
    }

    /// 新增或更新受信任对端记录，确保同一 `EndpointIdentity` 不重复堆积。
    pub fn upsert_trust(&mut self, record: TrustRecord) {
        if let Some(existing) = self
            .trusted_peers
            .iter_mut()
            .find(|item| item.peer_endpoint == record.peer_endpoint)
        {
            *existing = record;
        } else {
            self.trusted_peers.push(record);
        }
    }

    /// 撤销指定对端的长期信任状态，保留审计记录以便追溯。
    pub fn revoke_trust(&mut self, peer: &EndpointIdentity) -> bool {
        if let Some(existing) = self
            .trusted_peers
            .iter_mut()
            .find(|item| &item.peer_endpoint == peer)
        {
            existing.revoked = true;
            true
        } else {
            false
        }
    }
}

impl Default for AccessPolicy {
    fn default() -> Self {
        Self {
            allow_incoming: true,
            allow_unattended: false,
            allow_same_account_takeover: true,
            require_confirmation_for_untrusted: true,
            default_access_mode: AccessMode::FullControl,
            pin_rotation: PinRotationPolicy::EveryMinutes(30),
            max_auth_failures_before_lockout: 3,
            base_lockout_secs: 5,
            max_lockout_secs: 900,
            trusted_peers: Vec::new(),
        }
    }
}

/// 将两种访问权限取较严格者，确保 `ViewOnly` 限制不会被误提升为 `FullControl`。
fn clamp_access_mode(a: AccessMode, b: AccessMode) -> AccessMode {
    match (a, b) {
        (AccessMode::FullControl, AccessMode::FullControl) => AccessMode::FullControl,
        _ => AccessMode::ViewOnly,
    }
}
