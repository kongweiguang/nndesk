//! 领域层强类型错误定义，提供稳定错误码与可读中文提示，避免裸字符串穿透到上层。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 领域层错误分类码，供应用层映射策略、UI 展示提示与日志检索使用。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DomainErrorCode {
    InvalidArgument,
    InvalidStateTransition,
    StaleGeneration,
    PolicyDenied,
    AuthLockedOut,
    PinInvalidOrExpired,
    IntegrityMismatch,
    RuleConflict,
}

/// NNDesk 领域不变量与状态机错误类型。
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum DomainError {
    /// 输入值违背领域格式或范围约束。
    #[error("{field} 无效：{reason}")]
    InvalidArgument { field: &'static str, reason: String },

    /// 状态机拒绝了不在合法转移表中的状态跳转。
    #[error("非法状态转移：无法从 {from} 转移到 {to}")]
    InvalidStateTransition { from: String, to: String },

    /// 异步回执或指标携带了过期会话代次，为防旧会话结果污染新会话而被拒绝。
    #[error("忽略过期会话代次：当前为 {current}，收到 {received}")]
    StaleGeneration { current: u64, received: u64 },

    /// 安全访问策略明确拒绝该操作或对端接入。
    #[error("访问策略拒绝：{reason}")]
    PolicyDenied { reason: String },

    /// 连续认证失败触发防爆破退避锁定，在截止时间前拒绝重试。
    #[error("认证尝试过多，已锁定 {retry_after_secs} 秒")]
    AuthLockedOut { retry_after_secs: u64 },

    /// 临时协助 PIN 不匹配、已过期或已单次消费。
    #[error("临时协助 PIN 无效或已过期")]
    PinInvalidOrExpired,

    /// 文件传输校验摘要与预期不一致，拒绝提交损坏文件。
    #[error("文件完整性校验失败：{reason}")]
    IntegrityMismatch { reason: String },

    /// 端口映射或预设配置与已有条目冲突。
    #[error("规则冲突：{reason}")]
    RuleConflict { reason: String },
}

impl DomainError {
    /// 返回稳定的领域错误码，便于应用层与界面层做无脆弱字符串匹配的分支处理。
    pub fn code(&self) -> DomainErrorCode {
        match self {
            Self::InvalidArgument { .. } => DomainErrorCode::InvalidArgument,
            Self::InvalidStateTransition { .. } => DomainErrorCode::InvalidStateTransition,
            Self::StaleGeneration { .. } => DomainErrorCode::StaleGeneration,
            Self::PolicyDenied { .. } => DomainErrorCode::PolicyDenied,
            Self::AuthLockedOut { .. } => DomainErrorCode::AuthLockedOut,
            Self::PinInvalidOrExpired => DomainErrorCode::PinInvalidOrExpired,
            Self::IntegrityMismatch { .. } => DomainErrorCode::IntegrityMismatch,
            Self::RuleConflict { .. } => DomainErrorCode::RuleConflict,
        }
    }

    /// 构造带字段名的参数校验错误，统一领域校验失败的表达方式。
    pub fn invalid_argument(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidArgument {
            field,
            reason: reason.into(),
        }
    }
}
