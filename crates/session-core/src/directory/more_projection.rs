//! 设备只读详情列表的纯展示折叠规则。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use nndesk_proto::{CloudControllerEntry, DeviceInfoItem, DeviceInfoKind, EndpointIdentity};

/// 合并本机与云端主控端详情；「更多」仅展示本机以及移动端/网页端纯主控设备。
///
/// 设计原因：桌面端委派模式注册的 `controller`（含旧版本未携带 `host_endpoint_id`/`client_kind` 的
/// 历史记录）仅用于后台同账号免密信任白名单，展示到「更多」会导致同一台电脑同时出现在「我的设备」与
/// 「更多」中，因此展示层只保留移动端与网页端主控，且不影响调用方已收集的免密白名单。
pub fn build_more_device_info_items(
    mut local_self: DeviceInfoItem,
    self_endpoints: &[EndpointIdentity],
    cloud_host_endpoints: &[EndpointIdentity],
    cloud_controllers: &[CloudControllerEntry],
) -> Vec<DeviceInfoItem> {
    local_self.is_local = true;
    local_self.relay_url = normalize_relay_url(local_self.relay_url.as_deref());
    local_self.direct_addrs = normalize_direct_addrs(&local_self.direct_addrs);
    let mut known_hosts: BTreeSet<_> = cloud_host_endpoints.iter().cloned().collect();
    known_hosts.extend(self_endpoints.iter().cloned());
    let self_endpoints: BTreeSet<_> = self_endpoints.iter().cloned().collect();
    let mut seen_controllers = BTreeSet::new();
    let mut items = vec![local_self.clone()];

    for controller in cloud_controllers {
        let kind = controller_kind(controller);
        if self_endpoints.contains(&controller.endpoint_id)
            || controller.endpoint_id == local_self.endpoint_id
            || !is_displayable_remote_controller(kind)
            || controller
                .host_endpoint_id
                .as_ref()
                .is_some_and(|host| known_hosts.contains(host))
            || !seen_controllers.insert(controller.endpoint_id.clone())
        {
            continue;
        }
        items.push(DeviceInfoItem {
            endpoint_id: controller.endpoint_id.clone(),
            name: controller.name.clone(),
            kind,
            platform: controller.platform.clone(),
            online: Some(controller.online),
            last_seen_at: controller.last_seen_at,
            relay_url: normalize_relay_url(controller.relay_url.as_deref()),
            direct_addrs: normalize_direct_addrs(&controller.direct_addrs),
            is_local: false,
            service_mode_summary: None,
        });
    }

    items[1..].sort_by(|left, right| {
        right
            .online
            .cmp(&left.online)
            .then_with(|| kind_rank(left.kind).cmp(&kind_rank(right.kind)))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.endpoint_id.cmp(&right.endpoint_id))
    });
    items
}

/// 去除中继地址首尾空白并将空串折叠为 `None`，防止纯空白差异破坏展示层快照去重。
fn normalize_relay_url(relay_url: Option<&str>) -> Option<String> {
    relay_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

/// 清洗直连地址列表：裁剪首尾空白、剔除空项并保序去重，避免重复或空白候选导致展示抖动。
fn normalize_direct_addrs(addrs: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::with_capacity(addrs.len());
    for addr in addrs {
        let trimmed = addr.trim();
        if !trimmed.is_empty() && seen.insert(trimmed) {
            normalized.push(trimmed.to_owned());
        }
    }
    normalized
}

/// 仅允许纯主控形态（移动端、网页端）进入侧栏「更多」，阻断桌面伴生主控与未知脏数据泄漏。
const fn is_displayable_remote_controller(kind: DeviceInfoKind) -> bool {
    matches!(
        kind,
        DeviceInfoKind::MobileController | DeviceInfoKind::BrowserController
    )
}

/// 按客户端声明优先识别网页端与移动端，再按桌面平台兜底归类旧版无 `client_kind` 的桌面主控端。
fn controller_kind(controller: &CloudControllerEntry) -> DeviceInfoKind {
    let client_kind = controller
        .client_kind
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let platform = controller.platform.trim().to_ascii_lowercase();
    if client_kind == "web" || platform == "web" {
        DeviceInfoKind::BrowserController
    } else if client_kind == "mobile" || matches!(platform.as_str(), "android" | "ios") {
        DeviceInfoKind::MobileController
    } else if client_kind == "desktop"
        || matches!(
            platform.as_str(),
            "windows" | "win" | "win32" | "macos" | "mac" | "osx" | "darwin" | "linux"
        )
    {
        DeviceInfoKind::DesktopController
    } else {
        DeviceInfoKind::UnknownController
    }
}

/// 为非本机条目提供契约固定的类别排序，枚举声明顺序不参与 UI 顺序。
const fn kind_rank(kind: DeviceInfoKind) -> u8 {
    match kind {
        DeviceInfoKind::MobileController => 0,
        DeviceInfoKind::BrowserController => 1,
        DeviceInfoKind::DesktopController => 2,
        DeviceInfoKind::UnknownController => 3,
        DeviceInfoKind::LocalHost | DeviceInfoKind::LocalController => 4,
    }
}
