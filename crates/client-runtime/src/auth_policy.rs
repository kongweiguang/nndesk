//! 主控端鉴权失败与自动重连熔断纯决策策略（B09 根因防线）。
//!
//! 设计原因与约束：
//! - 对端修改无人值守密码或撤销信任后，任何自动重连循环遇到 `AppError::AuthFailed` 必须立即熔断退出；
//! - 若本轮连接实际使用了 Vault 保存的密码，必须同时触发 `purge_vault_secret = true` 清除失效密文，
//!   防止下一次重连或点击继续用过期密码触发死循环爆破。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;

/// 已保存无人值守密码被拒绝并自动清除后的统一用户提示。
pub const AUTH_FAILED_CLEARED_PASSWORD_MSG: &str =
    "已保存的无人值守密码被拒绝并已自动清除，请重新输入密码连接";

/// 鉴权失败后给上层编排器的确定性动作指令。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthFailureAction {
    /// 非鉴权错误：允许上层按常规退避策略继续重试。
    ContinueRetry,
    /// 鉴权失败：必须立即终止当前重连循环，并在需要时清理已保存的 Vault 密文。
    BreakLoop(AuthFailureDecision),
}

/// 鉴权失败后的细粒度处理决策。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthFailureDecision {
    /// 是否必须清除 Vault 中失效的对端无人值守密码。
    pub purge_vault_secret: bool,
    /// 展示给用户的可读原因（不含凭据明文）。
    pub user_message: String,
}

/// 格式化系统服务托管交接期间发生鉴权失败的用户提示文案。
pub fn format_takeover_auth_failed_msg(err: &str, purged_vault: bool) -> String {
    if purged_vault {
        format!("被控端已切入高权限系统服务，{AUTH_FAILED_CLEARED_PASSWORD_MSG}")
    } else {
        format!("被控端已切入高权限系统服务，请重新验证后重连：{err}")
    }
}

/// 根据重连错误类型与是否使用了 Vault 保存密码，给出是否立即 `break` 与清除密文的唯一权威决策。
pub fn decide_auth_failure(
    err: &AppError,
    used_saved_password: bool,
    takeover_context: bool,
) -> AuthFailureAction {
    let AppError::AuthFailed(detail) = err else {
        return AuthFailureAction::ContinueRetry;
    };
    let user_message = if takeover_context {
        format_takeover_auth_failed_msg(detail, used_saved_password)
    } else if used_saved_password {
        AUTH_FAILED_CLEARED_PASSWORD_MSG.to_owned()
    } else {
        detail.clone()
    };
    AuthFailureAction::BreakLoop(AuthFailureDecision {
        purge_vault_secret: used_saved_password,
        user_message,
    })
}
