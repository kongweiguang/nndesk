//! 同账号受信任设备显式接管状态机、前向兼容与安全信任边界回归测试（Issue #74）。

#[allow(dead_code)]
#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier,
    FEAT_SAME_ACCOUNT_TAKEOVER, HostSessionConfig, HostSessionOrchestrator, ShutdownDeadline,
    ViewerConnectOptions, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SAME_ACCOUNT_HOST_TRUST_LABEL,
    SAME_ACCOUNT_MOBILE_TRUST_LABEL, StreamProfile, TrustRecord, VirtualDisplayMode,
};

use crate::{
    reconnect_harness::{NoopInjector, SpyVirtualDisplayPort, endpoint_id, physical_display},
    support::MemoryPeerTransport,
};

struct OneShotEndpoint {
    local_id: EndpointIdentity,
    slot: Mutex<Option<Box<dyn PeerTransport>>>,
}

#[async_trait::async_trait]
impl TransportEndpoint for OneShotEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    async fn connect(
        &self,
        _target: PeerAddress,
        _deadline: std::time::Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        self.slot
            .lock()
            .expect("endpoint slot")
            .take()
            .ok_or_else(|| AppError::Transport("测试端点仅支持单次拨号".to_owned()))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport("OneShotEndpoint 不支持 accept".into()))
    }

    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }

    async fn shutdown(&self, _deadline: std::time::Instant) -> Result<(), AppError> {
        Ok(())
    }
}

fn build_host_with_policy(
    policy: AccessPolicy,
    vdd: Arc<SpyVirtualDisplayPort>,
) -> Arc<HostSessionOrchestrator> {
    let mut caps = CodecCapabilities::baseline();
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2400;
    caps.max_fps = 144;
    Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "home-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(vdd),
        )
        .expect("build host")
        .with_interactive_desktop(|| true),
    )
}

fn trusted_record(peer: EndpointIdentity, label: &str) -> TrustRecord {
    TrustRecord {
        peer_endpoint: peer,
        display_name: label.to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: false,
    }
}

fn make_connect_request(
    host_id: EndpointIdentity,
    client_name: &str,
    auth_method: AuthMethod,
    credential: Vec<u8>,
) -> ViewerConnectRequest {
    ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method,
        credential,
        capabilities: CodecCapabilities::baseline(),
        client_name: client_name.to_owned(),
        client_os: DeviceOs::Windows,
    }
}

async fn connect_viewer(
    host: &Arc<HostSessionOrchestrator>,
    viewer_id: EndpointIdentity,
    host_id: EndpointIdentity,
    req: ViewerConnectRequest,
    options: ViewerConnectOptions,
) -> (
    ViewerSessionOrchestrator,
    Result<nndesk_application::ViewerSessionSnapshot, AppError>,
    Result<nndesk_application::HostSessionRecord, AppError>,
) {
    let (viewer_transport, host_transport) =
        MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let host_clone = Arc::clone(host);
    let host_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(Box::new(host_transport), Utc::now(), deadline)
            .await
    });
    let ep: Arc<dyn TransportEndpoint> = Arc::new(OneShotEndpoint {
        local_id: viewer_id,
        slot: Mutex::new(Some(Box::new(viewer_transport))),
    });
    let viewer = ViewerSessionOrchestrator::new(
        ep,
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orchestrator");
    let viewer_res = viewer.connect_with_options(req, options, deadline).await;
    let host_res = host_task.await.expect("host join");
    (viewer, viewer_res, host_res)
}

/// 回归验证（Issue #74 核心闭环）：
/// 1. 同账号设备 A 建链后经标准 `PeerCapabilitiesExt` 宣告 `FEAT_SAME_ACCOUNT_TAKEOVER` 并开启独占虚拟屏；
/// 2. 同账号设备 B 常规建链（不发额外握手前扩展帧）收到 `SessionTakeoverConflict(takeover_allowed=true)` 且设备 A 不受影响；
/// 3. 设备 B 显式携带 `force_takeover=true` 后，被控端先释放/还原设备 A 的独占虚拟屏、向设备 A 下发 `SessionTakenOver` 并优雅关闭，设备 B 顺利接管。
#[tokio::test]
async fn same_account_takeover_evicts_exclusive_holder_restores_vdd_and_notifies_old_peer()
-> Result<(), AppError> {
    let peer_a = endpoint_id("same_account_pc_a");
    let peer_b = endpoint_id("same_account_phone_b");
    let host_id = endpoint_id("home_host");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_a.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));
    policy.upsert_trust(trusted_record(
        peer_b.clone(),
        SAME_ACCOUNT_MOBILE_TRUST_LABEL,
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));

    // 1. 设备 A 建链，握手后宣告 FEAT_SAME_ACCOUNT_TAKEOVER 并开启独占超级屏。
    let (viewer_a, viewer_a_res, host_a_res) = connect_viewer(
        &host,
        peer_a.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Office-PC",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    viewer_a_res?;
    let rec_a = host_a_res?;
    assert!(rec_a.is_same_account_trusted);

    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::PeerCapabilitiesExt {
            feature_bits: nndesk_protocol::KNOWN_FEATURE_BITS | FEAT_SAME_ACCOUNT_TAKEOVER,
            hw_encode: false,
            capture_backend: String::new(),
        },
        &mut injector,
    )?;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;
    assert_eq!(vdd.active_specs().len(), 1);

    // 2. 同账号设备 B 未携带接管确认：收到结构化 SessionTakeoverConflict，且设备 A 完好无损。
    let (viewer_b_probe, viewer_b_probe_res, host_b_probe_res) = connect_viewer(
        &host,
        peer_b.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "My-Phone",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    assert!(matches!(viewer_b_probe_res, Err(AppError::Conflict(_))));
    assert!(matches!(host_b_probe_res, Err(AppError::Conflict(_))));
    let conflict = viewer_b_probe
        .last_takeover_conflict()
        .expect("viewer must receive structured SessionTakeoverConflict");
    assert_eq!(conflict.holder_name, "Office-PC");
    assert!(conflict.takeover_allowed);
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);

    // 3. 同账号设备 B 显式确认接管：释放设备 A 的独占虚拟屏、向设备 A 下发 SessionTakenOver、设备 B 成为唯一活跃会话。
    let (_viewer_b, viewer_b_res, host_b_res) = connect_viewer(
        &host,
        peer_b.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "My-Phone",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    viewer_b_res?;
    let rec_b = host_b_res?;
    assert_eq!(rec_b.peer_endpoint, peer_b);
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec_b.session_id);
    assert!(
        vdd.active_specs().is_empty(),
        "跨设备接管必须先释放/还原旧会话的独占虚拟屏"
    );

    // 设备 A 的控制通道必须收到结构化 SessionTakenOver 通知，供旧端抑制自动重连。
    let transport_a = viewer_a.active_transport().expect("viewer_a transport");
    let notice = tokio::time::timeout(Duration::from_secs(2), transport_a.recv_control())
        .await
        .expect("timeout waiting SessionTakenOver")?
        .expect("expected SessionTakenOver control message");
    assert!(
        matches!(
            notice,
            ControlMessage::SessionTakenOver { ref by_client_name, .. } if by_client_name == "My-Phone"
        ),
        "旧设备应收到 SessionTakenOver，实际收到：{notice:?}"
    );
    Ok(())
}

/// 回归验证（Issue #74 安全边界）：
/// 1. 本地手动信任的外部设备（非动态同账号标签）即使伪造 `SessionTakeoverRequest` 也必须被拒绝；
/// 2. 临时 PIN 协助连接同样禁止接管；
/// 3. 被控端关闭 `allow_same_account_takeover` 开关后，连同账号设备也禁止接管。
#[tokio::test]
async fn manual_trusted_external_peer_pin_and_disabled_toggle_cannot_take_over()
-> Result<(), AppError> {
    let peer_a = endpoint_id("same_account_holder");
    let peer_same_b = endpoint_id("same_account_challenger");
    let peer_external_manual = endpoint_id("external_manual_trusted");
    let peer_temp_pin = endpoint_id("external_temp_pin");
    let host_id = endpoint_id("home_host_sec");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_a.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));
    policy.upsert_trust(trusted_record(
        peer_same_b.clone(),
        SAME_ACCOUNT_MOBILE_TRUST_LABEL,
    ));
    policy.upsert_trust(trusted_record(
        peer_external_manual.clone(),
        "同事手动信任电脑",
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("pin");

    let (_viewer_a, viewer_a_res, host_a_res) = connect_viewer(
        &host,
        peer_a.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Owner-PC",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    viewer_a_res?;
    let rec_a = host_a_res?;
    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;

    // 1. 本地手动信任外部设备尝试接管 -> PermissionDenied，设备 A 不受影响。
    let (v_ext, v_ext_res, h_ext_res) = connect_viewer(
        &host,
        peer_external_manual,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "External-Manual",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    assert!(matches!(v_ext_res, Err(AppError::PermissionDenied(_))));
    assert!(matches!(h_ext_res, Err(AppError::PermissionDenied(_))));
    assert!(
        !v_ext
            .last_takeover_conflict()
            .expect("conflict")
            .takeover_allowed
    );

    // 2. 临时 PIN 连接尝试接管 -> PermissionDenied。
    let (_v_pin, v_pin_res, h_pin_res) = connect_viewer(
        &host,
        peer_temp_pin,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Temp-Pin",
            AuthMethod::TemporaryPin,
            pin.code().as_bytes().to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    assert!(matches!(v_pin_res, Err(AppError::PermissionDenied(_))));
    assert!(matches!(h_pin_res, Err(AppError::PermissionDenied(_))));

    // 3. 关闭被控端开关后，同账号设备 B 也禁止接管。
    host.set_allow_same_account_takeover(false);
    assert!(!host.allow_same_account_takeover());
    let (v_off, v_off_res, h_off_res) = connect_viewer(
        &host,
        peer_same_b,
        host_id,
        make_connect_request(
            endpoint_id("home_host_sec"),
            "Owner-Phone",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    assert!(matches!(v_off_res, Err(AppError::PermissionDenied(_))));
    assert!(matches!(h_off_res, Err(AppError::PermissionDenied(_))));
    assert!(
        !v_off
            .last_takeover_conflict()
            .expect("conflict")
            .takeover_allowed
    );

    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec_a.session_id);
    assert_eq!(vdd.active_specs().len(), 1);
    Ok(())
}

/// 回归验证（P0-1 + P1-1）：
/// 1. 未宣告 `FEAT_SAME_ACCOUNT_TAKEOVER` 的旧版被顶替端必须收到兼容的 `SessionClosing`（绝不下发未知 `SessionTakenOver`）；
/// 2. 开启 `keep_virtual_displays_on_disconnect = true` 时，正常断线后干净重连（`replaced.is_empty()`）必须正常纳管暂存虚拟屏。
#[tokio::test]
async fn legacy_evicted_peer_gets_session_closing_and_retained_vdd_adopts_on_clean_reconnect()
-> Result<(), AppError> {
    let peer_legacy = endpoint_id("legacy_same_account_a");
    let peer_new = endpoint_id("new_same_account_b");
    let host_id = endpoint_id("home_host_compat");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_legacy.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));
    policy.upsert_trust(trusted_record(
        peer_new.clone(),
        SAME_ACCOUNT_MOBILE_TRUST_LABEL,
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));
    host.set_keep_virtual_displays_on_disconnect(true);

    // 1. 旧版设备 A 建链（不发 FEAT_SAME_ACCOUNT_TAKEOVER），开启独占屏。
    let (viewer_legacy, v_leg_res, h_leg_res) = connect_viewer(
        &host,
        peer_legacy.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Legacy-PC",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    v_leg_res?;
    let rec_leg = h_leg_res?;

    // 设备 B 跨设备接管旧版设备 A：旧端应收到 SessionClosing（非 SessionTakenOver）。
    let (_viewer_b, v_b_res, h_b_res) = connect_viewer(
        &host,
        peer_new.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "New-Phone",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    v_b_res?;
    let rec_b = h_b_res?;

    let transport_legacy = viewer_legacy.active_transport().expect("legacy transport");
    let notice = tokio::time::timeout(Duration::from_secs(2), transport_legacy.recv_control())
        .await
        .expect("timeout waiting SessionClosing")?
        .expect("expected SessionClosing");
    assert!(
        matches!(notice, ControlMessage::SessionClosing { ref reason } if reason.contains("New-Phone")),
        "旧端未宣告 FEAT_SAME_ACCOUNT_TAKEOVER 时必须降级发送 SessionClosing，实际收到：{notice:?}"
    );

    // 2. 验证 keep_virtual_displays_on_disconnect = true 下断线后干净重连能纳管常驻虚拟屏（P1-1）。
    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_b.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )?;
    let (base_gen, vdd_handle) = host
        .active_display_attachment(rec_b.session_id)
        .expect("attached vdd");
    let mut live = host.displays();
    let mut vdesc = live[0].clone();
    vdesc.id = vdd_handle.display_id;
    vdesc.name = vdd_handle.device_name().unwrap_or("virtual").to_owned();
    vdesc.is_virtual = true;
    vdesc.is_primary = false;
    live.push(vdesc);
    host.try_commit_control_displays(
        rec_b.session_id,
        base_gen,
        live,
        Some((&vdd_handle, vdd_handle.display_id)),
    )
    .expect("commit vdd");
    let _ = rec_leg;

    host.disconnect_session(
        rec_b.session_id,
        "clean disconnect",
        ShutdownDeadline::from_timeout(Duration::from_secs(5)),
    )
    .await?;
    assert_eq!(vdd.active_specs().len(), 1, "断开后常驻虚拟屏应保留");

    let (_viewer_b2, v_b2_res, h_b2_res) = connect_viewer(
        &host,
        peer_new,
        host_id,
        make_connect_request(
            endpoint_id("home_host_compat"),
            "New-Phone",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    v_b2_res?;
    let rec_b2 = h_b2_res?;
    assert_eq!(
        host.session_virtual_displays(rec_b2.session_id).len(),
        1,
        "keep_virtual_displays_on_disconnect=true 下干净重连必须纳管暂存虚拟屏"
    );
    Ok(())
}

/// 回归验证（评审项 5d）：无人值守密码接入同样严禁接管同账号活跃会话。
#[tokio::test]
async fn unattended_password_cannot_take_over_same_account_session() -> Result<(), AppError> {
    let peer_a = endpoint_id("same_account_holder_unattended");
    let peer_unattended = endpoint_id("external_unattended_peer");
    let host_id = endpoint_id("home_host_unattended");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_a.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));
    host.set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
    host.set_unattended_secret(Some(b"unattended-secret-123".to_vec()));

    let (_viewer_a, v_a_res, h_a_res) = connect_viewer(
        &host,
        peer_a.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Owner-Desktop",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    v_a_res?;
    let rec_a = h_a_res?;

    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;

    let (v_unatt, v_unatt_res, h_unatt_res) = connect_viewer(
        &host,
        peer_unattended,
        host_id.clone(),
        make_connect_request(
            host_id,
            "External-Unattended",
            AuthMethod::UnattendedPassword,
            b"unattended-secret-123".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    assert!(matches!(v_unatt_res, Err(AppError::PermissionDenied(_))));
    assert!(matches!(h_unatt_res, Err(AppError::PermissionDenied(_))));
    assert!(
        !v_unatt
            .last_takeover_conflict()
            .expect("conflict")
            .takeover_allowed
    );
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec_a.session_id);
    assert_eq!(vdd.active_specs().len(), 1);
    Ok(())
}

/// 回归验证（评审项 5d）：同账号 `StandaloneApp` 接管持有独占虚拟屏的 `Desktop` 会话时，
/// 必须彻底卸载旧虚拟屏并清空 `slot_registry`，后续新桌面会话仍可正常挂载独占超级屏。
#[tokio::test]
async fn standalone_app_takeover_tears_down_exclusive_desktop_vdd_and_clears_slot_registry()
-> Result<(), AppError> {
    use nndesk_application::ports::transport::ConnectionPurpose;
    use nndesk_protocol::{AuthProof, HandshakeHello, PROTOCOL_VERSION, compute_auth_proof_digest};

    let peer_a = endpoint_id("same_account_desktop_holder");
    let peer_b = endpoint_id("same_account_standalone_taker");
    let host_id = endpoint_id("home_host_standalone");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_a.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));
    policy.upsert_trust(trusted_record(
        peer_b.clone(),
        SAME_ACCOUNT_MOBILE_TRUST_LABEL,
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));

    let (_viewer_a, v_a_res, h_a_res) = connect_viewer(
        &host,
        peer_a.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Owner-PC",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    v_a_res?;
    let rec_a = h_a_res?;

    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;
    assert_eq!(vdd.active_specs().len(), 1);

    // 构造同账号 StandaloneApp 入站握手，显式携带 SessionTakeoverRequest { force_replace_desktop: true }。
    let (mut client_t, mut host_t) = MemoryPeerTransport::pair(peer_b.clone(), host_id.clone());
    client_t.purpose = ConnectionPurpose::StandaloneApp;
    host_t.purpose = ConnectionPurpose::StandaloneApp;

    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let host_clone = Arc::clone(&host);
    let host_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(Box::new(host_t), Utc::now(), deadline)
            .await
    });

    client_t
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "Owner-App-Client".to_owned(),
            os: DeviceOs::Windows,
            requested_mode: AccessMode::FullControl,
            capabilities: CodecCapabilities::baseline(),
        }))
        .await?;
    let nonce = match client_t.recv_control().await? {
        Some(ControlMessage::AuthChallenge { nonce, .. }) => nonce,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };
    let client_nonce = *uuid::Uuid::new_v4().as_bytes();
    let proof_bytes = compute_auth_proof_digest(&nonce, &client_nonce, b"trusted-peer");
    client_t
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes,
            client_nonce,
        }))
        .await?;
    assert!(matches!(
        client_t.recv_control().await?,
        Some(ControlMessage::AuthResult { accepted: true, .. })
    ));
    client_t
        .send_control(&ControlMessage::SessionTakeoverRequest {
            force_replace_desktop: true,
        })
        .await?;
    client_t
        .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
        .await?;
    assert!(matches!(
        client_t.recv_control().await?,
        Some(ControlMessage::HostInfo { .. })
    ));
    assert!(matches!(
        client_t.recv_control().await?,
        Some(ControlMessage::NegotiateStream(_))
    ));

    let rec_standalone = host_task.await.expect("standalone host join")?;
    assert_eq!(
        rec_standalone.connection_purpose,
        ConnectionPurpose::StandaloneApp
    );
    assert!(
        vdd.active_specs().is_empty(),
        "StandaloneApp 接管持有独占虚拟屏的桌面会话必须彻底释放旧虚拟屏"
    );
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(
        host.active_sessions()[0].session_id,
        rec_standalone.session_id
    );

    // 断开 StandaloneApp 后，新桌面会话再次挂载独占超级屏必须成功，证明 slot_registry 无残留。
    host.disconnect_session(rec_standalone.session_id, "done", deadline)
        .await?;
    let (_viewer_a2, v_a2_res, h_a2_res) = connect_viewer(
        &host,
        peer_a,
        host_id.clone(),
        make_connect_request(
            host_id,
            "Owner-PC",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    v_a2_res?;
    let rec_a2 = h_a2_res?;
    host.handle_control_message(
        rec_a2.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;
    assert_eq!(vdd.active_specs().len(), 1);
    Ok(())
}

/// 回归验证（评审项 5c）：同对端携带旧代次 `SessionReconnectClaim` 与 `SessionTakeoverRequest` 接管时，
/// `session_generation` 必须保持严格单调递增，不可回退。
#[tokio::test]
async fn same_peer_stale_claim_with_takeover_preserves_monotonic_generation() -> Result<(), AppError>
{
    use nndesk_protocol::{AuthProof, HandshakeHello, PROTOCOL_VERSION, compute_auth_proof_digest};

    let peer_a = endpoint_id("same_peer_monotonic_gen");
    let host_id = endpoint_id("home_host_monotonic_gen");

    let mut policy = AccessPolicy::default();
    policy.upsert_trust(trusted_record(
        peer_a.clone(),
        SAME_ACCOUNT_HOST_TRUST_LABEL,
    ));

    let vdd = SpyVirtualDisplayPort::new();
    let host = build_host_with_policy(policy, Arc::clone(&vdd));
    let logical_id = uuid::Uuid::new_v4();

    async fn handshake_with_claim(
        host: &Arc<HostSessionOrchestrator>,
        peer_id: EndpointIdentity,
        host_id: EndpointIdentity,
        logical_id: uuid::Uuid,
        generation: u64,
        with_takeover: bool,
    ) -> Result<nndesk_application::HostSessionRecord, AppError> {
        let (client_t, host_t) = MemoryPeerTransport::pair(peer_id, host_id);
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
        let host_clone = Arc::clone(host);
        let host_task = tokio::spawn(async move {
            host_clone
                .handle_incoming_peer(Box::new(host_t), Utc::now(), deadline)
                .await
        });

        client_t
            .send_control(&ControlMessage::Hello(HandshakeHello {
                protocol_version: PROTOCOL_VERSION,
                client_name: "Owner-PC".to_owned(),
                os: DeviceOs::Windows,
                requested_mode: AccessMode::FullControl,
                capabilities: CodecCapabilities::baseline(),
            }))
            .await?;
        let nonce = match client_t.recv_control().await? {
            Some(ControlMessage::AuthChallenge { nonce, .. }) => nonce,
            other => panic!("expected AuthChallenge, got {other:?}"),
        };
        let client_nonce = *uuid::Uuid::new_v4().as_bytes();
        let proof_bytes = compute_auth_proof_digest(&nonce, &client_nonce, b"trusted-peer");
        client_t
            .send_control(&ControlMessage::AuthResponse(AuthProof {
                method: AuthMethod::TrustedPeerKey,
                proof_bytes,
                client_nonce,
            }))
            .await?;
        assert!(matches!(
            client_t.recv_control().await?,
            Some(ControlMessage::AuthResult { accepted: true, .. })
        ));
        client_t
            .send_control(&ControlMessage::SessionReconnectClaim {
                logical_session_id: logical_id,
                session_generation: generation,
            })
            .await?;
        if with_takeover {
            client_t
                .send_control(&ControlMessage::SessionTakeoverRequest {
                    force_replace_desktop: true,
                })
                .await?;
        }
        client_t
            .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
            .await?;
        assert!(matches!(
            client_t.recv_control().await?,
            Some(ControlMessage::HostInfo { .. })
        ));
        assert!(matches!(
            client_t.recv_control().await?,
            Some(ControlMessage::DisplayTopology(_))
        ));
        assert!(matches!(
            client_t.recv_control().await?,
            Some(ControlMessage::NegotiateStream(_))
        ));

        host_task.await.expect("host join")
    }

    let first =
        handshake_with_claim(&host, peer_a.clone(), host_id.clone(), logical_id, 5, false).await?;
    assert_eq!(first.session_generation, 5);

    let second = handshake_with_claim(&host, peer_a, host_id, logical_id, 3, true).await?;
    assert_eq!(second.logical_session_id, logical_id);
    assert!(
        second.session_generation > first.session_generation,
        "同对端旧代次接管不得导致 session_generation 回退：first={}, second={}",
        first.session_generation,
        second.session_generation
    );
    Ok(())
}
