//! 应用内签名自更新状态模型：隔离下载、验签与平台替换细节，仅向 UI 暴露可渲染的只读快照。
//!
//! @author kongweiguang

/// 应用内更新状态机当前阶段；绝不泄露下载 URL、公钥或签名原文。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UpdatePhase {
    /// 尚未检查或已复位至空闲态。
    #[default]
    Idle,
    /// 正在从官方发布源拉取并校验 Ed25519 签名清单。
    Checking,
    /// 已完成检查且当前已是最新正式版本。
    UpToDate { checked_at: String },
    /// 发现更高 SemVer 版本且平台产物元数据校验通过，等待用户确认下载。
    Available {
        version: String,
        release_tag: String,
        notes: String,
        published_at: String,
        size_bytes: u64,
    },
    /// 正在流式下载目标平台归档包并实时统计字节进度。
    Downloading {
        version: String,
        received_bytes: u64,
        total_bytes: u64,
    },
    /// 归档包已通过 SHA-256 与目录安全校验并完成解压暂存，等待用户点击“重启并安装”。
    ReadyToInstall {
        version: String,
        release_tag: String,
        notes: String,
    },
    /// 已拉起外部替换进程或完成二进制原子替换，正在优雅退出当前实例并重启新版。
    Installing { version: String },
    /// 检查、下载、验签或安装阶段发生可恢复错误。
    Error { message: String },
}

/// 供主控制台与设置页展示的应用更新只读快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateStatusSnapshot {
    pub current_version: String,
    pub configured: bool,
    pub unavailable_reason: Option<String>,
    pub phase: UpdatePhase,
}

impl UpdateStatusSnapshot {
    /// 构造已配置签名更新信任根的初始空闲快照。
    pub fn configured_idle(current_version: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: true,
            unavailable_reason: None,
            phase: UpdatePhase::Idle,
        }
    }

    /// 构造未配置公钥或当前安装形态不支持应用内更新的只读快照。
    pub fn unavailable(current_version: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: false,
            unavailable_reason: Some(reason.into()),
            phase: UpdatePhase::Idle,
        }
    }

    /// 判断当前是否已有可用新版本或已完成下载等待安装（用于侧栏红点/角标提示）。
    pub fn has_actionable_update(&self) -> bool {
        matches!(
            self.phase,
            UpdatePhase::Available { .. } | UpdatePhase::ReadyToInstall { .. }
        )
    }
}

impl Default for UpdateStatusSnapshot {
    /// 默认以当前 crate 版本返回未接入更新服务快照，避免测试桩伪造可用态。
    fn default() -> Self {
        Self::unavailable(
            env!("CARGO_PKG_VERSION"),
            "当前构建未配置更新信任根，请前往 GitHub Releases 获取新版本",
        )
    }
}
