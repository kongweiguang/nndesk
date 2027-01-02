//! 控制面快照构造、身份移交、会话踢出与外设驱动能力热广播（`control_ipc` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AuthMethod, ControlMessage, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::{
        storage::SecretVault,
        transport::{PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{
    HostCloudBindingStateDto, HostIncomingControllerDto, HostServiceAdoptPayload,
    HostServiceResponse, HostServiceSnapshot, NODE_IDENTITY_SEED_KEY, VirtualAudioDriverHealth,
    VirtualDisplayDriverHealth, decode_host_secret_b64, probe_driver_health, seed_fingerprint,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_transport::IrohPeerTransport;
use tracing::warn;

use super::{config_patch::apply_config_patch, identity_adopted_marker_path, revision};
use crate::{
    headless_host::HeadlessHostRuntime,
    host_prefs::map_app_auth_mode_to_dto,
    shared_peer::{current_device_os, generate_pin_entropy},
};

/// 构造当前系统服务被控端的只读运行快照（含实时 PIN、直连/中继状态与活跃桌面入站主控会话）。
pub fn build_snapshot(host: &HeadlessHostRuntime) -> HostServiceSnapshot {
    let endpoint_id = host.endpoint.local_endpoint_id();
    let local_addr = host.endpoint.local_peer_address().ok();
    let relay_snap = host.endpoint.relay_connection_snapshot();
    let current_pin = generate_pin_entropy()
        .ok()
        .and_then(|entropy| {
            host.orchestrator
                .ensure_fresh_temporary_pin(entropy, Utc::now())
                .ok()
        })
        .map(|pin| pin.code().to_owned())
        .unwrap_or_else(|| host.initial_pin.clone());

    let now = Utc::now();
    let mut records: Vec<_> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| !rec.peer_capabilities.supported_codecs.is_empty())
        .collect();
    records.sort_by_key(|rec| rec.accepted_at);
    let incoming_controllers = records
        .into_iter()
        .map(|rec| {
            let connected_secs = now
                .signed_duration_since(rec.accepted_at)
                .num_seconds()
                .max(0) as u64;
            HostIncomingControllerDto {
                session_id: rec.session_id,
                peer_endpoint: rec.peer_endpoint,
                client_name: clean_peer_display_name_for_os(&rec.client_name, rec.client_os),
                client_os: rec.client_os,
                access_mode: rec.granted_mode,
                same_account: rec.auth_method == AuthMethod::TrustedPeerKey,
                connected_secs,
            }
        })
        .collect();

    // 锁序约束：禁止同时持有 `hardware_codec_status` 与 `runtime_prefs`。
    // `control_ipc_codec` 内按 `runtime_prefs -> hardware_codec_status` 加锁；
    // 此处必须在独立语句与作用域内先克隆并释放读锁，再调用 `revision::current(host)`，
    // 否则结构体字面量中的 `RwLockReadGuard` 临时量会活到构造结束，引发 ABBA 死锁。
    let hardware_codec = {
        host.hardware_codec_status
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    // 新服务即使尚未执行过版本化同步也返回 Some(0)，以区别于旧服务的 None。
    let config_revision = revision::current(host);
    // 独立短作用域读取 `runtime_prefs`，严格避免与 `hardware_codec_status` 或其他锁重叠持锁。
    let allow_same_account = {
        host.runtime_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .allow_same_account
    };

    HostServiceSnapshot {
        endpoint_id,
        direct_addrs: local_addr
            .as_ref()
            .map(|addr| addr.direct_addrs.clone())
            .unwrap_or_default(),
        relay_url: relay_snap
            .home_relay_url
            .or_else(|| local_addr.and_then(|addr| addr.relay_url)),
        relay_connected: relay_snap.connected,
        observed_public_addrs: relay_snap.observed_public_addrs,
        relay_last_error: relay_snap.last_error,
        host_name: host.orchestrator.host_name(),
        current_pin,
        allow_incoming: host.orchestrator.access_policy().allow_incoming,
        allow_file_transfer: host.allow_file_transfer.load(Ordering::Relaxed),
        identity_adopted: identity_adopted_marker_path(host).is_file(),
        incoming_controllers,
        hardware_codec: Some(hardware_codec),
        config_revision: Some(config_revision),
        assist_auth_mode: Some(map_app_auth_mode_to_dto(
            host.orchestrator.assist_auth_mode(),
        )),
        allow_same_account: Some(allow_same_account),
        unattended_password_configured: Some(host.orchestrator.has_unattended_secret()),
        local_host_binding_state: Some(
            host.cloud_sync
                .as_ref()
                .map(|mgr| mgr.binding_state())
                .unwrap_or(HostCloudBindingStateDto::Unauthenticated),
        ),
    }
}

/// 处理显式重新绑定本机请求：先校验目标与当前活跃会话一致，再等待服务端真实确认并返回最新快照。
pub(super) async fn rebind_local_host(
    host: &HeadlessHostRuntime,
    server_url: &str,
    user_id: Option<&str>,
    operation_id: String,
) -> Result<HostServiceSnapshot, String> {
    let Some(ref mgr) = host.cloud_sync else {
        return Err("系统服务未启用云端同步，无法重新绑定本机".to_owned());
    };
    mgr.rebind_local_host_and_restart_heartbeat_for_target(operation_id, server_url, user_id)
        .await?;
    Ok(build_snapshot(host))
}

pub(super) async fn handle_adopt_and_sync(
    host: &Arc<HeadlessHostRuntime>,
    payload: HostServiceAdoptPayload,
) -> (HostServiceResponse, bool) {
    let raw_seed = match decode_host_secret_b64(&payload.node_seed_b64) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                HostServiceResponse::Error {
                    message: format!("解码节点身份种子失败：{err}"),
                },
                false,
            );
        }
    };
    let Ok(target_seed): Result<[u8; 32], _> = raw_seed.try_into() else {
        return (
            HostServiceResponse::Error {
                message: "节点身份种子长度必须严格为 32 字节".to_owned(),
            },
            false,
        );
    };

    if let Err(message) = apply_config_patch(host, payload.config).await {
        return (HostServiceResponse::Error { message }, false);
    }

    let existing_seed = host.identity_store.load_seed().await.ok().flatten();
    let marker_path = identity_adopted_marker_path(host);
    let fp = seed_fingerprint(&target_seed);

    if existing_seed.as_deref() == Some(&target_seed) {
        let target_endpoint =
            match nndesk_infrastructure::endpoint_id_from_ed25519_seed(&target_seed) {
                Ok(ep) => ep,
                Err(err) => {
                    return (
                        HostServiceResponse::Error {
                            message: err.to_string(),
                        },
                        false,
                    );
                }
            };
        if let Err(err) = std::fs::write(&marker_path, fp.as_bytes()) {
            return (
                HostServiceResponse::Error {
                    message: format!("写入身份移交状态标记失败：{err}"),
                },
                false,
            );
        }
        if host.endpoint.local_endpoint_id() != target_endpoint {
            return (HostServiceResponse::AdoptedRestarting, true);
        }
        return (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        );
    }

    if let Err(err) = host
        .vault
        .store_secret(NODE_IDENTITY_SEED_KEY, &target_seed)
        .await
    {
        return (
            HostServiceResponse::Error {
                message: format!("写入服务 Vault 节点身份种子失败：{err}"),
            },
            false,
        );
    }
    if let Err(err) = std::fs::write(&marker_path, fp.as_bytes()) {
        warn!("写入身份移交状态标记失败（仍继续重启加载新种子）：{err}");
    }
    (HostServiceResponse::AdoptedRestarting, true)
}

pub(super) fn rotate_pin(host: &HeadlessHostRuntime) -> Result<String, String> {
    let entropy = generate_pin_entropy().map_err(|e| e.to_string())?;
    let pin = host
        .orchestrator
        .rotate_temporary_pin_with_policy(entropy, Utc::now())
        .map_err(|e| e.to_string())?;
    Ok(pin.code().to_owned())
}

pub(super) async fn kick_incoming_session(
    host: &HeadlessHostRuntime,
    session_id: SessionId,
) -> Result<(), String> {
    let requested_session_id = session_id;
    let session_id = host
        .orchestrator
        .revoke_standalone_session(session_id)
        .await
        .unwrap_or(session_id);
    let peer_opt: Option<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard.get(&session_id).map(|s| Arc::clone(s.peer()))
    };
    if let Some(peer) = peer_opt {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            peer.send_control(&ControlMessage::SessionClosing {
                reason: "被控端用户主动断开远控连接".to_owned(),
            }),
        )
        .await;
    }
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let revoke_result = host
        .orchestrator
        .revoke_session(session_id, "被控端用户主动断开远控连接", deadline)
        .await;
    // 无论编排器撤权是否回报错误，都必须回收已创建的采集编码泵与防休眠引用，
    // 再向上传播真实失败，避免控制台把未完成的撤权误报为成功。
    host.reclaim_session(session_id).await;
    if requested_session_id != session_id {
        host.reclaim_session(requested_session_id).await;
    }
    revoke_result.map(|_| ()).map_err(|err| err.to_string())
}

pub(super) async fn kick_all_incoming_sessions(host: &HeadlessHostRuntime) -> Result<(), String> {
    let ids: Vec<SessionId> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| rec.owns_interactive_slot())
        .map(|rec| rec.session_id)
        .collect();
    // 逐路尝试并保留全部失败摘要，不能因前一路失败跳过其余会话，
    // 并由 IPC 把汇总错误交给 Desktop 如实展示而非假报「已断开全部」。
    let mut errors = Vec::new();
    for sid in ids {
        if let Err(err) = kick_incoming_session(host, sid).await {
            errors.push(err);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("断开全部入站远控连接失败：{}", errors.join("；")))
    }
}

pub(super) async fn refresh_drivers_and_broadcast(host: &HeadlessHostRuntime) {
    if let Ok((vdisp_ready, mic_ready, playback_ok, capture_ok)) =
        tokio::task::spawn_blocking(|| {
            let report = probe_driver_health();
            let vdisp_ready = matches!(
                report.virtual_display,
                VirtualDisplayDriverHealth::Ready { .. }
            );
            let mic_ready = matches!(report.virtual_audio, VirtualAudioDriverHealth::Ready { .. })
                || has_paired_virtual_mic_endpoint();
            (
                vdisp_ready,
                mic_ready,
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
    {
        let mut caps = host.orchestrator.platform_capabilities();
        caps.supports_virtual_display = vdisp_ready;
        caps.supports_mic_passthrough = mic_ready;
        caps.supports_voice_intercom = playback_ok;
        caps.supports_system_audio = capture_ok;
        host.orchestrator.set_platform_capabilities(caps);
    }

    let peers: Vec<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard
            .values()
            .filter(|sess| !sess.is_cancelled())
            .map(|sess| Arc::clone(sess.peer()))
            .collect()
    };
    if peers.is_empty() {
        return;
    }
    let msg = ControlMessage::HostInfo {
        host_os: current_device_os(),
        host_name: host.orchestrator.host_name(),
        capabilities: host.orchestrator.platform_capabilities(),
    };
    for peer in peers {
        let _ = tokio::time::timeout(Duration::from_secs(2), peer.send_control(&msg)).await;
    }
}
