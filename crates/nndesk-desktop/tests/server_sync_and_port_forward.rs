//! Wave 6B 自建服务器账号/设备同步闭环与 Plane 3 真实 TCP 端口映射集成测试：
//! 1. 进程内环回 HTTP/1.1 测试服务器实现 `nndesk-server/docs/api.md` 全部 `/api/v1/*` 契约，
//!    端到端验证健康探测、注册/登录、Vault 加密持久化自动恢复、双节点云端设备同步、重命名/收藏同步
//!    以及「同账号免 PIN 信任节点（`TrustedPeerKey`）」零 PIN 建链；
//! 2. 在双端真实 Iroh QUIC 会话上验证 `PortForwardRuntime` 经 Plane 3 `BulkChannelKind::PortForward`
//!    穿透至被控端真实本地 TCP Echo 服务完成全双工字节往返。
//!
//! @author kongweiguang

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AuthMethod, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ports::transport::TransportEndpoint,
};
use nndesk_desktop::{
    port_forward_runtime::PortForwardRuntime,
    runtime::DesktopRuntime,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceStatus, PortForwardDirection, PortMappingRule, PortProtocol,
    SessionPhase, StreamProfile,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_ui::SessionLaunchRequest;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

use crate::common::{h264_software_caps, setup_real_host};

/// 进程内环回测试服务器的内存账号与设备注册表（严格对齐 `nndesk-server/docs/api.md` v1）。
#[derive(Default)]
struct MockServerState {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
    devices: HashMap<String, Value>,
    patched_names: Vec<(String, String)>,
}

/// 启动环回 HTTP/1.1 测试服务器，返回基础 URL（`http://127.0.0.1:{port}`）与可观测状态引用。
async fn spawn_mock_nndesk_server() -> (
    String,
    Arc<Mutex<MockServerState>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock http server");
    let addr = listener.local_addr().expect("mock server local_addr");
    let state = Arc::new(Mutex::new(MockServerState::default()));
    let state_loop = Arc::clone(&state);

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_loop);
            tokio::spawn(async move {
                handle_http_conn(stream, st).await;
            });
        }
    });
    (format!("http://{addr}"), state, handle)
}

/// 读取单条 HTTP/1.1 请求（含 `Content-Length` 正文）并按 `/api/v1/*` 契约返回 JSON 响应。
async fn handle_http_conn(mut stream: TcpStream, state: Arc<Mutex<MockServerState>>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut content_len = 0usize;
    let mut bearer: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            } else if key == "authorization"
                && let Some(tok) = val.strip_prefix("Bearer ")
            {
                bearer = Some(tok.trim().to_owned());
            }
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_bytes = &buf[body_start..(body_start + content_len).min(buf.len())];
    let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

    let (status, resp_body) = route_mock_api(&method, &path, bearer.as_deref(), &body_json, &state);
    let payload = serde_json::to_vec(&resp_body).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

/// 路由全部 10 个 `/api/v1/*` 契约端点，严格校验 Bearer Token 并维护多节点设备簿状态。
fn route_mock_api(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<MockServerState>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.1.0-test",
                "relay_url": null,
                "embedded_relay_enabled": false,
                "registration_mode": "open"
            }),
        ),
        ("POST", "/api/v1/auth/register") => {
            let username = body["username"].as_str().unwrap_or_default().to_owned();
            let password = body["password"].as_str().unwrap_or_default().to_owned();
            guard.users.insert(username.clone(), password);
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.clone());
            (
                "201 Created",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-1", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/login") => {
            let username = body["username"].as_str().unwrap_or_default();
            let password = body["password"].as_str().unwrap_or_default();
            if guard.users.get(username).map(String::as_str) != Some(password) {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "用户名或密码错误" } }),
                );
            }
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.to_owned());
            (
                "200 OK",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-1", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/logout") => {
            if let Some(tok) = bearer {
                guard.tokens.remove(tok);
            }
            ("200 OK", json!({ "ok": true }))
        }
        ("GET", "/api/v1/auth/me") => {
            let Some(user) = bearer.and_then(|t| guard.tokens.get(t)).cloned() else {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            };
            (
                "200 OK",
                json!({
                    "id": "u-1",
                    "username": user,
                    "device_count": guard.devices.len() as u64
                }),
            )
        }
        ("POST", "/api/v1/devices/register") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            let view = json!({
                "endpoint_id": ep,
                "name": body["name"].as_str().unwrap_or("Host"),
                "os": body["os"].as_str().unwrap_or("windows"),
                "favorite": body["favorite"].as_bool().unwrap_or(false),
                "wol_mac": body["wol_mac"],
                "wol_broadcast": body["wol_broadcast"],
                "relay_url": body["relay_url"],
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-02T00:00:00Z",
                "online": true
            });
            guard.devices.insert(ep, view.clone());
            ("200 OK", view)
        }
        ("POST", "/api/v1/devices/heartbeat") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            if let Some(entry) = guard.devices.get_mut(&ep) {
                entry["direct_addrs"] = body["direct_addrs"].clone();
                entry["relay_url"] = body["relay_url"].clone();
                entry["online"] = json!(true);
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备未注册" } }),
            )
        }
        ("GET", "/api/v1/devices") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let list: Vec<Value> = guard.devices.values().cloned().collect();
            ("200 OK", json!({ "devices": list }))
        }
        ("PATCH", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            if let Some(name) = body["name"].as_str() {
                guard.patched_names.push((ep.clone(), name.to_owned()));
            }
            if let Some(entry) = guard.devices.get_mut(&ep) {
                if let Some(name) = body["name"].as_str() {
                    entry["name"] = json!(name);
                }
                if let Some(fav) = body["favorite"].as_bool() {
                    entry["favorite"] = json!(fav);
                }
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备不存在" } }),
            )
        }
        ("DELETE", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/");
            guard.devices.remove(ep);
            ("200 OK", json!({ "ok": true }))
        }
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未知接口" } }),
        ),
    }
}

#[test]
fn account_http_sync_vault_restore_and_same_account_pinless_handshake() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let (server_url, server_state, server_task) = tokio_rt.block_on(spawn_mock_nndesk_server());

    let dir_a = TempDir::new().expect("dir_a");
    let dir_b = TempDir::new().expect("dir_b");
    let layout_a = DataDirLayout::from_root(dir_a.path()).expect("layout_a");
    let layout_b = DataDirLayout::from_root(dir_b.path()).expect("layout_b");

    let node_a = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_a.clone(),
            true,
        ))
        .expect("start node_a");
    let node_b = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_b,
            true,
        ))
        .expect("start node_b");

    let bridge_a = node_a.ui_bridge();
    let bridge_b = node_b.ui_bridge();

    // 1. 探测自建服务器健康接口
    let probe = bridge_a
        .test_server_connection(&server_url)
        .expect("probe server health");
    assert!(probe.relay_status.contains("注册模式：open"));

    // 2. 节点 A 注册账号，节点 B 登录同账号并拉取双端设备清单
    let snap_a = bridge_a
        .register_account(&server_url, "alice", "strong-pass-99")
        .expect("node_a register");
    assert!(snap_a.signed_in);
    assert_eq!(snap_a.username.as_deref(), Some("alice"));

    let snap_b = bridge_b
        .login_account(&server_url, "alice", "strong-pass-99")
        .expect("node_b login");
    assert!(snap_b.signed_in);
    let synced_a = bridge_a.sync_account_devices().expect("node_a sync");
    assert_eq!(synced_a, 2, "同账号两台在线设备必须双向同步完成");

    // 3. 验证节点 A 已自动把节点 B 注入同账号免 PIN 信任白名单（允许同账号免密控制默认开启）
    let ep_a = node_a.endpoint.local_endpoint_id();
    let ep_b = node_b.endpoint.local_endpoint_id();
    assert!(
        node_a
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|tp| tp.peer_endpoint == ep_b && !tp.revoked),
        "登录同账号后被控端必须将同账号对端节点注入 TrustedPeer 白名单"
    );

    // 4. 节点 B 对同步来的节点 A 执行无 PIN（credential: None）一键连接，验证直通 Streaming，
    //    同时核验本机自身节点不会被写入本地设备簿，且 RegisterDeviceRequest.favorite=None 时序列化省略该字段。
    let reg_json = serde_json::to_value(nndesk_desktop::server_client::RegisterDeviceRequest {
        endpoint_id: ep_b.as_str().to_owned(),
        name: "Self-Node".to_owned(),
        os: "windows".to_owned(),
        favorite: None,
        wol_mac: None,
        wol_broadcast: None,
        relay_url: None,
        direct_addrs: Vec::new(),
    })
    .expect("serialize RegisterDeviceRequest");
    assert!(
        reg_json.get("favorite").is_none(),
        "注册设备时 favorite=None 必须省略字段以免覆写云端已收藏状态"
    );

    let devs_b = bridge_b.devices();
    assert!(
        !devs_b.iter().any(|d| d.endpoint_id == ep_b),
        "云端同步列表必须自动剔除本机自身节点，避免设备簿出现连接自己的无效项"
    );
    let target_dev = devs_b
        .iter()
        .find(|d| d.endpoint_id == ep_a)
        .expect("node_b should have synced node_a device");
    assert_eq!(
        target_dev.status,
        DeviceStatus::Online,
        "云端在线状态必须映射到 SQLite 设备快照"
    );

    let session = node_b
        .launch_viewer_session(SessionLaunchRequest {
            device_id: Some(target_dev.id),
            target_input: ep_a.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch pinless same-account session");

    // 仅验证同账号免 PIN 握手成功（离开 Handshaking/Authenticating 进入 Streaming 或被控无采集器环境返回 Failed 但绝非 AuthFailed）
    let wait_deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        if snap.phase == SessionPhase::Failed {
            let err = snap.last_error.clone().unwrap_or_default();
            assert!(
                !err.contains("鉴权") && !err.contains("AuthFailed"),
                "同账号免 PIN 建链不得因鉴权失败被拒绝：{err}"
            );
            break;
        }
        assert!(Instant::now() < wait_deadline, "同账号免 PIN 握手超时");
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = tokio_rt.block_on(session.disconnect_and_stop(
        "pinless verified",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    ));

    // 5. 本地重命名触发服务端 PATCH 同步
    bridge_b
        .rename_device(target_dev.id, "Studio-Node-A".to_owned())
        .expect("rename synced device");
    let patch_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let patched = server_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patched_names
            .iter()
            .any(|(ep, name)| ep == ep_a.as_str() && name == "Studio-Node-A");
        if patched {
            break;
        }
        assert!(
            Instant::now() < patch_deadline,
            "重命名设备未异步 PATCH 至自建服务器"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 6. 重启节点 A，验证从加密 Vault 自动恢复已登录会话，再退出登录清空会话
    tokio_rt
        .block_on(node_a.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_a");
    let node_a_restarted = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_a,
            true,
        ))
        .expect("restart node_a");
    let bridge_a2 = node_a_restarted.ui_bridge();
    let restore_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = bridge_a2.account_snapshot();
        if snap.signed_in && snap.username.as_deref() == Some("alice") {
            break;
        }
        assert!(
            Instant::now() < restore_deadline,
            "重启后未从加密 Vault 自动恢复账号会话：{snap:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    bridge_a2.logout_account().expect("logout node_a");
    assert!(!bridge_a2.account_snapshot().signed_in);

    tokio_rt
        .block_on(node_a_restarted.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_a_restarted");
    tokio_rt
        .block_on(node_b.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_b");
    server_task.abort();
}

#[tokio::test]
async fn plane3_tcp_port_forward_end_to_end_roundtrip() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    // 1. 启动被控端本地真实 TCP Echo 目标服务
    let echo_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind echo server");
    let echo_port = echo_listener.local_addr().expect("echo addr").port();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 1024];
            while let Ok(n) = sock.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if sock.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    });

    // 2. 建立真实双端 Iroh 会话
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "pf-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "pf-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");
    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("viewer connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    // 3. 探测可用本地端口并启动 Plane 3 TCP 端口映射隧道
    let free_port = {
        let probe = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe free port");
        probe.local_addr().expect("probe addr").port()
    };
    let rule = PortMappingRule {
        id: Uuid::new_v4(),
        name: "Echo-Tunnel".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: free_port,
        target_host: "127.0.0.1".to_owned(),
        target_port: echo_port,
        enabled: true,
    };
    let pf_runtime = PortForwardRuntime::new();
    let transport = viewer.active_transport().expect("active transport");
    let _first_bound = pf_runtime
        .start_tcp_forward(rule.clone(), Arc::clone(&transport))
        .await
        .expect("start tcp port forward");
    // 原地同 rule_id 复用同一本地端口重启监听必须先释放旧端口再绑定，绝不报 EADDRINUSE。
    let bound_addr = pf_runtime
        .start_tcp_forward(rule, transport)
        .await
        .expect("rebind same rule_id and local port without EADDRINUSE");

    // 4. 连接主控端本地映射端口并完成端到端全双工字节往返校验
    let mut client = TcpStream::connect(bound_addr)
        .await
        .expect("connect mapped local tcp port");
    let message = b"nndesk-plane3-tcp-port-forward-ok";
    client.write_all(message).await.expect("write tunnel");
    let mut echoed = vec![0u8; message.len()];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .expect("tunnel read timeout")
        .expect("tunnel read bytes");
    assert_eq!(echoed, message);
    drop(client);

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    pf_runtime.shutdown_all().await;
    let _ = viewer.disconnect_and_stop("pf done", sd).await;
    echo_task.abort();
    let _ = harness.shutdown().await;
}
