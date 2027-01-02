//! 自建服务器 v3 列表与设备写请求 JSON 契约测试。
//!
//! @author kongweiguang

use nndesk_platform::cloud::{
    PatchDeviceRequest, RegisterDeviceRequest, ServerDeviceView, ServerDevicesListResponse,
    is_device_unbound_error, server_device_to_host_snapshot,
};
use nndesk_proto::DeviceOs;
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

/// 验证 `ServerApiClient::new_with_tls_config` 与 `new_with_extra_certs` 先校验 URL 合法性并正确构建客户端。
#[cfg(feature = "cloud-client")]
#[test]
fn server_api_client_new_with_tls_config_validates_url_and_builds() {
    use nndesk_platform::cloud::{ServerApiClient, ServerApiError};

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
        Err(ServerApiError::InvalidUrl(_))
    ));
    assert!(matches!(
        ServerApiClient::new_with_tls_config("ftp://desk.example.com", make_tls()),
        Err(ServerApiError::InvalidUrl(_))
    ));
    assert!(matches!(
        ServerApiClient::new_with_extra_certs("ftp://desk.example.com", &[]),
        Err(ServerApiError::InvalidUrl(_))
    ));

    // 合法 HTTPS 地址构建成功且自动剥离尾部斜杠。
    let client = ServerApiClient::new_with_tls_config("https://desk.example.com/", make_tls())
        .expect("valid preconfigured TLS client");
    assert_eq!(client.base_url(), Some("https://desk.example.com"));

    let extra_client = ServerApiClient::new_with_extra_certs("https://desk.example.com/", &[])
        .expect("valid extra-certs TLS client");
    assert_eq!(extra_client.base_url(), Some("https://desk.example.com"));
}

/// 验证 `#[serde(default)]` 与 `normalized_registration_mode` 对旧版缺失字段的兼容。
#[test]
fn server_models_default_optional_legacy_fields() {
    use nndesk_platform::cloud::{ServerHealthResponse, ServerMeResponse};

    let health: ServerHealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "version": "0.1.0",
        "relay_url": null,
        "embedded_relay_enabled": false
    }))
    .expect("deserialize legacy health without registration_mode");
    assert_eq!(health.registration_mode, "");
    assert_eq!(health.normalized_registration_mode(), "unknown");

    let health_ws: ServerHealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "version": "0.1.0",
        "relay_url": null,
        "embedded_relay_enabled": false,
        "registration_mode": "  invite_only  "
    }))
    .expect("deserialize health with whitespace registration_mode");
    assert_eq!(health_ws.normalized_registration_mode(), "invite_only");

    let view: ServerDeviceView = serde_json::from_value(json!({
        "endpoint_id": "host-legacy-01",
        "name": "Legacy",
        "os": "linux",
        "favorite": false,
        "relay_url": null,
        "last_seen_at": "2026-10-27T12:00:00Z",
        "online": false
    }))
    .expect("deserialize legacy device view without wol_mac");
    assert_eq!(view.wol_mac, None);

    let me: ServerMeResponse = serde_json::from_value(json!({
        "id": "u-1",
        "username": "alice",
        "created_at": "2026-10-27T12:00:00Z"
    }))
    .expect("deserialize legacy me without device_count");
    assert_eq!(me.device_count, 0);
}

/// 验证 `ServerApiError` 强类型谓词在纯文本代理 401/404 与结构化错误码下的语义准确性，
/// 且 403 中文文案缺乏结构化 `code` 时不得误判为 `InviteCodeInvalid` / `RegistrationClosed`。
#[test]
fn server_api_error_predicates_and_code_only_registration_kind() {
    use nndesk_platform::cloud::ServerApiError;
    use nndesk_proto::RegistrationErrorKind;

    let proxy_401 = ServerApiError::Http {
        status: 401,
        code: None,
        message: "自建服务器返回异常状态 HTTP 401".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert!(proxy_401.is_unauthorized());
    assert!(!proxy_401.is_not_found());
    assert!(!proxy_401.to_string().contains("unauthorized"));

    let proxy_404 = ServerApiError::Http {
        status: 404,
        code: None,
        message: "自建服务器返回异常状态 HTTP 404".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert!(proxy_404.is_not_found());
    assert!(!proxy_404.is_unauthorized());

    let unbound = ServerApiError::Http {
        status: 409,
        code: Some("device_unbound".to_owned()),
        message: "device unbound".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert!(unbound.is_device_unbound());
    assert!(unbound.is_conflict());
    assert!(unbound.to_string().contains("[device_unbound]"));

    let bad_req = ServerApiError::Http {
        status: 400,
        code: None,
        message: "bad input".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert!(bad_req.is_invalid_argument());

    let timeout = ServerApiError::Timeout("请求超时".to_owned());
    assert!(timeout.is_timeout());
    let gw_timeout = ServerApiError::Http {
        status: 504,
        code: None,
        message: "gateway timeout".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert!(gw_timeout.is_timeout());

    let chinese_403 = ServerApiError::Http {
        status: 403,
        code: Some("forbidden".to_owned()),
        message: "邀请码无效，注册已关闭".to_owned(),
        retry_after_secs: None,
        registration_kind: None,
    };
    assert_eq!(
        chinese_403.registration_error().kind,
        RegistrationErrorKind::Other
    );
}

/// 启停极简本地 HTTP 回环服务，验证 204 空体、404 幂等删除、纯文本 401/404 与 `register_device_optional`。
#[cfg(feature = "cloud-client")]
#[tokio::test]
async fn server_api_client_empty_204_register_optional_and_proxy_errors() {
    use nndesk_platform::cloud::{ServerApiClient, ServerApiError};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock server");
    let addr = listener.local_addr().expect("mock server addr");
    let responses = Arc::new(Mutex::new(std::collections::VecDeque::from([
        ("204 No Content", "text/plain", ""),
        ("200 OK", "application/json", ""),
        ("404 Not Found", "text/plain", "not found by proxy"),
        ("401 Unauthorized", "text/plain", "proxy auth required"),
        ("200 OK", "application/json", "{}"),
        ("200 OK", "application/json", "null"),
        ("200 OK", "application/json", ""),
        ("200 OK", "application/json", "{malformed"),
    ])));
    let queue = Arc::clone(&responses);
    let server = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let (status, ctype, body) = queue
                .lock()
                .expect("queue lock")
                .pop_front()
                .expect("queued mock response");
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let base_url = format!("http://{addr}");
    let client = ServerApiClient::new().expect("default client");
    // 1. 204 logout
    client
        .logout(&base_url, "tok")
        .await
        .expect("204 logout succeeds");
    // 2. empty 200 delete_device
    client
        .delete_device(&base_url, "tok", "ep-1")
        .await
        .expect("empty 200 delete succeeds");
    // 3. 404 delete_device_idempotent -> Ok(())
    client
        .delete_device_idempotent(&base_url, "tok", "ep-1")
        .await
        .expect("404 idempotent delete succeeds");
    // 4. plain-text 401 -> is_unauthorized()
    let err_401 = client
        .logout(&base_url, "tok")
        .await
        .expect_err("plain-text 401 fails");
    assert!(err_401.is_unauthorized());
    // 5-7. register_device_optional handles `{}`, `null`, empty body -> Ok(None)
    let reg_req = RegisterDeviceRequest {
        endpoint_id: "ep-1".to_owned(),
        name: "Host".to_owned(),
        os: "windows".to_owned(),
        ..RegisterDeviceRequest::default()
    };
    assert!(
        client
            .register_device_optional(&base_url, "tok", &reg_req)
            .await
            .expect("empty object ok")
            .is_none()
    );
    assert!(
        client
            .register_device_optional(&base_url, "tok", &reg_req)
            .await
            .expect("null ok")
            .is_none()
    );
    assert!(
        client
            .register_device_optional(&base_url, "tok", &reg_req)
            .await
            .expect("empty body ok")
            .is_none()
    );
    // 8. malformed JSON -> Err(Protocol)
    let err_bad = client
        .register_device_optional(&base_url, "tok", &reg_req)
        .await
        .expect_err("malformed json errors");
    assert!(matches!(err_bad, ServerApiError::Protocol(_)));

    server.await.expect("mock server joins cleanly");
}
