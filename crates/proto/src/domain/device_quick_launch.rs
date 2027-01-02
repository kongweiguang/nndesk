//! 设备快速启动预设与单应用条目值对象。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    device::QuickAppLaunchMode,
    error::DomainError,
    stream::{AccessMode, StreamProfile},
};

/// 绑定特定画质档位、访问模式与目标显示器的快速启动预设。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuickLaunchPreset {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub profile: StreamProfile,
    pub preferred_display_id: Option<u16>,
    pub access_mode: AccessMode,
}

impl QuickLaunchPreset {
    /// 校验预设名称与内嵌串流配置均合法，防止把损坏预设写入设备簿。
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 48 {
            return Err(DomainError::invalid_argument(
                "preset.name",
                "预设名称长度必须在 1 到 48 个字符之间",
            ));
        }
        self.profile.validate()
    }
}

/// 绑定远端可执行程序路径的快速启动应用条目，供主控制台设备详情页一键进入桌面并拉起应用。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuickLaunchApp {
    pub id: Uuid,
    #[serde(default)]
    pub launch_mode: QuickAppLaunchMode,
    #[serde(default)]
    pub app_id: Option<String>,
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub icon_key: Option<String>,
}

impl QuickLaunchApp {
    /// 旧目录没有稳定标识，以路径补齐匹配；不能让两个空标识互相命中。
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.launch_mode == other.launch_mode
            && (self.id == other.id
                || self.app_id.is_some() && self.app_id == other.app_id
                || self
                    .executable_path
                    .trim()
                    .replace('/', "\\")
                    .to_lowercase()
                    == other
                        .executable_path
                        .trim()
                        .replace('/', "\\")
                        .to_lowercase())
    }

    /// 校验快速启动应用名称与可执行路径非空且长度受控，防止恶意超长参数污染设备簿。
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(DomainError::invalid_argument(
                "quick_app.name",
                "应用名称长度必须在 1 到 64 个字符之间",
            ));
        }
        let path = self.executable_path.trim();
        if path.is_empty() || path.chars().count() > 512 {
            return Err(DomainError::invalid_argument(
                "quick_app.executable_path",
                "应用路径长度必须在 1 到 512 个字符之间",
            ));
        }
        if self.args.len() > 32 {
            return Err(DomainError::invalid_argument(
                "quick_app.args",
                "启动参数数量不能超过 32 项",
            ));
        }
        Ok(())
    }
}
