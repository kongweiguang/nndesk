//! 宿主安全操作命令凭证与全局撤销登记表。
//!
//! 设计原因：隐私屏与物理输入锁调用可能排队在阻塞线程池/GUI 线程/输入线程中，外层超时或断线
//! 后若仅丢弃 `JoinHandle`，迟到任务仍会产生真实系统副作用。本模块为每条安全命令分配 owner、
//! 单调代次、目标与截止状态，并记录活跃/已撤销 `(owner, generation)` 与资源归属；平台副作用与
//! 迟到补偿均须通过代次闸门，较新代次接管后绝不执行陈旧副作用或覆盖补偿。
//!
//! @author kongweiguang

mod credential;
mod ownership;
mod registry;
mod runner;

pub use credential::{
    SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandCredential,
    SecurityCommandTicket, SecurityCompensationCallback,
};
pub use ownership::{
    SecurityRegistryDiagnostics, clear_security_resource_ownership,
    security_registry_diagnostics_for_owner_prefix, security_resource_has_owner,
    security_resource_owned_by, security_resource_recovery_pending_for_owner,
};
pub use registry::{
    active_security_command_count, ensure_platform_security_effect_allowed,
    record_platform_security_effect_outcome, register_security_command,
    revoke_security_commands_for_owner,
};
pub use runner::{
    SecurityCommandOutcome, SecurityCompensationOutcome, compensate_privacy_mode_to_prior_mode,
    compensate_security_command_if_revoked, compensate_security_command_if_revoked_with_ticket,
    run_security_command, run_security_command_with_cancel,
};
