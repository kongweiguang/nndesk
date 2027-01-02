//! `resolve_local_self_network_info` 回归测试：确保独立/委派在线/委派离线模式
//! 不会混淆系统服务 `H` 与桌面主控进程 `V` 的中继和直连地址。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::PeerAddress;
use nndesk_desktop::account_sync::resolve_local_self_network_info;
use nndesk_domain::EndpointIdentity;

/// 构造测试用 `PeerAddress`，复用领域端点校验规则。
fn peer_addr(id: &str, relay_url: Option<&str>, direct_addrs: &[&str]) -> PeerAddress {
    PeerAddress {
        endpoint_id: EndpointIdentity::parse(id).expect("valid endpoint"),
        relay_url: relay_url.map(str::to_owned),
        direct_addrs: direct_addrs.iter().map(|s| (*s).to_owned()).collect(),
    }
}

/// 独立模式（`service_online = None`）应返回桌面端点自身的归一化 `relay_url` 与 `direct_addrs`。
#[test]
fn standalone_uses_normalized_local_endpoint_info() {
    let local = peer_addr(
        "viewer-node-0001",
        Some("  https://relay.local.example/  "),
        &[
            " 192.168.1.5:4433 ",
            "",
            "192.168.1.5:4433",
            "10.0.0.8:5555",
        ],
    );
    let service = peer_addr(
        "host-node-0001",
        Some("https://relay.service.example/"),
        &["172.16.0.9:4433"],
    );

    let (relay_url, direct_addrs) =
        resolve_local_self_network_info(None, Some(&service), Some(&local));

    assert_eq!(relay_url.as_deref(), Some("https://relay.local.example/"));
    assert_eq!(
        direct_addrs,
        vec!["192.168.1.5:4433".to_owned(), "10.0.0.8:5555".to_owned()]
    );
}

/// 委派在线模式（`service_online = Some(true)`）必须使用系统服务 `H` 的地址，绝不混入桌面 `V` 的地址。
#[test]
fn delegated_online_uses_service_host_not_viewer_address() {
    let service = peer_addr(
        "host-node-0001",
        Some("  https://relay.host.example/ "),
        &[
            " 10.10.0.1:4433 ",
            " ",
            "10.10.0.1:4433",
            "203.0.113.7:9000",
        ],
    );
    let viewer = peer_addr(
        "viewer-node-0001",
        Some("https://relay.viewer.example/"),
        &["192.168.99.99:1234"],
    );

    let (relay_url, direct_addrs) =
        resolve_local_self_network_info(Some(true), Some(&service), Some(&viewer));

    assert_eq!(relay_url.as_deref(), Some("https://relay.host.example/"));
    assert_eq!(
        direct_addrs,
        vec!["10.10.0.1:4433".to_owned(), "203.0.113.7:9000".to_owned()]
    );
}

/// 委派离线模式（`service_online = Some(false)`）必须清空陈旧地址，避免泄漏 `V` 的实时地址。
#[test]
fn delegated_offline_clears_stale_and_viewer_addresses() {
    let service = peer_addr(
        "host-node-0001",
        Some("https://relay.host.example/"),
        &["10.10.0.1:4433"],
    );
    let viewer = peer_addr(
        "viewer-node-0001",
        Some("https://relay.viewer.example/"),
        &["192.168.99.99:1234"],
    );

    let (relay_url, direct_addrs) =
        resolve_local_self_network_info(Some(false), Some(&service), Some(&viewer));

    assert_eq!(relay_url, None);
    assert!(direct_addrs.is_empty());
}

/// 空白 `relay_url` 与缺失地址输入均安全折叠为空值。
#[test]
fn blank_relay_and_missing_address_collapse_to_empty() {
    let blank = peer_addr("viewer-node-0001", Some("   \t  "), &["   ", ""]);
    assert_eq!(
        resolve_local_self_network_info(None, None, Some(&blank)),
        (None, Vec::new())
    );
    assert_eq!(
        resolve_local_self_network_info(Some(true), None, Some(&blank)),
        (None, Vec::new())
    );
    assert_eq!(
        resolve_local_self_network_info(None, None, None),
        (None, Vec::new())
    );
}
