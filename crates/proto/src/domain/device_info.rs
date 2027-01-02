//! 账号范围与只读设备详情投影模型。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::{DeviceOs, EndpointIdentity, WakeOnLanConfig};

/// 服务器与用户共同限定账号设备归属，避免不同服务器或账号共享同步结果。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct AccountScope {
    pub server_url: String,
    pub user_id: String,
}

impl AccountScope {
    /// 规范化服务器地址并裁剪用户标识，使相同账号上下文稳定命中同一持久化范围。
    pub fn new(server_url: impl Into<String>, user_id: impl Into<String>) -> Self {
        Self {
            server_url: server_url
                .into()
                .trim()
                .trim_end_matches('/')
                .to_ascii_lowercase(),
            user_id: user_id.into().trim().to_owned(),
        }
    }
}

/// 设备簿条目的二态来源标记：仅区分显式本地保存与纯账号投影主机。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalDeviceProvenance {
    #[default]
    ExplicitLocal,
    AccountOnly,
}

impl LocalDeviceProvenance {
    /// 返回数据库中稳定使用的来源编码，避免 Rust 变体重命名影响存储兼容。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitLocal => "local",
            Self::AccountOnly => "account_only",
        }
    }

    /// 严格解析已知来源编码，未知值由存储层作为损坏数据报告。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "local" => Some(Self::ExplicitLocal),
            "account_only" => Some(Self::AccountOnly),
            _ => None,
        }
    }
}

/// “更多”页面只读设备条目的展示类别，不包含可连接或可修改的领域能力。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceInfoKind {
    LocalHost,
    LocalController,
    MobileController,
    DesktopController,
    BrowserController,
    UnknownController,
}

/// “更多”页面的只读设备信息投影，刻意不携带设备簿主键、画质或操作能力。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfoItem {
    pub endpoint_id: EndpointIdentity,
    pub name: String,
    pub kind: DeviceInfoKind,
    /// 保留服务端平台原文，例如 `windows`、`android` 或 `unknown`。
    pub platform: String,
    pub online: Option<bool>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub is_local: bool,
    pub service_mode_summary: Option<String>,
}

/// 一个账号范围内由服务器决定的受控主机状态快照。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccountHostSnapshot {
    pub endpoint_id: EndpointIdentity,
    pub name: String,
    pub os: DeviceOs,
    pub favorite: bool,
    pub wol: Option<WakeOnLanConfig>,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub online: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// 云端主控端条目，供应用层仅做展示折叠与排序。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CloudControllerEntry {
    pub endpoint_id: EndpointIdentity,
    pub name: String,
    pub platform: String,
    pub client_kind: Option<String>,
    pub host_endpoint_id: Option<EndpointIdentity>,
    pub online: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}
