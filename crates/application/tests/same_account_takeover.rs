//! 同账号受信任设备显式接管状态机、前向兼容与安全信任边界回归测试（Issue #74）。
//!
//! @author kongweiguang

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
    assert_eq!(
        viewer_b_probe.snapshot().phase,
        nndesk_domain::SessionPhase::Failed
    );
    viewer_b_probe
        .disconnect(
            "closed after takeover conflict",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await?;
    assert!(
        viewer_b_probe.last_takeover_conflict().is_none(),
        "Failed 终态显式 disconnect 后必须清零残留的 last_takeover_conflict"
    );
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

/// 回归验证（跟进 1）：`keep_virtual_displays_on_disconnect = true` 下，
/// `displays_for_admission` 必须与 `commit_admission` 共用 `single_same_peer` 判定口径：
/// 1. 仅替换同一对端的单个旧会话（`replaced.len() == 1`）时，握手拓扑保留该虚拟屏并由新会话纳管；
/// 2. 同时替换多个会话（`replaced.len() > 1`，如 `[A, B]`）时，握手拓扑必须剔除 A 的虚拟屏，
///    与 `commit_admission` 实际卸载全部被替换虚拟屏的行为保持一致。
#[tokio::test]
async fn displays_for_admission_matches_single_same_peer_rule_under_keep_vdd()
-> Result<(), AppError> {
    use nndesk_protocol::{
        AuthProof, DisplayDescriptor, HandshakeHello, PROTOCOL_VERSION, compute_auth_proof_digest,
    };

    async fn handshake_capture_topology(
        host: &Arc<HostSessionOrchestrator>,
        peer_id: EndpointIdentity,
        host_id: EndpointIdentity,
        client_name: &str,
        force_replace_desktop: Option<bool>,
    ) -> Result<
        (
            nndesk_application::HostSessionRecord,
            Vec<DisplayDescriptor>,
        ),
        AppError,
    > {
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
                client_name: client_name.to_owned(),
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
        if let Some(force_flag) = force_replace_desktop {
            client_t
                .send_control(&ControlMessage::SessionTakeoverRequest {
                    force_replace_desktop: force_flag,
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
        let topology = match client_t.recv_control().await? {
            Some(ControlMessage::DisplayTopology(displays)) => displays,
            other => panic!("expected DisplayTopology, got {other:?}"),
        };
        let negotiated = match client_t.recv_control().await? {
            Some(ControlMessage::NegotiateStream(n)) => n,
            other => panic!("expected NegotiateStream, got {other:?}"),
        };
        let rec = host_task.await.expect("host join")?;
        assert!(
            topology.iter().any(|d| d.id == negotiated.display_id),
            "NegotiateStream.display_id 必须存在于同次下发的 DisplayTopology 中"
        );
        Ok((rec, topology))
    }

    let peer_a = endpoint_id("same_peer_multi_replace_a");
    let peer_b = endpoint_id("same_peer_multi_replace_b");
    let host_id = endpoint_id("home_host_multi_replace");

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
    host.set_keep_virtual_displays_on_disconnect(true);

    // 1. 设备 A 建链并挂载非独占扩展虚拟屏，提交到宿主机拓扑。
    let (rec_a1, _) =
        handshake_capture_topology(&host, peer_a.clone(), host_id.clone(), "Peer-A", None).await?;
    let mut injector = NoopInjector;
    host.handle_control_message(
        rec_a1.session_id,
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
        .active_display_attachment(rec_a1.session_id)
        .expect("attached extend vdd");
    let mut live = host.displays();
    let mut vdesc = live[0].clone();
    vdesc.id = vdd_handle.display_id;
    vdesc.name = vdd_handle.device_name().unwrap_or("virtual").to_owned();
    vdesc.is_virtual = true;
    vdesc.is_primary = false;
    live.push(vdesc);
    host.try_commit_control_displays(
        rec_a1.session_id,
        base_gen,
        live,
        Some((&vdd_handle, vdd_handle.display_id)),
    )
    .expect("commit extend vdd");

    // 2. replaced.len() == 1 且为同对端 A：DisplayTopology 必须保留 A 的虚拟屏，且 commit 后继续纳管。
    let (rec_a2, topo_single) =
        handshake_capture_topology(&host, peer_a.clone(), host_id.clone(), "Peer-A", Some(true))
            .await?;
    assert!(
        topo_single
            .iter()
            .any(|d| d.is_virtual && d.id == vdd_handle.display_id),
        "single_same_peer 替换时 DisplayTopology 必须保留 A 的虚拟屏，实际：{topo_single:?}"
    );
    assert_eq!(host.session_virtual_displays(rec_a2.session_id).len(), 1);
    assert_eq!(vdd.active_specs().len(), 1);

    // 3. 同一对端 A 并发接入 StandaloneApp（合法并存），活跃交互会话为 [A_desktop, A_app]；
    //    跨对端 B 在普通物理屏上未携带接管确认必须被拒绝（#87）。
    let (_rec_b_err, _v_b_err, _) = connect_viewer(
        &host,
        peer_b,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Peer-B",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    assert!(matches!(_v_b_err, Err(AppError::Conflict(_))));

    let (mut app_client, mut app_host) = MemoryPeerTransport::pair(peer_a.clone(), host_id.clone());
    app_client.purpose = nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    app_host.purpose = nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let host_clone = Arc::clone(&host);
    let app_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(Box::new(app_host), Utc::now(), deadline)
            .await
    });
    app_client
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "Peer-A-App".to_owned(),
            os: DeviceOs::Windows,
            requested_mode: AccessMode::FullControl,
            capabilities: CodecCapabilities::baseline(),
        }))
        .await?;
    let nonce = match app_client.recv_control().await? {
        Some(ControlMessage::AuthChallenge { nonce, .. }) => nonce,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };
    let client_nonce = *uuid::Uuid::new_v4().as_bytes();
    app_client
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes: compute_auth_proof_digest(&nonce, &client_nonce, b"trusted-peer"),
            client_nonce,
        }))
        .await?;
    assert!(matches!(
        app_client.recv_control().await?,
        Some(ControlMessage::AuthResult { accepted: true, .. })
    ));
    app_client
        .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
        .await?;
    assert!(matches!(
        app_client.recv_control().await?,
        Some(ControlMessage::HostInfo { .. })
    ));
    assert!(matches!(
        app_client.recv_control().await?,
        Some(ControlMessage::NegotiateStream(_))
    ));
    let _rec_a_app = app_task.await.expect("app join")?;
    assert_eq!(host.active_sessions().len(), 2);

    // 4. replaced.len() == 2（同对端 A 以 StandaloneApp + force_replace_desktop=true 同时替换 [A_desktop, A_app]）：
    //    commit_admission 必须卸载全部被替换虚拟屏且拓扑中不再残留 A 的虚拟屏。
    let (mut app2_client, mut app2_host) = MemoryPeerTransport::pair(peer_a, host_id);
    app2_client.purpose = nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    app2_host.purpose = nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    let host_clone = Arc::clone(&host);
    let app2_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(Box::new(app2_host), Utc::now(), deadline)
            .await
    });
    app2_client
        .send_control(&ControlMessage::Hello(HandshakeHello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "Peer-A-App-2".to_owned(),
            os: DeviceOs::Windows,
            requested_mode: AccessMode::FullControl,
            capabilities: CodecCapabilities::baseline(),
        }))
        .await?;
    let nonce = match app2_client.recv_control().await? {
        Some(ControlMessage::AuthChallenge { nonce, .. }) => nonce,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };
    let client_nonce = *uuid::Uuid::new_v4().as_bytes();
    app2_client
        .send_control(&ControlMessage::AuthResponse(AuthProof {
            method: AuthMethod::TrustedPeerKey,
            proof_bytes: compute_auth_proof_digest(&nonce, &client_nonce, b"trusted-peer"),
            client_nonce,
        }))
        .await?;
    assert!(matches!(
        app2_client.recv_control().await?,
        Some(ControlMessage::AuthResult { accepted: true, .. })
    ));
    app2_client
        .send_control(&ControlMessage::SessionTakeoverRequest {
            force_replace_desktop: true,
        })
        .await?;
    app2_client
        .send_control(&ControlMessage::UpdateProfile(StreamProfile::balanced()))
        .await?;
    assert!(matches!(
        app2_client.recv_control().await?,
        Some(ControlMessage::HostInfo { .. })
    ));
    assert!(matches!(
        app2_client.recv_control().await?,
        Some(ControlMessage::NegotiateStream(_))
    ));
    let rec_a3 = app2_task.await.expect("app2 join")?;
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec_a3.session_id);
    assert!(
        vdd.active_specs().is_empty(),
        "multi-session 替换 commit_admission 必须卸载全部被替换虚拟屏"
    );
    assert!(
        !host
            .displays()
            .iter()
            .any(|d| d.is_virtual && d.id == vdd_handle.display_id),
        "multi-session 替换完成后拓扑不得再残留 A 的虚拟屏"
    );
    Ok(())
}

/// 回归验证（跟进 2）：超 256 字节的多字节 CJK/UTF-8 设备名在 `SessionTakeoverConflict` 与
/// `SessionTakenOver` 中必须按 UTF-8 字符边界安全截断至 `<= 256` 字节，并通过线缆编码校验。
#[tokio::test]
async fn takeover_messages_truncate_long_multibyte_names_on_utf8_boundaries() -> Result<(), AppError>
{
    use nndesk_protocol::{
        MAX_TAKEOVER_NAME_BYTES, MAX_TAKEOVER_REASON_BYTES, SessionTakeoverConflict,
        decode_control_frame, encode_control_frame, truncate_utf8_bytes,
    };

    // 1. 直接验证截断函数与协议校验边界：未截断必然报错，截断后严格 <= 256 字节且可往返编解码。
    let long_cjk = "中文测试设备".repeat(30); // 180 chars / 540 bytes
    assert!(long_cjk.len() > MAX_TAKEOVER_NAME_BYTES);
    assert!(
        encode_control_frame(&ControlMessage::SessionTakeoverConflict(
            SessionTakeoverConflict {
                holder_name: long_cjk.clone(),
                takeover_allowed: true,
                reason: "conflict".to_owned(),
            },
        ))
        .is_err()
    );
    assert!(
        encode_control_frame(&ControlMessage::SessionTakenOver {
            by_client_name: long_cjk.clone(),
            reason: "taken over".to_owned(),
        })
        .is_err()
    );

    let truncated_cjk = truncate_utf8_bytes(&long_cjk, MAX_TAKEOVER_NAME_BYTES);
    assert_eq!(truncated_cjk.len(), 255); // 85 * 3-byte CJK chars
    assert!(truncated_cjk.len() <= MAX_TAKEOVER_NAME_BYTES);
    assert!(long_cjk.starts_with(&truncated_cjk));

    let straddle = format!("{}中", "a".repeat(255)); // 258 bytes, '中' 跨 256 字节边界
    assert_eq!(
        truncate_utf8_bytes(&straddle, MAX_TAKEOVER_NAME_BYTES).len(),
        255
    );

    let long_emoji = "😀".repeat(80); // 320 bytes (4-byte UTF-8 chars)
    let truncated_emoji = truncate_utf8_bytes(&long_emoji, MAX_TAKEOVER_NAME_BYTES);
    assert_eq!(truncated_emoji.len(), 256);
    assert!(long_emoji.starts_with(&truncated_emoji));

    for msg in [
        ControlMessage::SessionTakeoverConflict(SessionTakeoverConflict {
            holder_name: truncated_cjk.clone(),
            takeover_allowed: true,
            reason: "conflict".to_owned(),
        }),
        ControlMessage::SessionTakenOver {
            by_client_name: truncated_emoji,
            reason: format!("会话已被您的另一台设备（{truncated_cjk}）接管"),
        },
    ] {
        let encoded = encode_control_frame(&msg).expect("truncated takeover message must encode");
        assert_eq!(decode_control_frame(&encoded).expect("decode"), msg);
    }

    // 2. 端到端握手回归：超长 CJK 持有者与超长 4 字节 UTF-8 接管者均顺利完成冲突通告与接管通知。
    let peer_a = endpoint_id("same_account_long_name_a");
    let peer_b = endpoint_id("same_account_long_name_b");
    let host_id = endpoint_id("home_host_long_name");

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

    let (viewer_a, v_a_res, h_a_res) = connect_viewer(
        &host,
        peer_a,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            &long_cjk,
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

    let (viewer_b_probe, v_b_probe_res, _) = connect_viewer(
        &host,
        peer_b.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            &long_emoji,
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    assert!(matches!(v_b_probe_res, Err(AppError::Conflict(_))));
    let conflict = viewer_b_probe
        .last_takeover_conflict()
        .expect("structured SessionTakeoverConflict");
    assert!(!conflict.holder_name.is_empty());
    assert!(conflict.holder_name.len() <= MAX_TAKEOVER_NAME_BYTES);
    encode_control_frame(&ControlMessage::SessionTakeoverConflict(conflict))
        .expect("wire SessionTakeoverConflict must pass validation");

    let (_viewer_b, v_b_res, _) = connect_viewer(
        &host,
        peer_b,
        host_id.clone(),
        make_connect_request(
            host_id,
            &long_emoji,
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    v_b_res?;

    let transport_a = viewer_a.active_transport().expect("viewer_a transport");
    let notice = tokio::time::timeout(Duration::from_secs(2), transport_a.recv_control())
        .await
        .expect("timeout waiting SessionTakenOver")?
        .expect("expected SessionTakenOver");
    match &notice {
        ControlMessage::SessionTakenOver {
            by_client_name,
            reason,
        } => {
            assert!(!by_client_name.is_empty());
            assert!(by_client_name.len() <= MAX_TAKEOVER_NAME_BYTES);
            assert!(reason.len() <= MAX_TAKEOVER_REASON_BYTES);
        }
        other => panic!("expected SessionTakenOver, got {other:?}"),
    }
    encode_control_frame(&notice).expect("wire SessionTakenOver must pass validation");
    Ok(())
}

/// 回归验证（Issue #87 准入层）：
/// 普通物理屏（未开启独占超级屏）的跨对端桌面视频会话同样必须互斥：
/// 1. 同账号设备 B 未携带接管确认连接物理屏时，必须收到 `SessionTakeoverConflict { takeover_allowed: true }`，A 保持在线；
/// 2. 临时 PIN 外部设备连接物理屏时，必须收到 `SessionTakeoverConflict { takeover_allowed: false }`，且 `force_takeover` 报 `PermissionDenied`；
/// 3. 同账号设备 B 确认接管后，优雅顶替 A 并向 A 发送 `SessionTakenOver`。
#[tokio::test]
async fn same_account_physical_screen_requires_explicit_takeover_and_blocks_non_same_account()
-> Result<(), AppError> {
    let peer_a = endpoint_id("same_account_phys_a");
    let peer_b = endpoint_id("same_account_phys_b");
    let peer_pin = endpoint_id("external_phys_pin");
    let host_id = endpoint_id("home_host_phys");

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
    let pin = host
        .rotate_temporary_pin([4, 2, 4, 2, 4, 2, 4, 2], Utc::now(), 600, false)
        .expect("pin");

    // 1. 同账号设备 A 连接普通物理屏（不挂载任何虚拟屏）并宣告 FEAT_SAME_ACCOUNT_TAKEOVER。
    let (viewer_a, v_a_res, h_a_res) = connect_viewer(
        &host,
        peer_a,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Phys-PC-A",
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
        &ControlMessage::PeerCapabilitiesExt {
            feature_bits: nndesk_protocol::KNOWN_FEATURE_BITS | FEAT_SAME_ACCOUNT_TAKEOVER,
            hw_encode: false,
            capture_backend: String::new(),
        },
        &mut injector,
    )?;
    assert!(vdd.active_specs().is_empty(), "必须为普通物理屏场景");

    // 2. 同账号设备 B 未携带接管确认：必须返回 takeover_allowed = true 的冲突拒绝。
    let (viewer_b_probe, v_b_probe_res, h_b_probe_res) = connect_viewer(
        &host,
        peer_b.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Phys-Phone-B",
            AuthMethod::TrustedPeerKey,
            b"trusted-peer".to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    assert!(
        matches!(v_b_probe_res, Err(AppError::Conflict(_))),
        "跨设备连接普通物理屏必须返回 Conflict，实际：{v_b_probe_res:?}"
    );
    assert!(matches!(h_b_probe_res, Err(AppError::Conflict(_))));
    let conflict = viewer_b_probe
        .last_takeover_conflict()
        .expect("viewer_b_probe must receive SessionTakeoverConflict");
    assert_eq!(conflict.holder_name, "Phys-PC-A");
    assert!(conflict.takeover_allowed);
    assert_eq!(host.active_sessions().len(), 1);

    // 3. 非同账号临时 PIN 外部设备连接物理屏：冲突且不允许接管。
    let (viewer_pin, v_pin_res, h_pin_res) = connect_viewer(
        &host,
        peer_pin.clone(),
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Guest-PIN",
            AuthMethod::TemporaryPin,
            pin.code().as_bytes().to_vec(),
        ),
        ViewerConnectOptions::default(),
    )
    .await;
    assert!(matches!(v_pin_res, Err(AppError::Conflict(_))));
    assert!(matches!(h_pin_res, Err(AppError::Conflict(_))));
    assert!(
        !viewer_pin
            .last_takeover_conflict()
            .expect("pin conflict")
            .takeover_allowed
    );

    let (_viewer_pin_force, v_pin_force_res, h_pin_force_res) = connect_viewer(
        &host,
        peer_pin,
        host_id.clone(),
        make_connect_request(
            host_id.clone(),
            "Guest-PIN",
            AuthMethod::TemporaryPin,
            pin.code().as_bytes().to_vec(),
        ),
        ViewerConnectOptions {
            force_takeover: true,
        },
    )
    .await;
    assert!(matches!(
        v_pin_force_res,
        Err(AppError::PermissionDenied(_))
    ));
    assert!(matches!(
        h_pin_force_res,
        Err(AppError::PermissionDenied(_))
    ));
    assert_eq!(host.active_sessions().len(), 1);

    // 4. 同账号设备 B 显式接管物理屏会话：顶替 A 并向 A 发送 SessionTakenOver。
    let (_viewer_b, v_b_res, h_b_res) = connect_viewer(
        &host,
        peer_b.clone(),
        host_id.clone(),
        make_connect_request(
            host_id,
            "Phys-Phone-B",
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
    assert_eq!(rec_b.peer_endpoint, peer_b);
    assert_eq!(host.active_sessions().len(), 1);
    assert_eq!(host.active_sessions()[0].session_id, rec_b.session_id);

    let transport_a = viewer_a.active_transport().expect("viewer_a transport");
    let notice = tokio::time::timeout(Duration::from_secs(2), transport_a.recv_control())
        .await
        .expect("timeout waiting SessionTakenOver")?
        .expect("expected SessionTakenOver");
    assert!(matches!(
        notice,
        ControlMessage::SessionTakenOver { ref by_client_name, .. } if by_client_name == "Phys-Phone-B"
    ));
    Ok(())
}
