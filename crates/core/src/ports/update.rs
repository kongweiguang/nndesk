//! 应用内签名自更新状态模型：隔离下载、验签与平台替换细节，仅向 UI 暴露可渲染的只读快照。
//!
//! 对接 `kong_updater::{UpdatePhase, UpdateStatusSnapshot}` 以保持跨应用统一语义契约。
//!
//! @author kongweiguang

pub use kong_updater::{
    UpdatePhase as KongUpdatePhase, UpdateStatusSnapshot as KongUpdateStatusSnapshot,
};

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
    pub can_self_install: bool,
    pub manual_update_reason: Option<String>,
    pub phase: UpdatePhase,
}

impl UpdateStatusSnapshot {
    /// 构造已配置签名更新信任根且支持应用内自动安装的初始空闲快照。
    pub fn configured_idle(current_version: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: true,
            unavailable_reason: None,
            can_self_install: true,
            manual_update_reason: None,
            phase: UpdatePhase::Idle,
        }
    }

    /// 构造已配置签名更新信任根、允许检查新版本但需手动升级的空闲快照（如 Linux `.deb` 或只读挂载卷）。
    pub fn configured_manual_only(
        current_version: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            configured: true,
            unavailable_reason: None,
            can_self_install: false,
            manual_update_reason: Some(reason.into()),
            phase: UpdatePhase::Idle,
        }
    }

    /// 构造未配置公钥或当前运行平台不支持应用内更新的只读快照。
    pub fn unavailable(current_version: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: false,
            unavailable_reason: Some(reason.into()),
            can_self_install: false,
            manual_update_reason: None,
            phase: UpdatePhase::Idle,
        }
    }

    /// 判断当前是否已配置更新信任根且存在可用新版本或已完成下载等待安装（用于红点/角标提示，口径与顶栏一致）。
    pub fn has_actionable_update(&self) -> bool {
        self.configured
            && matches!(
                self.phase,
                UpdatePhase::Available { .. } | UpdatePhase::ReadyToInstall { .. }
            )
    }

    /// 判断主控制台标题栏右侧是否应按需渲染「更新」快捷图标。
    ///
    /// 设计约束：仅在已配置更新信任根（`self.configured`）且处于待关注或进行中的阶段
    /// （`Available`、`Downloading`、`ReadyToInstall`、`Installing`、`Error`）时显示；
    /// 空闲、后台检查中、已是最新或未配置信任根的开发构建一律隐藏，确保日常使用零视觉噪点。
    pub fn has_titlebar_indicator(&self) -> bool {
        self.configured
            && matches!(
                self.phase,
                UpdatePhase::Available { .. }
                    | UpdatePhase::Downloading { .. }
                    | UpdatePhase::ReadyToInstall { .. }
                    | UpdatePhase::Installing { .. }
                    | UpdatePhase::Error { .. }
            )
    }

    /// 判断当前更新阶段是否处于可恢复错误态，供顶栏角标与浮层区分强调色与错误告警色。
    pub fn is_error(&self) -> bool {
        matches!(self.phase, UpdatePhase::Error { .. })
    }

    /// 生成标题栏「更新」快捷图标的语义化悬停提示文案；隐藏态返回 `None`。
    pub fn titlebar_tooltip(&self) -> Option<String> {
        if !self.has_titlebar_indicator() {
            return None;
        }
        match &self.phase {
            UpdatePhase::Available { version, .. } => {
                Some(format!("发现新版本 {}", normalize_version_tag(version)))
            }
            UpdatePhase::Downloading {
                version,
                received_bytes,
                total_bytes,
            } => {
                let tag = normalize_version_tag(version);
                if *total_bytes > 0 {
                    let ratio = (*received_bytes as f64 / *total_bytes as f64).clamp(0.0, 1.0);
                    let pct = (ratio * 100.0).round() as u32;
                    Some(format!("正在下载更新 {tag} ({pct}%)"))
                } else {
                    Some(format!("正在下载更新 {tag}"))
                }
            }
            UpdatePhase::ReadyToInstall { version, .. } => Some(format!(
                "更新 {} 已就绪，点击重启并安装",
                normalize_version_tag(version)
            )),
            UpdatePhase::Installing { version } => Some(format!(
                "正在安装更新 {} 并准备重启…",
                normalize_version_tag(version)
            )),
            UpdatePhase::Error { .. } => Some("应用更新异常，点击查看或重试".to_owned()),
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => None,
        }
    }

    /// 投影为共享的 `kong_updater::UpdateStatusSnapshot`，供跨应用更新界面控制器复用。
    pub fn to_kong_snapshot(&self) -> KongUpdateStatusSnapshot {
        let phase = match &self.phase {
            UpdatePhase::Idle => KongUpdatePhase::Idle,
            UpdatePhase::Checking => KongUpdatePhase::Checking,
            UpdatePhase::UpToDate { .. } => KongUpdatePhase::UpToDate,
            UpdatePhase::Available { .. } => KongUpdatePhase::Available,
            UpdatePhase::Downloading { .. } => KongUpdatePhase::Downloading,
            UpdatePhase::ReadyToInstall { .. } => KongUpdatePhase::ReadyToInstall,
            UpdatePhase::Installing { .. } => KongUpdatePhase::Applying,
            UpdatePhase::Error { .. } => KongUpdatePhase::Failed,
        };
        let mut builder = KongUpdateStatusSnapshot::builder(phase, &self.current_version);
        match &self.phase {
            UpdatePhase::Available {
                version,
                size_bytes,
                ..
            } => {
                builder = builder
                    .candidate_version(version)
                    .progress(0, (*size_bytes > 0).then_some(*size_bytes));
            }
            UpdatePhase::Downloading {
                version,
                received_bytes,
                total_bytes,
            } => {
                builder = builder
                    .candidate_version(version)
                    .progress(*received_bytes, (*total_bytes > 0).then_some(*total_bytes));
            }
            UpdatePhase::ReadyToInstall { version, .. } | UpdatePhase::Installing { version } => {
                builder = builder.candidate_version(version);
            }
            UpdatePhase::Error { message } => {
                builder = builder.message(message);
            }
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => {}
        }
        builder.build()
    }
}

/// 将版本号规范化为单 `v` 前缀标签，避免来源字符串已含 `v`/`V` 时出现重复前缀。
pub fn normalize_version_tag(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        "v0.0.0".to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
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
