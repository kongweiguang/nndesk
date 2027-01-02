//! 自建服务器 v3 列表与设备写请求 JSON 契约测试。
//!
//! @author kongweiguang

use nndesk_domain::DeviceOs;
use nndesk_infrastructure::cloud::{
    PatchDeviceRequest, RegisterDeviceRequest, ServerDeviceView, ServerDevicesListResponse,
    is_device_unbound_error, server_device_to_host_snapshot,
};
use serde_json::{Value, json};

/// 服务端设备响应字段统一采用该夹具，避免测试遗漏必需的协议字段。
fn server_view(
    wol_mac: Option<&str>,
    wol_broadcast: Option<&str>,
    wol_port: Option<u16>,
) -> ServerDeviceView {
    ServerDeviceView {
        endpoint_id: "server-host-0001".to_owned(),
        name: "Server host".to_owned(),
        os: "windows".to_owned(),
        role: Some("host".to_owned()),
        favorite: true,
        wol_mac: wol_mac.map(str::to_owned),
        wol_broadcast: wol_broadcast.map(str::to_owned),
        wol_port,
        host_endpoint_id: None,
        client_kind: None,
        relay_url: Some("https://relay.example.test".to_owned()),
        direct_addrs: vec!["192.0.2.1:4433".to_owned()],
        last_seen_at: "2026-10-27T12:00:00Z".to_owned(),
        online: true,
    }
}

/// 缺少主机数组必须视为坏响应，不能静默触发账号设备全量剪除。
#[test]
fn server_devices_response_rejects_missing_devices() {
    let parsed = serde_json::from_value::<ServerDevicesListResponse>(json!({
        "controller_endpoint_ids": ["controller-0001"]
    }));
    assert!(parsed.is_err());
}

/// 确认 PATCH 的外层 None 省略、内层 None 显式清空、内层 Some 写入具体值。
#[test]
fn patch_wol_fields_keep_three_serialization_states() {
    let clear_mac = serde_json::to_value(PatchDeviceRequest {
        wol_mac: Some(None),
        ..PatchDeviceRequest::default()
    })
    .expect("serialize clear");
    assert_eq!(clear_mac, json!({"wol_mac": null}));

    let omitted = serde_json::to_value(PatchDeviceRequest::default()).expect("serialize omitted");
    assert_eq!(omitted, json!({}));

    let values = serde_json::to_value(PatchDeviceRequest {
        wol_mac: Some(Some("AA:BB:CC:DD:EE:FF".to_owned())),
        wol_broadcast: Some(Some("192.0.2.255".to_owned())),
        wol_port: Some(Some(5353)),
        ..PatchDeviceRequest::default()
    })
    .expect("serialize values");
    assert_eq!(
        values,
        json!({
            "wol_mac": "AA:BB:CC:DD:EE:FF",
            "wol_broadcast": "192.0.2.255",
            "wol_port": 5353
        })
    );
}

/// 确认 false rebind 省略而 true rebind 显式进入注册请求体。
#[test]
fn register_request_omits_default_rebind_and_serializes_true() {
    let mut request = RegisterDeviceRequest {
        endpoint_id: "controller-0001".to_owned(),
        name: "Controller".to_owned(),
        os: "windows".to_owned(),
        ..RegisterDeviceRequest::default()
    };
    let default_json = serde_json::to_value(&request).expect("serialize default");
    assert_eq!(default_json.get("rebind"), None);
    request.rebind = true;
    let explicit_json = serde_json::to_value(&request).expect("serialize rebind");
    assert_eq!(explicit_json.get("rebind"), Some(&Value::Bool(true)));
}

/// 确认服务端 WoL 端口保留自定义值、缺省为 9，且无 MAC 时不构造 WoL。
#[test]
fn server_snapshot_maps_wol_port_and_absence() {
    let custom = server_device_to_host_snapshot(&server_view(
        Some("AA:BB:CC:DD:EE:FF"),
        Some("192.0.2.255"),
        Some(9876),
    ))
    .expect("valid host snapshot");
    assert_eq!(custom.os, DeviceOs::Windows);
    assert_eq!(custom.wol.as_ref().map(|wol| wol.port), Some(9876));
    assert_eq!(
        custom.wol.as_ref().map(|wol| wol.broadcast_addr.as_str()),
        Some("192.0.2.255")
    );
    assert_eq!(custom.direct_addrs, vec!["192.0.2.1:4433"]);

    let default =
        server_device_to_host_snapshot(&server_view(Some("AA:BB:CC:DD:EE:FF"), None, None))
            .expect("default WOL host snapshot");
    assert_eq!(default.wol.as_ref().map(|wol| wol.port), Some(9));
    assert_eq!(
        default.wol.as_ref().map(|wol| wol.broadcast_addr.as_str()),
        Some("255.255.255.255")
    );

    let absent =
        server_device_to_host_snapshot(&server_view(None, Some("192.0.2.255"), Some(1234)))
            .expect("host without WOL");
    assert_eq!(absent.wol, None);
}

/// 错误字符串 helper 只认固定结构标记，供现有字符串 API 调用方判断解绑。
#[test]
fn device_unbound_error_uses_structured_marker() {
    assert!(is_device_unbound_error(
        "device is not bound [device_unbound]"
    ));
    assert!(!is_device_unbound_error("设备未绑定"));
}

/// 验证 `ServerApiClient::new_with_tls_config` 先校验 URL 合法性并正确构建预配置 TLS 客户端。
#[cfg(feature = "cloud-client")]
#[test]
fn server_api_client_new_with_tls_config_validates_url_and_builds() {
    use nndesk_application::AppError;
    use nndesk_infrastructure::cloud::ServerApiClient;

    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let make_tls = || {
        let roots = rustls::RootCertStore::empty();
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("safe TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth()
    };

    // 空地址与非 http/https 地址必须在构建客户端前直接报错。
    assert!(matches!(
        ServerApiClient::new_with_tls_config("", make_tls()),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        ServerApiClient::new_with_tls_config("ftp://desk.example.com", make_tls()),
        Err(AppError::InvalidState(_))
    ));

    // 合法 HTTPS 地址构建成功且自动剥离尾部斜杠。
    let client = ServerApiClient::new_with_tls_config("https://desk.example.com/", make_tls())
        .expect("valid preconfigured TLS client");
    assert_eq!(client.base_url(), Some("https://desk.example.com"));
}
