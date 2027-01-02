//! 「使用安全中转连接」寻址决策回归测试：
//! 锁死目标无 `relay_url` 时回退本机活跃 Home Relay（不再静默跳过），
//! 两者皆无时返回不可用，以及确定中继后清空直连地址阻止打洞切回直连。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::PeerAddress;
use nndesk_desktop::viewer_force_relay::{
    ForceRelayResolution, apply_force_relay_to_target, resolve_force_relay,
};
use nndesk_domain::EndpointIdentity;

/// 已走中继但未约束拨号仍能原生升级，必须重建，已约束的拨号则无需重复建链。
#[test]
fn rebind_checks_actual_dial_policy() {
    use nndesk_desktop::viewer_force_relay::force_relay_requires_rebind;
    use nndesk_domain::TransportPathKind::{DirectWan, Relay};
    assert!(force_relay_requires_rebind(true, false, Relay));
    assert!(!force_relay_requires_rebind(true, true, Relay));
    assert!(force_relay_requires_rebind(false, true, Relay));
    assert!(!force_relay_requires_rebind(false, false, DirectWan));
}

/// 未连接时由真实编排器拒绝下发，确保调用方与窗口分别收到对应的错误。
#[tokio::test]
async fn failed_toggle_rolls_back_and_reports_once() {
    use nndesk_application::{
        AuthMethod, CodecCapabilities, FileTransferService, ViewerConnectRequest,
    };
    use nndesk_desktop::viewer_session::{LiveViewerSession, ViewerSessionInit};
    use nndesk_domain::{AccessMode, DeviceOs, StreamProfile};
    use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
    use std::sync::Arc;
    let temp = tempfile::tempdir().unwrap();
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "viewer".into(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .unwrap(),
        ),
        request: ViewerConnectRequest {
            target: sample_target(Some("https://relay.example/")),
            device_id: None,
            access_mode: AccessMode::ViewOnly,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: Vec::new(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "viewer".into(),
            client_os: DeviceOs::Windows,
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().into(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .unwrap();
    let err = session.apply_force_relay(true).await.unwrap_err();
    assert!(!session.is_force_relay_enabled());
    assert!(!session.snapshot().force_relay);
    assert!(
        session
            .take_force_relay_error()
            .unwrap()
            .contains(&err.to_string())
    );
    assert!(session.take_force_relay_error().is_none());
}

fn sample_target(relay: Option<&str>) -> PeerAddress {
    let endpoint = EndpointIdentity::parse("peer-endpoint-id").expect("合法测试节点标识");
    let mut target = PeerAddress::from_endpoint(endpoint);
    target.relay_url = relay.map(ToOwned::to_owned);
    target.direct_addrs = vec![
        "192.168.1.20:7000".to_owned(),
        "[2001:db8::2]:7000".to_owned(),
    ];
    target
}

#[test]
fn not_requested_keeps_direct_first_target_untouched() {
    let mut target = sample_target(None);
    let resolution = apply_force_relay_to_target(&mut target, false, Some("https://relay.local/"));
    assert_eq!(resolution, ForceRelayResolution::NotRequested);
    assert_eq!(target.direct_addrs.len(), 2);
    assert!(target.relay_url.is_none());
}

#[test]
fn target_relay_has_priority_over_local_home_relay() {
    let mut target = sample_target(Some("https://peer-relay.example/"));
    let resolution = apply_force_relay_to_target(&mut target, true, Some("https://home.example/"));
    assert_eq!(
        resolution,
        ForceRelayResolution::TargetRelay("https://peer-relay.example/".to_owned())
    );
    assert!(target.direct_addrs.is_empty(), "强制中转必须清空直连地址");
}

#[test]
fn missing_target_relay_falls_back_to_local_home_relay_instead_of_skipping() {
    let mut target = sample_target(None);
    let resolution = apply_force_relay_to_target(&mut target, true, Some("https://home.example/"));
    assert_eq!(
        resolution,
        ForceRelayResolution::LocalHomeRelay("https://home.example/".to_owned())
    );
    assert_eq!(target.relay_url.as_deref(), Some("https://home.example/"));
    assert!(target.direct_addrs.is_empty());
}

#[test]
fn blank_relays_are_treated_as_unavailable_and_target_is_preserved() {
    let mut target = sample_target(Some("   "));
    let resolution = apply_force_relay_to_target(&mut target, true, Some(""));
    assert_eq!(resolution, ForceRelayResolution::Unavailable);
    assert!(!resolution.has_relay());
    assert_eq!(
        target.direct_addrs.len(),
        2,
        "不可用时保留直连以免会话直接断开"
    );
    assert_eq!(
        resolve_force_relay(true, None, None),
        ForceRelayResolution::Unavailable
    );
}
