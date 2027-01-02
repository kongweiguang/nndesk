//! Wave 2 桌面端服务端权威设备同步回归：服务端优先变更、名称回拉、原子对账、账号隔离与委派折叠。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use crossbeam_channel::unbounded;
use nndesk_application::{
    ShutdownDeadline,
    ports::{
        storage::{DeviceRepository, SecretVault, SettingsStore},
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{runtime::DesktopRuntime, service_host_client::ServiceHostClient};
use nndesk_domain::{
    AccessMode, Device, DeviceOs, EndpointIdentity, LocalDeviceProvenance, MacAddress,
    QuickAppLaunchMode, QuickLaunchApp, QuickLaunchPreset, StreamProfile, WakeOnLanConfig,
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HostServiceSnapshot, LocalSealedKeyFileProvider,
    SqliteDeviceRepository,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

#[path = "../suites/account_identity_and_trust_regressions.rs"]
mod account_identity_and_trust_regressions;
#[path = "../suites/local_account_only_favorite_regression.rs"]
mod local_account_only_favorite_regression;
#[path = "../suites/login_and_device_action_regressions.rs"]
mod login_and_device_action_regressions;
#[path = "../suites/queued_account_mutation_regressions.rs"]
mod queued_account_mutation_regressions;
#[path = "../suites/rebind_host_presence_regressions.rs"]
mod rebind_host_presence_regressions;

#[derive(Default)]
struct SyncMockState {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
    devices: HashMap<String, Value>,
    register_requests: Vec<Value>,
    patch_requests: Vec<(String, Value)>,
    deleted_endpoints: Vec<String>,
    fail_patch: bool,
    malformed_get: bool,
    unbound_register: bool,
    fail_register: bool,
    canonical_patch_name: Option<String>,
    devices_override: Option<Vec<Value>>,
    fail_list: bool,
    fail_me: bool,
    user_id_override: Option<String>,
    me_requests: usize,
    register_name_override: Option<String>,
    list_gate: Option<(tokio::sync::oneshot::Sender<()>, Arc<tokio::sync::Notify>)>,
    login_gate: Option<(tokio::sync::oneshot::Sender<()>, Arc<tokio::sync::Notify>)>,
    me_gate: Option<(tokio::sync::oneshot::Sender<()>, Arc<tokio::sync::Notify>)>,
}

async fn spawn_sync_mock() -> (
    String,
    Arc<Mutex<SyncMockState>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let state = Arc::new(Mutex::new(SyncMockState::default()));
    let state_loop = Arc::clone(&state);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_loop);
            tokio::spawn(async move {
                handle_conn(stream, st).await;
            });
        }
    });
    (url, state, task)
}

async fn handle_conn(mut stream: TcpStream, state: Arc<Mutex<SyncMockState>>) {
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
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut content_len = 0usize;
    let mut bearer = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("authorization")
                && let Some(tok) = v.trim().strip_prefix("Bearer ")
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
    let body: Value =
        serde_json::from_slice(&buf[body_start..(body_start + content_len).min(buf.len())])
            .unwrap_or(Value::Null);
    if method == "GET" && path.starts_with("/api/v1/devices") {
        let gate = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .list_gate
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.notified().await;
        }
    } else if method == "POST" && path == "/api/v1/auth/login" {
        let gate = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .login_gate
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.notified().await;
        }
    } else if method == "GET" && path == "/api/v1/auth/me" {
        let gate = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .me_gate
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.notified().await;
        }
    }
    let (status, resp) = route(&method, &path, bearer.as_deref(), &body, &state);
    let payload = serde_json::to_vec(&resp).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

/// 解析测试账号与设备请求，支持定向注入身份和网络故障。
fn route(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<SyncMockState>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.2.0-test",
                "relay_url": null,
                "embedded_relay_enabled": false,
                "registration_mode": "open"
            }),
        ),
        ("POST", "/api/v1/auth/register") | ("POST", "/api/v1/auth/login") => {
            let username = body["username"].as_str().unwrap_or_default().to_owned();
            let password = body["password"].as_str().unwrap_or_default().to_owned();
            if method.ends_with("login")
                && guard.users.get(&username).map(String::as_str) != Some(password.as_str())
            {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "密码错误" } }),
                );
            }
            guard.users.insert(username.clone(), password);
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.clone());
            let user_id = guard
                .user_id_override
                .clone()
                .unwrap_or_else(|| format!("u-{username}"));
            (
                if method.ends_with("register") {
                    "201 Created"
                } else {
                    "200 OK"
                },
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": user_id, "username": username }
                }),
            )
        }
        ("GET", "/api/v1/auth/me") => {
            guard.me_requests += 1;
            if guard.fail_me {
                return (
                    "500 Internal Server Error",
                    json!({ "error": { "code": "internal", "message": "模拟身份接口离线" } }),
                );
            }
            let Some(username) = bearer.and_then(|t| guard.tokens.get(t)).cloned() else {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            };
            (
                "200 OK",
                json!({
                    "id": format!("u-{username}"),
                    "username": username,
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
            guard.register_requests.push(body.clone());
            if guard.fail_register {
                return (
                    "500 Internal Server Error",
                    json!({ "error": { "code": "internal", "message": "模拟注册失败" } }),
                );
            }
            if guard.unbound_register {
                return (
                    "409 Conflict",
                    json!({ "error": { "code": "device_unbound", "message": "设备已被账号解绑" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            let role = body["role"].as_str().unwrap_or("host").to_owned();
            let incoming_name = body["name"].as_str().unwrap_or("Node").to_owned();
            let existing_name = guard
                .devices
                .get(&ep)
                .and_then(|view| view["name"].as_str())
                .map(str::to_owned)
                .filter(|name| !nndesk_application::is_placeholder_device_name(name));
            let name = if let Some(override_name) = guard.register_name_override.clone() {
                override_name
            } else if body["rebind"].as_bool().unwrap_or(false) {
                incoming_name
            } else {
                existing_name.unwrap_or(incoming_name)
            };
            let view = json!({
                "endpoint_id": ep,
                "name": name,
                "os": body["os"].as_str().unwrap_or("windows"),
                "role": role,
                "favorite": guard
                    .devices
                    .get(&ep)
                    .and_then(|v| v["favorite"].as_bool())
                    .unwrap_or(false),
                "wol_mac": guard.devices.get(&ep).map(|v| v["wol_mac"].clone()).unwrap_or(Value::Null),
                "wol_broadcast": guard.devices.get(&ep).map(|v| v["wol_broadcast"].clone()).unwrap_or(Value::Null),
                "wol_port": guard.devices.get(&ep).map(|v| v["wol_port"].clone()).unwrap_or(Value::Null),
                "host_endpoint_id": body["host_endpoint_id"],
                "client_kind": body["client_kind"],
                "relay_url": body["relay_url"],
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": true
            });
            guard.devices.insert(ep, view.clone());
            ("200 OK", view)
        }
        ("POST", "/api/v1/devices/heartbeat") => {
            let ep = body["endpoint_id"].as_str().unwrap_or_default();
            if let Some(view) = guard.devices.get_mut(ep) {
                view["online"] = json!(true);
                return ("200 OK", view.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "未注册" } }),
            )
        }
        ("GET", p) if p.starts_with("/api/v1/devices") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            if guard.fail_list {
                return (
                    "500 Internal Server Error",
                    json!({ "error": { "code": "internal", "message": "模拟列表失败" } }),
                );
            }
            if guard.malformed_get {
                return ("200 OK", json!({ "controller_endpoint_ids": [] }));
            }
            let devices = guard
                .devices_override
                .clone()
                .unwrap_or_else(|| guard.devices.values().cloned().collect());
            let controllers: Vec<String> = guard
                .devices
                .iter()
                .filter(|(_, v)| v["role"].as_str() == Some("controller"))
                .map(|(ep, _)| ep.clone())
                .collect();
            (
                "200 OK",
                json!({ "devices": devices, "controller_endpoint_ids": controllers }),
            )
        }
        ("PATCH", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            guard.patch_requests.push((ep.clone(), body.clone()));
            if guard.fail_patch {
                return (
                    "500 Internal Server Error",
                    json!({ "error": { "code": "internal", "message": "模拟补丁失败" } }),
                );
            }
            let canonical_name = guard.canonical_patch_name.clone();
            if let Some(entry) = guard.devices.get_mut(&ep) {
                if let Some(name) = body["name"].as_str() {
                    entry["name"] = json!(canonical_name.as_deref().unwrap_or(name));
                }
                if let Some(fav) = body["favorite"].as_bool() {
                    entry["favorite"] = json!(fav);
                }
                if body.get("wol_mac").is_some() {
                    entry["wol_mac"] = body["wol_mac"].clone();
                    entry["wol_broadcast"] = body["wol_broadcast"].clone();
                    entry["wol_port"] = body["wol_port"].clone();
                }
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备不存在" } }),
            )
        }
        ("DELETE", p) if p.starts_with("/api/v1/devices/") => {
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            guard.deleted_endpoints.push(ep.clone());
            guard.devices.remove(&ep);
            ("200 OK", json!({ "ok": true }))
        }
        ("POST", "/api/v1/auth/logout") => ("200 OK", json!({ "ok": true })),
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未知接口" } }),
        ),
    }
}

fn insert_host(state: &Arc<Mutex<SyncMockState>>, ep: &EndpointIdentity, name: &str) {
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .insert(
            ep.as_str().to_owned(),
            json!({
                "endpoint_id": ep.as_str(),
                "name": name,
                "os": "windows",
                "role": "host",
                "favorite": true,
                "wol_mac": "AA:BB:CC:DD:EE:FF",
                "wol_broadcast": "255.255.255.255",
                "wol_port": 7,
                "relay_url": null,
                "direct_addrs": [],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": false
            }),
        );
}

#[test]
fn server_first_mutations_pullback_prune_malformed_and_logout() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server, &remote_ep, "Remote-Initial");
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    assert!(desktop.account_sync.active_account_scope().is_some());
    bridge.sync_account_devices().expect("sync");
    let remote = bridge
        .devices()
        .into_iter()
        .find(|d| d.endpoint_id == remote_ep)
        .expect("remote visible");
    assert!(remote.favorite);
    assert_eq!(remote.wol.as_ref().map(|w| w.port), Some(7));

    bridge
        .rename_device(
            remote.id,
            "Studio".to_owned(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect("server-first rename");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.0, remote_ep.as_str());
    assert_eq!(last_patch.1, json!({ "name": "Studio" }));
    assert_eq!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .name,
        "Studio"
    );

    let updated = bridge.toggle_favorite(remote.id).expect("unfavorite");
    assert!(!updated.favorite);
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.1, json!({ "favorite": false }));

    let mut wol = WakeOnLanConfig::new(MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"));
    wol.broadcast_addr = "255.255.255.255".to_owned();
    wol.port = 7;
    rt_handle
        .block_on(
            desktop
                .account_sync
                .configure_synced_device_wol(&remote_ep, Some(wol)),
        )
        .expect("set wol");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(last_patch.1["wol_port"], json!(7));
    assert_eq!(last_patch.1["wol_mac"], json!("AA:BB:CC:DD:EE:FF"));
    assert!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .wol
            .is_some()
    );
    rt_handle
        .block_on(
            desktop
                .account_sync
                .configure_synced_device_wol(&remote_ep, None),
        )
        .expect("clear wol");
    let last_patch = server
        .lock()
        .unwrap()
        .patch_requests
        .last()
        .cloned()
        .unwrap();
    assert_eq!(
        last_patch.1,
        json!({ "wol_mac": null, "wol_broadcast": null, "wol_port": null })
    );
    assert!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .wol
            .is_none()
    );

    // 服务端失败时本地缓存与 SQLite 均保持不变并返回真实错误。
    server.lock().unwrap().fail_patch = true;
    let before_name = bridge
        .devices()
        .into_iter()
        .find(|d| d.id == remote.id)
        .unwrap()
        .name;
    let err = bridge
        .rename_device(
            remote.id,
            "Should-Fail".to_owned(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect_err("failed patch must error");
    assert!(err.contains("模拟补丁失败"), "err={err}");
    assert_eq!(
        bridge
            .devices()
            .into_iter()
            .find(|d| d.id == remote.id)
            .unwrap()
            .name,
        before_name
    );
    server.lock().unwrap().fail_patch = false;

    // 服务端权威名称回拉更新本地设置与编排器，不触发额外 PATCH 写回。
    let self_ep = desktop.endpoint.local_endpoint_id();
    server
        .lock()
        .unwrap()
        .devices
        .get_mut(self_ep.as_str())
        .unwrap()["name"] = json!("Server-Canonical");
    let patches_before = server.lock().unwrap().patch_requests.len();
    let regs_before = server.lock().unwrap().register_requests.len();
    bridge.sync_account_devices().expect("sync pullback");
    assert_eq!(bridge.settings().device_name, "Server-Canonical");
    assert_eq!(desktop.host_orchestrator.host_name(), "Server-Canonical");
    assert_eq!(
        server.lock().unwrap().patch_requests.len(),
        patches_before,
        "回拉不得触发 PATCH 写回循环"
    );
    assert_eq!(
        server.lock().unwrap().register_requests.len(),
        regs_before + 1
    );
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(server.lock().unwrap().patch_requests.len(), patches_before);

    // 空列表原子剪除账号关联但保留设备行里的预设与快速应用。
    bridge
        .upsert_preset(
            remote.id,
            QuickLaunchPreset {
                id: Uuid::new_v4(),
                name: "Preset-A".to_owned(),
                description: "desc".to_owned(),
                profile: StreamProfile::balanced(),
                preferred_display_id: Some(0),
                access_mode: AccessMode::FullControl,
            },
        )
        .expect("upsert preset");
    rt_handle
        .block_on(desktop.device_repo.upsert_quick_app_atomic(
            remote.id,
            QuickLaunchApp {
                id: Uuid::new_v4(),
                launch_mode: QuickAppLaunchMode::DesktopQuick,
                app_id: Some("app-a".to_owned()),
                name: "App-A".to_owned(),
                executable_path: "C:\\AppA.exe".to_owned(),
                args: Vec::new(),
                icon_key: None,
            },
        ))
        .expect("upsert quick app");
    server.lock().unwrap().devices_override = Some(Vec::new());
    bridge.sync_account_devices().expect("prune sync");
    assert!(!bridge.devices().iter().any(|d| d.id == remote.id));
    let retained = rt_handle
        .block_on(desktop.device_repo.get_device(remote.id))
        .expect("query retained")
        .expect("row retained");
    assert_eq!(retained.presets.len(), 1);
    assert_eq!(retained.quick_apps.len(), 1);

    // 恢复有效快照（含一台主控端）后再返回缺少 devices 的畸形 JSON，保留上次有效快照。
    server.lock().unwrap().devices_override = None;
    insert_host(&server, &remote_ep, "Remote-Back");
    let mobile_ep = EndpointIdentity::parse("e".repeat(64)).expect("mobile ep");
    server.lock().unwrap().devices.insert(
        mobile_ep.as_str().to_owned(),
        json!({
            "endpoint_id": mobile_ep.as_str(),
            "name": "Pixel",
            "os": "android",
            "role": "controller",
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "relay_url": null,
            "direct_addrs": [],
            "last_seen_at": "2026-12-05T00:00:00Z",
            "online": true
        }),
    );
    bridge.sync_account_devices().expect("restore sync");
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_ep));
    assert!(
        bridge
            .more_devices()
            .iter()
            .any(|d| d.endpoint_id == mobile_ep)
    );
    server.lock().unwrap().malformed_get = true;
    let malformed_err = bridge
        .sync_account_devices()
        .expect_err("malformed must fail");
    assert!(!malformed_err.is_empty());
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_ep));
    assert!(
        bridge
            .more_devices()
            .iter()
            .any(|d| d.endpoint_id == mobile_ep),
        "畸形响应不得清空上次有效的「更多」投影"
    );

    // 登出后立即只展示本地来源，并清空「更多」与动态信任。
    bridge.logout_account().expect("logout");
    assert!(
        bridge.devices().is_empty(),
        "after logout: {:?}",
        bridge.devices()
    );
    let more = bridge.more_devices();
    assert_eq!(more.len(), 1);
    assert!(more[0].is_local);
    assert!(desktop.account_sync.controller_endpoints().is_empty());

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn delegated_desktop_controller_association_fold_and_account_switch_isolation() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let remote_a = EndpointIdentity::parse("a".repeat(64)).expect("remote a");
    let remote_b = EndpointIdentity::parse("d".repeat(64)).expect("remote b");
    insert_host(&server_a, &host_ep, "Service-Host");
    insert_host(&server_a, &remote_a, "Account-A-Remote");
    insert_host(&server_b, &remote_b, "Account-B-Host");
    let snap = HostServiceSnapshot {
        config_revision: None,
        endpoint_id: host_ep.clone(),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Service-Host".to_owned(),
        current_pin: "123456".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
        local_host_binding_state: None,
    };
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        r"\\.\pipe\nndesk-unused-wave2-pipe".to_owned(),
        rt_handle.handle().clone(),
        snap,
        tx,
    );
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start_with_service_host(
            rt_handle.handle().clone(),
            layout,
            true,
            Some(client),
        ))
        .expect("desktop delegated");
    let bridge = desktop.ui_bridge();
    let desktop_ep = desktop.endpoint.local_endpoint_id();

    bridge
        .register_account(&url_a, "alice", "pass-a", None)
        .expect("register A");
    let reg = server_a
        .lock()
        .unwrap()
        .register_requests
        .last()
        .cloned()
        .expect("register req");
    assert_eq!(reg["endpoint_id"], json!(desktop_ep.as_str()));
    assert_eq!(reg["role"], json!("controller"));
    assert_eq!(reg["host_endpoint_id"], json!(host_ep.as_str()));
    assert_eq!(reg["client_kind"], json!("desktop"));
    assert!(!reg["rebind"].as_bool().unwrap_or(false));

    let more = bridge.more_devices();
    assert_eq!(more.len(), 1, "V 必须折叠且仅展示本机 H：{more:?}");
    assert_eq!(more[0].endpoint_id, host_ep);
    assert!(bridge.devices().iter().any(|d| d.endpoint_id == remote_a));
    assert!(
        desktop
            .account_sync
            .controller_endpoints()
            .contains(&desktop_ep)
    );
    assert!(
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|tp| tp.peer_endpoint == desktop_ep && !tp.revoked),
        "折叠展示不得移除同账号主控免密白名单中的 V"
    );
    assert_eq!(
        desktop.account_sync.active_account_scope().unwrap().user_id,
        "u-alice"
    );

    // 切换账号 B：列表、更多与信任都只来自 B 的账号范围。
    bridge
        .login_account(&url_b, "bob", "pass-b")
        .expect("login B");
    bridge.sync_account_devices().expect("sync B");
    let devices_b = bridge.devices();
    assert!(
        devices_b.iter().all(|d| d.endpoint_id != remote_a),
        "账号 A 主机不得残留到 B 的列表：{devices_b:?}"
    );
    assert!(
        devices_b
            .iter()
            .any(|d| d.endpoint_id == remote_b && d.name == "Account-B-Host")
    );
    let more_b = bridge.more_devices();
    assert_eq!(more_b.len(), 1, "账号 B 仅展示本机服务 H：{more_b:?}");
    assert!(more_b[0].is_local && more_b[0].endpoint_id == host_ep);
    assert!(more_b.iter().all(
        |item| item.is_local || (item.endpoint_id != host_ep && item.endpoint_id != desktop_ep)
    ));
    assert!(
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .all(|tp| tp.peer_endpoint != remote_a)
    );
    assert!(
        rt_handle
            .block_on(
                desktop
                    .device_repo
                    .list_account_devices(&nndesk_domain::AccountScope::new(&url_a, "u-alice"))
            )
            .expect("list A scope")
            .iter()
            .any(|d| d.endpoint_id == remote_a)
    );
    assert!(
        rt_handle
            .block_on(
                desktop
                    .device_repo
                    .list_account_devices(&nndesk_domain::AccountScope::new(&url_b, "u-bob"))
            )
            .expect("list B scope")
            .iter()
            .all(|d| d.endpoint_id != remote_a && d.endpoint_id != host_ep)
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();
}

#[test]
fn unbound_409_stops_auto_register_and_explicit_rebind_clears_state() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "carol", "pass-c", None)
        .expect("register");
    assert_eq!(
        server.lock().unwrap().register_requests.last().unwrap()["rebind"],
        json!(true)
    );

    // 服务端返回 409 device_unbound 后，后续普通同步不得再 POST register。
    server.lock().unwrap().unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("unbound sync still lists");
    assert!(desktop.account_sync.local_host_unbound());
    let regs_unbound = server.lock().unwrap().register_requests.len();
    bridge.sync_account_devices().expect("second sync");
    assert_eq!(
        server.lock().unwrap().register_requests.len(),
        regs_unbound,
        "被解绑后不得自动重注册"
    );
    assert!(desktop.account_sync.local_host_unbound());

    // 服务端恢复允许绑定后，仅显式 rebind 携带 rebind=true 并清除未绑定状态。
    server.lock().unwrap().unbound_register = false;
    bridge.rebind_local_host().expect("explicit rebind");
    let last_reg = server
        .lock()
        .unwrap()
        .register_requests
        .last()
        .cloned()
        .expect("rebind reg");
    assert_eq!(last_reg["rebind"], json!(true));
    assert!(!desktop.account_sync.local_host_unbound());
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn rename_local_host_authoritative_is_server_first_with_canonical_name() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let self_ep = desktop.endpoint.local_endpoint_id();
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .canonical_patch_name = Some("Canonical-Studio".to_string());
    let patches_before = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .patch_requests
        .len();
    let updated = bridge
        .rename_local_device("Requested-Name".to_string())
        .expect("authoritative rename");
    assert_eq!(updated.device_name, "Canonical-Studio");
    assert_eq!(bridge.settings().device_name, "Canonical-Studio");
    assert_eq!(desktop.cached_settings().device_name, "Canonical-Studio");
    assert_eq!(desktop.host_orchestrator.host_name(), "Canonical-Studio");
    let disk = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load settings");
    assert_eq!(disk.device_name, "Canonical-Studio");
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(guard.patch_requests.len(), patches_before + 1);
        let (ep, body) = guard.patch_requests.last().expect("rename patch");
        assert_eq!(ep, self_ep.as_str());
        assert_eq!(body["name"], json!("Requested-Name"));
    }

    // 普通设置保存只更新本地设置，绝不隐式发送设备名 PATCH。
    let mut draft = bridge.settings();
    let expected_rev = draft.revision;
    draft.device_name = "Local-Save-Only".to_string();
    let saved = bridge
        .save_settings(draft, expected_rev)
        .expect("ordinary save");
    assert_eq!(saved.device_name, "Local-Save-Only");
    let patches_after_save = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .patch_requests
        .len();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .len(),
        patches_after_save,
        "普通设置保存不得触发设备名 PATCH"
    );

    // 服务端失败时本地设置、缓存与被控编排器名称均保持不变。
    server.lock().unwrap_or_else(|p| p.into_inner()).fail_patch = true;
    let before = bridge.settings();
    let err = bridge
        .rename_local_device("Should-Not-Apply".to_string())
        .expect_err("server patch failure must fail");
    assert!(err.contains("模拟补丁失败"), "err={err}");
    assert_eq!(bridge.settings().device_name, before.device_name);
    assert_eq!(bridge.settings().revision, before.revision);
    assert_eq!(desktop.cached_settings().device_name, before.device_name);
    assert_eq!(desktop.host_orchestrator.host_name(), before.device_name);
    let disk_after = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load settings after failure");
    assert_eq!(disk_after.device_name, before.device_name);

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn startup_device_cache_never_leaks_global_or_account_only_rows() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");

    // 1. 未登录启动：只允许显式本地/旧版本地来源，账号隔离行绝不泄漏。
    let dir_signed_out = TempDir::new().expect("dir signed out");
    let layout_signed_out = DataDirLayout::from_root(dir_signed_out.path()).expect("layout");
    let repo =
        SqliteDeviceRepository::open(layout_signed_out.devices_db_path()).expect("open repo");
    let local_ep = EndpointIdentity::parse("1".repeat(64)).expect("local ep");
    let account_ep = EndpointIdentity::parse("2".repeat(64)).expect("account ep");
    let local_dev =
        Device::new("Local-Only", local_ep, DeviceOs::Windows, Utc::now()).expect("local dev");
    let account_only_dev = Device::new("Account-Only", account_ep, DeviceOs::Windows, Utc::now())
        .expect("account dev");
    let local_id = local_dev.id;
    let account_only_id = account_only_dev.id;
    rt_handle.block_on(async {
        repo.save_device(&local_dev).await.expect("save local");
        repo.save_device(&account_only_dev)
            .await
            .expect("save account only");
        repo.set_device_provenance(account_only_id, LocalDeviceProvenance::AccountOnly)
            .await
            .expect("mark account only");
    });
    drop(repo);
    let signed_out = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout_signed_out,
            true,
        ))
        .expect("start signed-out runtime");
    let cached = signed_out.cached_devices();
    assert!(cached.iter().any(|d| d.id == local_id));
    assert!(
        cached.iter().all(|d| d.id != account_only_id),
        "未登录启动缓存不得泄漏账号隔离设备行：{cached:?}"
    );
    rt_handle
        .block_on(signed_out.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown signed-out");

    // 2. Vault 中已有保存会话：启动缓存必须为空，直到 restore_saved_session 完成；
    //    服务端 401 后只回退加载本地来源，不泄漏账号隔离行。
    let dir_saved = TempDir::new().expect("dir saved");
    let layout_saved = DataDirLayout::from_root(dir_saved.path()).expect("layout");
    let repo = SqliteDeviceRepository::open(layout_saved.devices_db_path()).expect("open repo");
    let local_ep2 = EndpointIdentity::parse("3".repeat(64)).expect("local ep2");
    let account_ep2 = EndpointIdentity::parse("4".repeat(64)).expect("account ep2");
    let local_dev2 =
        Device::new("Local-Saved", local_ep2, DeviceOs::Windows, Utc::now()).expect("local dev2");
    let account_dev2 = Device::new("Account-Stale", account_ep2, DeviceOs::Windows, Utc::now())
        .expect("account dev2");
    let local_id2 = local_dev2.id;
    let account_id2 = account_dev2.id;
    rt_handle.block_on(async {
        repo.save_device(&local_dev2).await.expect("save local2");
        repo.save_device(&account_dev2)
            .await
            .expect("save account2");
        repo.set_device_provenance(account_id2, LocalDeviceProvenance::AccountOnly)
            .await
            .expect("mark account2");
    });
    drop(repo);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let listener =
        rt_handle.block_on(async { TcpListener::bind("127.0.0.1:0").await.expect("bind") });
    let port = listener.local_addr().expect("addr").port();
    let server_task = rt_handle.spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept auth me");
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let _ = entered_tx.send(());
        let _ = release_rx.await;
        let body = r#"{"error":{"code":"unauthorized","message":"expired"}}"#;
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    });

    let vault = EncryptedSecretVault::new(
        layout_saved.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout_saved.local_vault_key_path(),
        )),
    );
    let session_json = json!({
        "server_url": format!("http://127.0.0.1:{port}"),
        "username": "alice",
        "token": "saved-token",
        "user_id": "u-alice",
        "relay_url": null
    })
    .to_string();
    rt_handle.block_on(async {
        vault
            .store_secret("nndesk/account/session/v1", session_json.as_bytes())
            .await
            .expect("seed saved session");
    });

    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout_saved,
            true,
        ))
        .expect("start saved-session runtime");
    assert!(
        desktop.cached_devices().is_empty(),
        "存在已保存账号会话时启动缓存必须先为空，不得闪现全局设备表"
    );
    rt_handle
        .block_on(async { tokio::time::timeout(Duration::from_secs(4), entered_rx).await })
        .expect("restore reaches /auth/me")
        .expect("entered signal");
    assert!(desktop.cached_devices().is_empty());
    let _ = release_tx.send(());

    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        let signed_in = desktop.account_sync.snapshot().signed_in;
        let cached = desktop.cached_devices();
        if !signed_in && cached.iter().any(|d| d.id == local_id2) {
            assert!(
                cached.iter().all(|d| d.id != account_id2),
                "401 清理后不得把账号隔离行泄漏到本地列表"
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "等待 401 清理超时");
        std::thread::sleep(Duration::from_millis(20));
    }
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown saved");
    let _ = rt_handle.block_on(server_task);
}

#[test]
fn failed_login_during_initial_sync_leaves_desktop_logged_out() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .fail_register = true;
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    let err = bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect_err("initial register failure must fail login");
    assert!(
        err.message.contains("模拟注册失败"),
        "unexpected error: {err:?}"
    );
    assert!(!desktop.account_sync.snapshot().signed_in);
    assert!(!bridge.account_snapshot().signed_in);
    let stored = rt_handle
        .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
        .expect("load vault");
    assert!(
        stored.is_none(),
        "初始同步失败绝不能把账号会话写入加密 Vault"
    );
    assert!(desktop.cached_devices().is_empty());
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn stale_generation_device_cache_write_is_rejected_after_logout_and_login() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, _server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let scope_a = desktop
        .account_sync
        .active_account_scope()
        .expect("scope A");
    let gen_a = desktop.account_sync.current_session_generation();
    let marker_ep = EndpointIdentity::parse("f".repeat(64)).expect("marker ep");
    let marker = Device::new(
        "Late-Stale-Account",
        marker_ep,
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("marker device");

    bridge.logout_account().expect("logout");
    let scope_out = desktop.account_sync.active_account_scope();
    let gen_out = desktop.account_sync.current_session_generation();
    assert!(scope_out.is_none());
    assert!(gen_out > gen_a);
    let current_version = desktop.devices_data_version();
    assert!(
        !desktop.set_cached_devices_if_matches(
            Some(scope_a.clone()),
            gen_a,
            current_version,
            vec![marker.clone()],
        ),
        "登出后旧账号代次缓存写入必须被拒绝"
    );
    assert!(desktop.cached_devices().is_empty());

    bridge
        .login_account(&url, "alice", "pass-123")
        .expect("login again");
    let scope_b = desktop
        .account_sync
        .active_account_scope()
        .expect("scope B");
    let gen_b = desktop.account_sync.current_session_generation();
    assert!(gen_b > gen_out);
    let current_version = desktop.devices_data_version();
    assert!(!desktop.set_cached_devices_if_matches(
        Some(scope_a),
        gen_a,
        current_version,
        vec![marker.clone()],
    ));
    assert!(!desktop.set_cached_devices_if_matches(
        None,
        gen_out,
        current_version,
        vec![marker.clone()],
    ));
    assert!(desktop.cached_devices().iter().all(|d| d.id != marker.id));
    assert!(desktop.set_cached_devices_if_matches(
        Some(scope_b),
        gen_b,
        current_version,
        vec![marker.clone()],
    ));
    assert!(desktop.cached_devices().iter().any(|d| d.id == marker.id));

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn device_actions_use_account_projection_when_signed_in() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .insert(
            remote_ep.as_str().to_string(),
            json!({
                "endpoint_id": remote_ep.as_str(),
                "name": "Remote-Server",
                "os": "windows",
                "role": "host",
                "favorite": false,
                "wol_mac": null,
                "wol_broadcast": null,
                "wol_port": null,
                "relay_url": null,
                "direct_addrs": [],
                "last_seen_at": "2026-12-05T00:00:00Z",
                "online": false
            }),
        );
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");

    let local_wol =
        WakeOnLanConfig::new(MacAddress::parse("11:22:33:44:55:66").expect("local mac"));
    let mut local_row = Device::new(
        "Local-Row",
        remote_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("local row");
    local_row.favorite = true;
    local_row
        .set_wol(Some(local_wol), Utc::now())
        .expect("set local wol");
    let device_id = local_row.id;
    rt_handle
        .block_on(desktop.device_repo.save_device(&local_row))
        .expect("save local row");

    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let scope = desktop.account_sync.active_account_scope().expect("scope");
    let local_row_after = rt_handle
        .block_on(desktop.device_repo.get_device(device_id))
        .expect("query local")
        .expect("local row preserved");
    assert!(local_row_after.favorite);
    assert_eq!(local_row_after.wol.as_ref().map(|w| w.port), Some(9));
    let account_view = rt_handle
        .block_on(desktop.device_repo.get_account_device(&scope, device_id))
        .expect("query account")
        .expect("account row exists");
    assert_eq!(account_view.name, "Remote-Server");
    assert!(!account_view.favorite);
    assert!(account_view.wol.is_none());

    // 账号投影无 WoL：绝不能回退读取本地行的 WoL 发出魔术包。
    let wake_err = bridge
        .wake_device(device_id)
        .expect_err("account device without WoL must fail");
    assert!(
        wake_err.contains("WoL") || wake_err.contains("MAC"),
        "err={wake_err}"
    );

    // 收藏切换必须基于账号投影值 false -> true，而非本地行的 true -> false。
    let toggled = bridge.toggle_favorite(device_id).expect("toggle favorite");
    assert!(toggled.favorite);
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        let (ep, body) = guard.patch_requests.last().expect("favorite patch");
        assert_eq!(ep, remote_ep.as_str());
        assert_eq!(body, &json!({ "favorite": true }));
    }

    // WoL 配置走账号 PATCH，且使用账号投影目标而非本地行旧配置。
    let mut account_wol =
        WakeOnLanConfig::new(MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("account mac"));
    account_wol.port = 7;
    let configured = bridge
        .configure_device_wol(
            device_id,
            Some(account_wol),
            bridge.account_snapshot().device_action_context(),
        )
        .expect("configure account wol");
    assert_eq!(configured.wol.as_ref().map(|w| w.port), Some(7));
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        let (ep, body) = guard.patch_requests.last().expect("wol patch");
        assert_eq!(ep, remote_ep.as_str());
        assert_eq!(body["wol_mac"], json!("AA:BB:CC:DD:EE:FF"));
        assert_eq!(body["wol_broadcast"], json!("255.255.255.255"));
        assert_eq!(body["wol_port"], json!(7));
    }
    let local_row_still = rt_handle
        .block_on(desktop.device_repo.get_device(device_id))
        .expect("query local again")
        .expect("local row still present");
    assert_eq!(
        local_row_still.wol.as_ref().map(|w| w.port),
        Some(9),
        "账号 WoL 变更不得把本地设备行旧配置覆盖或删除"
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn recent_quick_assist_favorite_toggle_uses_account_scope_value() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server, &remote_ep, "Remote-Account-Host");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();

    let local_row = Device::new(
        "Local-View",
        remote_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("local row");
    assert!(!local_row.favorite);
    let local_row_id = local_row.id;
    rt_handle
        .block_on(desktop.device_repo.save_device(&local_row))
        .expect("save local row");

    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let scope = desktop.account_sync.active_account_scope().expect("scope");
    let account_view = rt_handle
        .block_on(desktop.device_repo.get_account_device(&scope, local_row_id))
        .expect("query account device")
        .expect("account row exists");
    assert!(account_view.favorite, "服务端账号行初始应为已收藏");

    // 本地行 favorite=false、账号行 favorite=true：切换必须发送 false，绝不能读全局本地行。
    let toggled = bridge
        .toggle_recent_target_favorite(remote_ep.as_str())
        .expect("toggle recent favorite")
        .expect("device returned");
    assert!(!toggled.favorite);
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        let (ep, body) = guard.patch_requests.last().expect("favorite patch");
        assert_eq!(ep, remote_ep.as_str());
        assert_eq!(body, &json!({ "favorite": false }));
    }
    let local_row_after = rt_handle
        .block_on(desktop.device_repo.get_device(local_row_id))
        .expect("query local row")
        .expect("local row retained");
    assert!(
        !local_row_after.favorite,
        "本地行收藏状态不应被账号切换污染"
    );

    // Issue #88：账号已登录时允许星标保存外部非同账号设备为 ExplicitLocal，但严禁向服务端发起跨账号 PATCH 或混入账号信任。
    let outside_ep = EndpointIdentity::parse("9".repeat(64)).expect("outside ep");
    let outside_row = Device::new(
        "Outside-Local",
        outside_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("outside row");
    let outside_id = outside_row.id;
    let patch_count_before = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .patch_requests
        .len();
    rt_handle
        .block_on(desktop.device_repo.save_device(&outside_row))
        .expect("save outside local row");
    let outside_saved = bridge
        .toggle_recent_target_favorite(outside_ep.as_str())
        .expect("signed-in explicit local star must succeed")
        .expect("device returned");
    assert!(outside_saved.favorite);
    assert_eq!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .len(),
        patch_count_before,
        "收藏外部非同账号设备不得向云端发送跨账号 PATCH"
    );
    assert!(
        !rt_handle
            .block_on(
                desktop
                    .device_repo
                    .is_device_in_account_scope(&scope, &outside_ep)
            )
            .expect("check account scope"),
        "外部收藏设备不得混入云端同账号信任范围"
    );
    let outside_after = rt_handle
        .block_on(desktop.device_repo.get_device(outside_id))
        .expect("query outside row")
        .expect("outside row retained");
    assert!(outside_after.favorite);

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn stale_same_account_refresh_rejected_after_devices_data_version_advances() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server, &remote_ep, "Remote-Versioned");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let remote = bridge
        .devices()
        .into_iter()
        .find(|d| d.endpoint_id == remote_ep)
        .expect("remote visible");
    let scope = desktop.account_sync.active_account_scope().expect("scope");
    let generation = desktop.account_sync.current_session_generation();
    let read_version = desktop.devices_data_version();

    let toggled = bridge.toggle_favorite(remote.id).expect("toggle favorite");
    assert!(!toggled.favorite);
    let after_version = desktop.devices_data_version();
    assert!(
        after_version > read_version,
        "确认收藏变更必须推进 devices_data_version：before={read_version}, after={after_version}"
    );

    let stale_ep = EndpointIdentity::parse("f".repeat(64)).expect("stale ep");
    let stale_device = Device::new(
        "Stale-Refresh-Snapshot",
        stale_ep,
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("stale device");
    assert!(
        !desktop.set_cached_devices_if_matches(
            Some(scope.clone()),
            generation,
            read_version,
            vec![stale_device.clone()],
        ),
        "同一账号下旧数据修订号的后台刷新必须被拒绝"
    );
    assert!(
        desktop
            .cached_devices()
            .iter()
            .all(|d| d.id != stale_device.id)
    );
    assert!(
        desktop
            .cached_devices()
            .iter()
            .find(|d| d.id == remote.id)
            .is_some_and(|d| !d.favorite)
    );

    // 无条件提交同样推进修订号，使此前捕获的刷新版本立即过期。
    let before_direct = desktop.devices_data_version();
    desktop.set_cached_devices(desktop.cached_devices());
    assert!(desktop.devices_data_version() > before_direct);
    assert!(!desktop.set_cached_devices_if_matches(
        Some(scope),
        generation,
        after_version,
        vec![stale_device],
    ));

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn queued_local_rename_after_logout_returns_error_without_touching_local_settings() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let before = bridge.settings();
    let disk_before = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load initial disk settings");
    let patches_before = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .patch_requests
        .len();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    server.lock().unwrap_or_else(|p| p.into_inner()).list_gate =
        Some((entered_tx, Arc::clone(&release)));

    let bridge_sync = Arc::clone(&bridge);
    let sync_handle = std::thread::spawn(move || bridge_sync.sync_account_devices());
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("等待在途同步到达设备列表请求超时")
            .expect("list gate signal");
    });

    let bridge_rename = Arc::clone(&bridge);
    let rename_handle =
        std::thread::spawn(move || bridge_rename.rename_local_device("Queued-Rename".to_string()));
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !rename_handle.is_finished(),
        "改名应排队等待在途同步释放 sync_lock"
    );

    bridge.logout_account().expect("logout while rename queued");
    release.notify_one();
    let _ = sync_handle.join().expect("sync thread join");
    let rename_res = rename_handle.join().expect("rename thread join");
    let err = rename_res.expect_err("logout 后排队改名必须失败");
    assert!(err.contains("账号会话已切换"), "err={err}");

    let after = bridge.settings();
    assert_eq!(after.device_name, before.device_name);
    assert_eq!(after.revision, before.revision);
    assert_eq!(desktop.cached_settings().device_name, before.device_name);
    assert_eq!(desktop.host_orchestrator.host_name(), before.device_name);
    let disk = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk settings");
    assert_eq!(disk.device_name, disk_before.device_name);
    assert_eq!(disk.revision, disk_before.revision);
    assert_eq!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .len(),
        patches_before,
        "登出后旧改名不得再向服务端发送 PATCH"
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn queued_local_rename_after_account_switch_returns_error_without_touching_new_account() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url_a, "alice", "pass-123", None)
        .expect("register A");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    server_a.lock().unwrap_or_else(|p| p.into_inner()).list_gate =
        Some((entered_tx, Arc::clone(&release)));

    let bridge_sync = Arc::clone(&bridge);
    let sync_handle = std::thread::spawn(move || bridge_sync.sync_account_devices());
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("等待账号 A 在途同步到达列表请求超时")
            .expect("list gate signal");
    });

    let bridge_rename = Arc::clone(&bridge);
    let rename_handle =
        std::thread::spawn(move || bridge_rename.rename_local_device("Queued-Rename".to_string()));
    std::thread::sleep(Duration::from_millis(120));
    assert!(!rename_handle.is_finished(), "改名应排队等待在途同步");

    let bridge_login = Arc::clone(&bridge);
    let url_b_for_thread = url_b.clone();
    let login_handle =
        std::thread::spawn(move || bridge_login.login_account(&url_b_for_thread, "bob", "pass-b"));
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        if desktop
            .account_sync
            .active_account_scope()
            .is_some_and(|scope| scope.user_id == "u-bob")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等待新账号 B 会话提交超时"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    release.notify_one();
    let _ = sync_handle.join().expect("sync thread join");
    let login_res = login_handle
        .join()
        .expect("login thread join")
        .expect("newer login B should succeed");
    assert!(login_res.signed_in);
    let rename_res = rename_handle.join().expect("rename thread join");
    let err = rename_res.expect_err("账号切换后旧排队改名必须失败");
    assert!(err.contains("账号会话已切换"), "err={err}");

    assert!(
        server_a
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .is_empty(),
        "旧账号不得收到排队改名 PATCH"
    );
    assert!(
        server_b
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .is_empty(),
        "新账号不得收到旧排队改名 PATCH"
    );
    let settings_b = bridge.settings();
    assert_ne!(settings_b.device_name, "Queued-Rename");
    let disk_b = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load B settings");
    assert_ne!(disk_b.device_name, "Queued-Rename");
    assert_eq!(disk_b.revision, settings_b.revision);
    assert_eq!(
        desktop.cached_settings().device_name,
        settings_b.device_name
    );
    assert_eq!(
        desktop.host_orchestrator.host_name(),
        settings_b.device_name
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();
}

#[test]
fn slow_login_superseded_by_logout_is_discarded_before_any_writes() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .users
        .insert("alice".to_string(), "pass-123".to_string());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    server.lock().unwrap_or_else(|p| p.into_inner()).login_gate =
        Some((entered_tx, Arc::clone(&release)));

    let bridge_login = Arc::clone(&bridge);
    let url_for_thread = url.clone();
    let login_handle = std::thread::spawn(move || {
        bridge_login.login_account(&url_for_thread, "alice", "pass-123")
    });
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("等待慢登录请求到达超时")
            .expect("login gate signal");
    });

    bridge.logout_account().expect("logout while login pending");
    release.notify_one();
    let login_res = login_handle.join().expect("login thread join");
    let err = login_res.expect_err("被登出替代的慢登录必须失败");
    assert!(err.contains("账号会话已被替代"), "err={err}");

    assert!(!desktop.account_sync.snapshot().signed_in);
    assert!(
        rt_handle
            .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
            .expect("load vault")
            .is_none(),
        "被替代的登录不得写入 Vault"
    );
    assert!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .register_requests
            .is_empty(),
        "被替代的登录不得发送设备注册请求"
    );
    let scope_alice = nndesk_domain::AccountScope::new(&url, "u-alice");
    assert!(
        rt_handle
            .block_on(desktop.device_repo.list_account_devices(&scope_alice))
            .expect("list alice account devices")
            .is_empty(),
        "被替代的登录不得写入账号设备关联"
    );
    assert!(desktop.cached_devices().is_empty());

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn slow_login_superseded_by_newer_login_is_discarded_before_any_writes() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .users
            .insert("alice".to_string(), "pass-123".to_string());
        guard
            .users
            .insert("bob".to_string(), "pass-456".to_string());
    }
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    server.lock().unwrap_or_else(|p| p.into_inner()).login_gate =
        Some((entered_tx, Arc::clone(&release)));

    let bridge_login = Arc::clone(&bridge);
    let url_for_thread = url.clone();
    let slow_login = std::thread::spawn(move || {
        bridge_login.login_account(&url_for_thread, "alice", "pass-123")
    });
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("等待慢登录请求到达超时")
            .expect("login gate signal");
    });

    let newer = bridge
        .login_account(&url, "bob", "pass-456")
        .expect("newer login B should succeed");
    assert!(newer.signed_in);
    let regs_after_b = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    assert_eq!(regs_after_b, 1, "只有新登录 B 应执行设备注册");

    release.notify_one();
    let slow_res = slow_login.join().expect("slow login thread join");
    let err = slow_res.expect_err("被新登录替代的慢登录必须失败");
    assert!(err.contains("账号会话已被替代"), "err={err}");
    assert_eq!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .register_requests
            .len(),
        regs_after_b,
        "被替代的慢登录不得再触发设备注册"
    );

    assert!(desktop.account_sync.snapshot().signed_in);
    assert_eq!(
        desktop
            .account_sync
            .active_account_scope()
            .expect("active scope")
            .user_id,
        "u-bob"
    );
    let raw = rt_handle
        .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
        .expect("load vault")
        .expect("vault session present");
    let stored: Value = serde_json::from_slice(&raw).expect("parse stored session");
    assert_eq!(stored["username"], json!("bob"));
    let scope_alice = nndesk_domain::AccountScope::new(&url, "u-alice");
    assert!(
        rt_handle
            .block_on(desktop.device_repo.list_account_devices(&scope_alice))
            .expect("list alice account devices")
            .is_empty(),
        "被替代的慢登录不得写入 alice 的账号设备关联"
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[cfg(windows)]
fn test_service_snapshot(
    host_ep: &EndpointIdentity,
    binding: Option<nndesk_infrastructure::HostCloudBindingStateDto>,
) -> HostServiceSnapshot {
    HostServiceSnapshot {
        config_revision: None,
        endpoint_id: host_ep.clone(),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Service-Host".to_string(),
        current_pin: "123456".to_string(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
        local_host_binding_state: binding,
    }
}

#[cfg(windows)]
fn spawn_service_pipe_responder<F>(
    pipe_name: String,
    handler: F,
) -> (
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(
            nndesk_infrastructure::HostServiceRequest,
        ) -> Option<nndesk_infrastructure::HostServiceResponse>
        + Send
        + Sync
        + 'static,
{
    use nndesk_infrastructure::{
        HostServiceRequest, create_host_control_pipe_server, read_host_ipc_frame,
        verify_host_control_pipe_client, write_host_ipc_frame,
    };
    use tokio_util::sync::CancellationToken;

    let cancel = CancellationToken::new();
    let cancel_loop = cancel.clone();
    let handler = Arc::new(handler);
    let first_server =
        create_host_control_pipe_server(&pipe_name, true).expect("create test pipe server");
    let join = tokio::spawn(async move {
        let mut pending_server = Some(first_server);
        loop {
            if cancel_loop.is_cancelled() {
                break;
            }
            let mut server = match pending_server.take() {
                Some(server) => server,
                None => match create_host_control_pipe_server(&pipe_name, false) {
                    Ok(server) => server,
                    Err(_) => {
                        tokio::task::yield_now().await;
                        continue;
                    }
                },
            };
            tokio::select! {
                _ = cancel_loop.cancelled() => break,
                result = server.connect() => {
                    if result.is_err() {
                        continue;
                    }
                }
            }
            if verify_host_control_pipe_client(&server, true).is_err() {
                continue;
            }
            let Ok(Some(request)) = read_host_ipc_frame::<_, HostServiceRequest>(&mut server).await
            else {
                continue;
            };
            let handler = Arc::clone(&handler);
            if let Some(response) = handler(request) {
                let _ = write_host_ipc_frame(&mut server, &response).await;
            }
        }
    });
    (cancel, join)
}

/// 委派外部重绑必须验证 H；普通 Controller 登录不要求 H 已存在。
#[cfg(windows)]
#[test]
fn delegated_rebind_requires_service_confirmed_bound_snapshot() {
    use nndesk_infrastructure::{
        HostCloudBindingStateDto, HostServiceRequest, HostServiceResponse,
    };

    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let pipe_name = format!(r"\\.\pipe\nndesk-test-delegated-rebind-{}", Uuid::new_v4());
    let binding_state = Arc::new(Mutex::new(None::<HostCloudBindingStateDto>));
    let binding_for_handler = Arc::clone(&binding_state);
    let host_ep_for_handler = host_ep.clone();
    let (cancel, pipe_join) = rt_handle.block_on(async {
        spawn_service_pipe_responder(pipe_name.clone(), move |request| {
            let binding = *binding_for_handler
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match request {
                HostServiceRequest::RebindLocalHost { .. }
                | HostServiceRequest::GetSnapshot
                | HostServiceRequest::UpdateConfig(_) => Some(HostServiceResponse::Snapshot(
                    Box::new(test_service_snapshot(&host_ep_for_handler, binding)),
                )),
                _ => Some(HostServiceResponse::Ok),
            }
        })
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        rt_handle.handle().clone(),
        test_service_snapshot(&host_ep, None),
        tx,
    );
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start_with_service_host(
            rt_handle.handle().clone(),
            layout,
            true,
            Some(client),
        ))
        .expect("desktop delegated");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register delegated account");
    let regs_before = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();

    *binding_state.lock().unwrap_or_else(|p| p.into_inner()) = None;
    let err = bridge
        .rebind_local_host()
        .expect_err("None binding state must be rejected");
    assert!(
        err.contains("尚未确认") || err.contains("绑定"),
        "err={err}"
    );

    *binding_state.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(HostCloudBindingStateDto::Unbound);
    let err = bridge
        .rebind_local_host()
        .expect_err("Unbound binding state must be rejected");
    assert!(
        err.contains("尚未确认") || err.contains("绑定"),
        "err={err}"
    );
    assert_eq!(
        server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .register_requests
            .len(),
        regs_before,
        "未确认 Bound 前不得继续桌面注册同步"
    );

    *binding_state.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(HostCloudBindingStateDto::Bound);
    let missing_host_err = bridge
        .rebind_local_host()
        .expect_err("authoritative list without H must reject delegated rebind");
    assert!(
        missing_host_err.contains("权威设备清单未包含本机主机"),
        "err={missing_host_err}"
    );
    assert!(desktop.account_sync.local_host_unbound());

    // 普通登录此前已在缺少 H 时成功；仅外部重绑确认补入 H 后才允许转为 Bound。
    insert_host(&server, &host_ep, "Service-Host");
    bridge
        .rebind_local_host()
        .expect("Bound snapshot with authoritative H must be accepted");

    cancel.cancel();
    let _ =
        rt_handle.block_on(async { tokio::time::timeout(Duration::from_secs(2), pipe_join).await });
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn queued_recent_quick_assist_favorite_after_account_switch_has_no_patch() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server_a, &remote_ep, "Remote-Account-A");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url_a, "alice", "pass-123", None)
        .expect("register A");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    server_a.lock().unwrap_or_else(|p| p.into_inner()).list_gate =
        Some((entered_tx, Arc::clone(&release)));
    let bridge_sync = Arc::clone(&bridge);
    let sync_handle = std::thread::spawn(move || {
        let _ = bridge_sync.sync_account_devices();
    });
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("等待账号 A 在途同步到达列表请求超时")
            .expect("list gate signal");
    });

    let bridge_toggle = Arc::clone(&bridge);
    let target = remote_ep.as_str().to_string();
    let toggle_handle =
        std::thread::spawn(move || bridge_toggle.toggle_recent_target_favorite(&target));
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !toggle_handle.is_finished(),
        "最近连接星标切换应排队等待在途同步释放 sync_lock"
    );

    let bridge_login = Arc::clone(&bridge);
    let url_b_for_thread = url_b.clone();
    let login_handle =
        std::thread::spawn(move || bridge_login.login_account(&url_b_for_thread, "bob", "pass-b"));
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        if desktop
            .account_sync
            .active_account_scope()
            .is_some_and(|scope| scope.user_id == "u-bob")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等待新账号 B 会话提交超时"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    release.notify_one();
    sync_handle.join().expect("sync thread join");
    let err = toggle_handle
        .join()
        .expect("toggle thread join")
        .expect_err("账号切换后排队星标切换必须失败");
    assert!(err.contains("账号会话已切换"), "err={err}");
    let login_res = login_handle
        .join()
        .expect("login thread join")
        .expect("newer login B should succeed");
    assert!(login_res.signed_in);
    assert!(
        server_a
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .is_empty(),
        "旧账号 A 不得收到排队收藏 PATCH"
    );
    assert!(
        server_b
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patch_requests
            .is_empty(),
        "新账号 B 不得收到旧账号计算的收藏 PATCH"
    );

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();
}

#[test]
fn login_list_failure_leaves_settings_vault_session_devices_and_server_state_untouched() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    insert_host(&server, &remote_ep, "Existing-Remote");
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard.fail_list = true;
        guard.unbound_register = true;
        guard.register_name_override = Some("Should-Not-Apply".to_string());
    }
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    let initial = bridge.settings();
    let mut draft = initial.clone();
    draft.device_name = "Local-Before".to_string();
    bridge
        .save_settings(draft, initial.revision)
        .expect("save local name");
    let before = bridge.settings();
    let disk_before = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk before");
    let host_name_before = desktop.host_orchestrator.host_name();
    let local_ep = desktop.endpoint.local_endpoint_id();

    let err = bridge
        .login_account(&url, "alice", "pass-123")
        .expect_err("list_devices 500 必须中止初始登录");
    assert!(err.contains("模拟列表失败"), "err={err}");
    assert!(!desktop.account_sync.snapshot().signed_in);
    assert!(!bridge.account_snapshot().signed_in);
    assert!(
        rt_handle
            .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
            .expect("load vault")
            .is_none(),
        "列表失败不得留下 Vault 账号会话"
    );
    let scope = nndesk_domain::AccountScope::new(&url, "u-alice");
    assert!(
        rt_handle
            .block_on(desktop.device_repo.list_account_devices(&scope))
            .expect("list account devices")
            .is_empty(),
        "列表失败不得写入账号设备关联"
    );
    assert!(desktop.cached_devices().is_empty());
    let after = bridge.settings();
    assert_eq!(after.device_name, before.device_name);
    assert_eq!(after.revision, before.revision);
    assert_eq!(desktop.cached_settings().device_name, before.device_name);
    let disk_after = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk after");
    assert_eq!(disk_after.device_name, disk_before.device_name);
    assert_eq!(disk_after.revision, disk_before.revision);
    assert_eq!(desktop.host_orchestrator.host_name(), host_name_before);
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            guard.register_requests.is_empty(),
            "list_devices 失败时不得发送 register(rebind=true)"
        );
        assert!(guard.unbound_register, "服务端解绑墓碑状态必须保持不变");
        assert!(guard.devices.contains_key(remote_ep.as_str()));
        assert!(!guard.devices.contains_key(local_ep.as_str()));
    }

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

/// 畸形名称对账失败时不得应用注册新名称；清单保留目标 Host 以隔离该断言。
#[test]
fn login_register_new_name_not_applied_when_reconcile_fails() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let bad_host = json!({
        "endpoint_id": "d".repeat(64),
        "name": "x".repeat(65),
        "os": "windows",
        "role": "host",
        "favorite": false,
        "wol_mac": null,
        "wol_broadcast": null,
        "wol_port": null,
        "relay_url": null,
        "direct_addrs": [],
        "last_seen_at": "2026-12-05T00:00:00Z",
        "online": true
    });
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard.register_name_override = Some("Server-Returned-New-Name".to_string());
    }
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let local_ep = desktop.endpoint.local_endpoint_id();
    let authoritative_devices = vec![
        json!({
            "endpoint_id": local_ep.as_str(),
            "name": "Local-Host",
            "os": "windows",
            "role": "host",
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "wol_port": null,
            "relay_url": null,
            "direct_addrs": [],
            "last_seen_at": "2026-12-05T00:00:00Z",
            "online": true
        }),
        bad_host,
    ];
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices_override = Some(authoritative_devices);
    let bridge = desktop.ui_bridge();
    let initial = bridge.settings();
    let mut draft = initial.clone();
    draft.device_name = "Local-Before-Reconcile".to_string();
    bridge
        .save_settings(draft, initial.revision)
        .expect("save local name");
    let before = bridge.settings();
    let disk_before = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk before");
    let host_name_before = desktop.host_orchestrator.host_name();

    let err = bridge
        .login_account(&url, "alice", "pass-123")
        .expect_err("对账失败必须中止初始登录");
    assert!(
        err.contains("原子对账") || err.contains("设备名称"),
        "err={err}"
    );
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(guard.register_requests.len(), 1);
        assert_eq!(guard.register_requests[0]["rebind"], json!(true));
    }
    assert!(!desktop.account_sync.snapshot().signed_in);
    assert!(!bridge.account_snapshot().signed_in);
    assert!(
        rt_handle
            .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
            .expect("load vault")
            .is_none()
    );
    let scope = nndesk_domain::AccountScope::new(&url, "u-alice");
    assert!(
        rt_handle
            .block_on(desktop.device_repo.list_account_devices(&scope))
            .expect("list account devices")
            .is_empty()
    );
    assert!(desktop.cached_devices().is_empty());
    let after = bridge.settings();
    assert_eq!(after.device_name, before.device_name);
    assert_eq!(after.revision, before.revision);
    assert_ne!(after.device_name, "Server-Returned-New-Name");
    assert_eq!(desktop.cached_settings().device_name, before.device_name);
    let disk_after = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk after");
    assert_eq!(disk_after.device_name, disk_before.device_name);
    assert_eq!(disk_after.revision, disk_before.revision);
    assert_eq!(desktop.host_orchestrator.host_name(), host_name_before);

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn newer_post_register_list_host_name_wins_over_register_response() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    let initial = bridge.settings();
    let mut draft = initial.clone();
    draft.device_name = "Local-Before-List".to_string();
    bridge
        .save_settings(draft, initial.revision)
        .expect("save local name");
    let local_ep = desktop.endpoint.local_endpoint_id();
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard.devices_override = Some(vec![json!({
            "endpoint_id": local_ep.as_str(),
            "name": "Newer-List-Name",
            "os": "windows",
            "role": "host",
            "favorite": false,
            "wol_mac": null,
            "wol_broadcast": null,
            "wol_port": null,
            "relay_url": null,
            "direct_addrs": [],
            "last_seen_at": "2026-12-05T00:00:00Z",
            "online": true
        })]);
        guard.register_name_override = Some("Older-Register-Name".to_string());
    }

    bridge
        .login_account(&url, "alice", "pass-123")
        .expect("login with newer list name");
    assert!(desktop.account_sync.snapshot().signed_in);
    assert_eq!(bridge.settings().device_name, "Newer-List-Name");
    assert_eq!(desktop.cached_settings().device_name, "Newer-List-Name");
    let disk = rt_handle
        .block_on(desktop.settings_store.load())
        .expect("load disk settings");
    assert_eq!(disk.device_name, "Newer-List-Name");
    {
        let guard = server.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(guard.register_requests.len(), 1);
        assert_eq!(guard.register_requests[0]["rebind"], json!(true));
        assert_eq!(
            guard
                .devices
                .get(local_ep.as_str())
                .expect("registered host")["name"],
            json!("Older-Register-Name"),
            "注册响应仍应保留旧名称，以验证清单更新名称未被回退"
        );
    }

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[cfg(windows)]
#[test]
fn delegated_rebind_rejects_when_session_generation_changes_during_ipc() {
    use nndesk_infrastructure::{
        HostCloudBindingStateDto, HostServiceRequest, HostServiceResponse,
    };

    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url_a, _server_a, task_a) = rt_handle.block_on(spawn_sync_mock());
    let (url_b, server_b, task_b) = rt_handle.block_on(spawn_sync_mock());
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-delegated-rebind-race-{}",
        Uuid::new_v4()
    );
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(Mutex::new(release_rx));
    let host_ep_for_handler = host_ep.clone();
    let (cancel, pipe_join) = rt_handle.block_on(async {
        spawn_service_pipe_responder(pipe_name.clone(), move |request| match request {
            HostServiceRequest::RebindLocalHost { .. } => {
                if let Some(tx) = entered_tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = tx.send(());
                }
                tokio::task::block_in_place(|| {
                    let rx = release_rx.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                });
                Some(HostServiceResponse::Snapshot(Box::new(
                    test_service_snapshot(
                        &host_ep_for_handler,
                        Some(HostCloudBindingStateDto::Bound),
                    ),
                )))
            }
            HostServiceRequest::GetSnapshot | HostServiceRequest::UpdateConfig(_) => Some(
                HostServiceResponse::Snapshot(Box::new(test_service_snapshot(
                    &host_ep_for_handler,
                    Some(HostCloudBindingStateDto::Bound),
                ))),
            ),
            _ => Some(HostServiceResponse::Ok),
        })
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        rt_handle.handle().clone(),
        test_service_snapshot(&host_ep, Some(HostCloudBindingStateDto::Bound)),
        tx,
    );
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start_with_service_host(
            rt_handle.handle().clone(),
            layout,
            true,
            Some(client),
        ))
        .expect("desktop delegated");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url_a, "alice", "pass-123", None)
        .expect("register delegated account A");

    let bridge_rebind = Arc::clone(&bridge);
    let rebind_handle = std::thread::spawn(move || bridge_rebind.rebind_local_host());
    entered_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("等待系统服务收到重绑定 IPC 超时");

    let login_b = bridge
        .login_account(&url_b, "bob", "pass-b")
        .expect("login B during pending rebind IPC");
    assert!(login_b.signed_in);
    let regs_b_before_release = server_b
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    release_tx.send(()).expect("release rebind IPC");
    let err = rebind_handle
        .join()
        .expect("rebind thread join")
        .expect_err("会话代次变化后重绑定必须失败");
    assert!(
        err.contains("账号会话已切换") && err.contains("重绑定已取消"),
        "err={err}"
    );
    assert_eq!(
        server_b
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .register_requests
            .len(),
        regs_b_before_release,
        "已取消的重绑定不得继续触发桌面同步注册"
    );
    assert_eq!(
        desktop
            .account_sync
            .active_account_scope()
            .expect("active scope")
            .user_id,
        "u-bob"
    );

    cancel.cancel();
    let _ =
        rt_handle.block_on(async { tokio::time::timeout(Duration::from_secs(2), pipe_join).await });
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task_a.abort();
    task_b.abort();
}
