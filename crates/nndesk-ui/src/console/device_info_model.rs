//! 只读设备信息页的纯数据归一化、文案映射、摘要格式化与瞬态 UI 状态。
//!
//! 拆离自 `device_info_view.rs`，确保视图层仅负责布局编排，纯逻辑可独立单测且零 UI 依赖。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use chrono::{DateTime, Local, Utc};
use nndesk_proto::{DeviceInfoItem, DeviceInfoKind, EndpointIdentity};

/// 只读设备信息页的固定说明文案，明确此页不承载远控与设备操作。
pub const DEVICE_INFO_READ_ONLY_NOTICE: &str = "此设备仅展示状态信息，不支持远程控制或设备操作";
/// 目标设备不在「更多」列表时的空态标题。
pub const DEVICE_INFO_EMPTY_TITLE: &str = "未找到该设备信息";
/// 行内复制成功图标/文案的短暂反馈时长（到期后仅当代次匹配才回落）。
pub const DEVICE_INFO_COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);
/// 直连地址默认折叠展示条数上限，避免多网卡设备撑高整页。
pub const DIRECT_ADDRS_COLLAPSED_LIMIT: usize = 4;

/// 直连地址的协议族分类，用于渲染轻量 `IPv4` / `IPv6` 识别标签。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectAddrFamily {
    Ipv4,
    Ipv6,
    Other,
}

/// 只读设备信息页的窗口内瞬态 UI 状态：记录最近一次复制反馈与直连地址展开态。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeviceInfoUiState {
    copied_target: Option<String>,
    copied_generation: u64,
    direct_addrs_expanded_for: Option<EndpointIdentity>,
}

impl DeviceInfoUiState {
    /// 标记指定目标刚完成复制并递增代次，用于防止旧定时器误清后续新复制的反馈态。
    pub fn mark_copied(&mut self, target: impl Into<String>) -> u64 {
        self.copied_generation = self.copied_generation.saturating_add(1);
        self.copied_target = Some(target.into());
        self.copied_generation
    }

    /// 仅当代次仍匹配时清除复制成功反馈，返回状态是否实际变化。
    pub fn clear_copied_if(&mut self, generation: u64) -> bool {
        if self.copied_generation == generation && self.copied_target.is_some() {
            self.copied_target = None;
            true
        } else {
            false
        }
    }

    /// 判断给定复制目标当前是否处于「已复制」反馈窗口内。
    pub fn is_copied(&self, target: &str) -> bool {
        self.copied_target.as_deref() == Some(target)
    }

    /// 判断指定设备的直连地址列表当前是否已展开显示全部条目。
    pub fn is_direct_addrs_expanded(&self, endpoint_id: &EndpointIdentity) -> bool {
        self.direct_addrs_expanded_for.as_ref() == Some(endpoint_id)
    }

    /// 切换指定设备直连地址列表的展开/收起状态。
    pub fn toggle_direct_addrs_expanded(&mut self, endpoint_id: &EndpointIdentity) {
        if self.is_direct_addrs_expanded(endpoint_id) {
            self.direct_addrs_expanded_for = None;
        } else {
            self.direct_addrs_expanded_for = Some(endpoint_id.clone());
        }
    }

    /// 切换页面或设备时清空瞬态复制反馈与展开状态，避免旧设备状态串页。
    pub fn reset(&mut self) {
        self.copied_target = None;
        self.direct_addrs_expanded_for = None;
    }
}

/// 将服务端平台原文归一化为固定展示键，未知值统一收敛为 `unknown`。
pub fn normalize_platform(platform: &str) -> &'static str {
    match platform.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" | "win32" => "windows",
        "macos" | "mac" | "osx" | "darwin" => "macos",
        "linux" => "linux",
        "android" => "android",
        "ios" | "iphone" | "ipad" => "ios",
        _ => "unknown",
    }
}

/// 返回平台系统的精确产品展示标签，未知值走当前语言文案。
pub fn platform_label(platform: &str) -> &'static str {
    match normalize_platform(platform) {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        "android" => "Android",
        "ios" => "iOS",
        _ => crate::i18n::t("console.device_info.platform_unknown"),
    }
}

/// 返回只读设备类型的本地化标签，覆盖全部 `DeviceInfoKind` 变体。
pub fn kind_label(kind: DeviceInfoKind) -> &'static str {
    match kind {
        DeviceInfoKind::LocalHost => crate::i18n::t("console.device_info.kind_local_host"),
        DeviceInfoKind::LocalController => {
            crate::i18n::t("console.device_info.kind_local_controller")
        }
        DeviceInfoKind::MobileController => {
            crate::i18n::t("console.device_info.kind_mobile_controller")
        }
        DeviceInfoKind::BrowserController => {
            crate::i18n::t("console.device_info.kind_browser_controller")
        }
        DeviceInfoKind::DesktopController => {
            crate::i18n::t("console.device_info.kind_desktop_controller")
        }
        DeviceInfoKind::UnknownController => crate::i18n::t("console.device_info.kind_controller"),
    }
}

/// 返回页头角色短标签：本机归属优先于客户端形态，其余按主控端类型区分。
pub fn role_label(item: &DeviceInfoItem) -> &'static str {
    if item.is_local
        || matches!(
            item.kind,
            DeviceInfoKind::LocalHost | DeviceInfoKind::LocalController
        )
    {
        return crate::i18n::t("console.device_info.role_local");
    }
    kind_label(item.kind)
}

/// 返回在线状态的本地化标签，明确区分在线、离线与状态未知三态。
pub fn status_label(online: Option<bool>) -> &'static str {
    match online {
        Some(true) => crate::i18n::t("console.device_info.status_online"),
        Some(false) => crate::i18n::t("console.device_info.status_offline"),
        None => crate::i18n::t("console.device_info.status_unknown"),
    }
}

/// 将 UTC 最近在线时间格式化为本地可读时间。
pub fn format_last_seen(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// 返回展示用设备名称：去除首尾空白，为空时回退短 `EndpointId` 避免空标题。
pub fn display_device_name(item: &DeviceInfoItem) -> String {
    let trimmed = item.name.trim();
    if trimmed.is_empty() {
        item.endpoint_id.short_label()
    } else {
        trimmed.to_string()
    }
}

/// 对直连地址执行去空白、剔除空串与保序去重，避免重复候选污染列表与复制结果。
pub fn normalized_direct_addrs(addrs: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in addrs {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 识别直连地址的 IP 协议族：优先走标准库 `SocketAddr` / `IpAddr` 解析，失败再按括号与冒号兜底。
pub fn classify_direct_addr_family(addr: &str) -> DirectAddrFamily {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return DirectAddrFamily::Other;
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return if sock.is_ipv4() {
            DirectAddrFamily::Ipv4
        } else {
            DirectAddrFamily::Ipv6
        };
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return if ip.is_ipv4() {
            DirectAddrFamily::Ipv4
        } else {
            DirectAddrFamily::Ipv6
        };
    }
    if trimmed.starts_with('[') || trimmed.matches(':').count() > 1 {
        return DirectAddrFamily::Ipv6;
    }
    if let Some((host, _)) = trimmed.split_once(':')
        && host.parse::<Ipv4Addr>().is_ok()
    {
        return DirectAddrFamily::Ipv4;
    }
    DirectAddrFamily::Other
}

/// 生成供一键「复制信息」按钮使用的多行只读摘要，仅包含非空字段并沿用当前界面语言标签。
pub fn format_device_info_summary(item: &DeviceInfoItem) -> String {
    let mut lines = vec![
        display_device_name(item),
        format!(
            "{}: {}",
            crate::i18n::t("console.device_info.field_platform"),
            platform_label(&item.platform)
        ),
        format!(
            "{}: {}",
            crate::i18n::t("console.device_info.field_type"),
            kind_label(item.kind)
        ),
        format!(
            "{}: {}",
            crate::i18n::t("console.device_info.field_status"),
            status_label(item.online)
        ),
    ];
    if let Some(ts) = item.last_seen_at {
        lines.push(format!(
            "{}: {}",
            crate::i18n::t("console.device_info.field_last_seen"),
            format_last_seen(ts)
        ));
    }
    if let Some(mode) = item
        .service_mode_summary
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        lines.push(format!(
            "{}: {mode}",
            crate::i18n::t("console.device_info.field_mode")
        ));
    }
    lines.push(format!("EndpointId: {}", item.endpoint_id.as_str()));
    if let Some(relay) = item
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        lines.push(format!(
            "{}: {relay}",
            crate::i18n::t("console.device_info.field_relay")
        ));
    }
    let addrs = normalized_direct_addrs(&item.direct_addrs);
    if !addrs.is_empty() {
        lines.push(format!(
            "{}: {}",
            crate::i18n::t("console.device_info.field_direct_addrs"),
            addrs.join(", ")
        ));
    }
    lines.join("\n")
}
