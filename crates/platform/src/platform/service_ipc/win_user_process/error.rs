//! Windows 交互式用户进程启动的结构化错误分类与诊断映射。
//!
//! @author kongweiguang

use crate::error::InfraError;

/// 交互式用户进程启动失败的结构化分类，便于组合根区分锁屏、身份漂移与创建失败。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserLaunchErrorKind {
    /// 当前没有已登录交互用户或活跃控制台会话。
    NoInteractiveUser,
    /// 启动前复核发现活动控制台会话或用户身份已经切换。
    SessionChanged,
    /// 目标会话处于锁屏或安全桌面，拒绝在错误身份下启动用户应用。
    DesktopLocked,
    /// 会话锁屏态查询失败，无法确认可安全启动（绝不把未知当作已解锁）。
    SessionLockUnknown,
    /// 无法取得登录用户令牌或令牌不属于真实交互用户。
    UserTokenUnavailable,
    /// 目标令牌身份或会话与预期不一致。
    IdentityMismatch,
    /// 提升的拆分管理员令牌缺少同用户同会话的受限关联令牌。
    ElevationRequired,
    /// 无法确认令牌提升类型，绝不以不可验证的身份启动用户应用。
    ElevationUnknown,
    /// 用户环境块创建或校验失败（例如仍指向 `systemprofile`）。
    UserEnvironmentUnavailable,
    /// 启动目标路径非法或无法解析为可执行目标。
    InvalidLaunchTarget,
    /// `CreateProcessAsUserW` / `CreateProcessW` 创建进程失败。
    ProcessCreationFailed,
}

impl UserLaunchErrorKind {
    /// 返回稳定英文语义标签，供日志与跨平台测试比对。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoInteractiveUser => "NoInteractiveUser",
            Self::SessionChanged => "SessionChanged",
            Self::DesktopLocked => "DesktopLocked",
            Self::SessionLockUnknown => "SessionLockUnknown",
            Self::UserTokenUnavailable => "UserTokenUnavailable",
            Self::IdentityMismatch => "IdentityMismatch",
            Self::ElevationRequired => "ElevationRequired",
            Self::ElevationUnknown => "ElevationUnknown",
            Self::UserEnvironmentUnavailable => "UserEnvironmentUnavailable",
            Self::InvalidLaunchTarget => "InvalidLaunchTarget",
            Self::ProcessCreationFailed => "ProcessCreationFailed",
        }
    }
}

/// 结构化用户进程启动错误（含分类与可读诊断）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserLaunchError {
    kind: UserLaunchErrorKind,
    detail: String,
}

impl UserLaunchError {
    /// 构造带分类与上下文原因的用户启动错误。
    pub fn new(kind: UserLaunchErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// 返回错误分类。
    pub const fn kind(&self) -> UserLaunchErrorKind {
        self.kind
    }

    /// 返回错误诊断文本。
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for UserLaunchError {
    /// 输出「分类标签 + 原因」统一诊断文本。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}：{}", self.kind.as_str(), self.detail)
    }
}

impl std::error::Error for UserLaunchError {}

impl From<UserLaunchError> for InfraError {
    /// 将用户启动错误映射为基础设施语义错误，保留权限/参数/系统控制边界。
    fn from(error: UserLaunchError) -> Self {
        match error.kind {
            UserLaunchErrorKind::NoInteractiveUser
            | UserLaunchErrorKind::DesktopLocked
            | UserLaunchErrorKind::SessionLockUnknown
            | UserLaunchErrorKind::UserTokenUnavailable
            | UserLaunchErrorKind::IdentityMismatch
            | UserLaunchErrorKind::ElevationRequired
            | UserLaunchErrorKind::ElevationUnknown => InfraError::PermissionDenied {
                action: "launch_user_process",
                reason: error.detail,
            },
            UserLaunchErrorKind::SessionChanged | UserLaunchErrorKind::InvalidLaunchTarget => {
                InfraError::InvalidInput {
                    field: "launch_target",
                    reason: error.detail,
                }
            }
            UserLaunchErrorKind::UserEnvironmentUnavailable
            | UserLaunchErrorKind::ProcessCreationFailed => InfraError::SystemControl {
                action: "launch_user_process",
                reason: error.detail,
            },
        }
    }
}
