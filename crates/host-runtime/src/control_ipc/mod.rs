//! 系统服务被控端控制面命名管道服务端（`control_ipc`）：
//! 监听 `\\.\pipe\nndesk-host-ctrl-v1`，处理桌面端查询快照、首次平滑身份移交（`AdoptAndSync`）、
//! 运行时配置/策略热同步、刷新临时 PIN、踢出当前入站会话、外设驱动能力热广播与云端会话注销。
//!
//! @author kongweiguang

#[path = "../control_ipc_codec/mod.rs"]
pub(crate) mod codec;
mod config_patch;
mod config_persist;
#[path = "../control_ipc_revision.rs"]
mod revision;
mod snapshot;

pub use codec::{
    apply_hardware_codec_reprobe_report, apply_hardware_codec_reprobe_report_for_platform,
};
pub use config_persist::{should_refresh_lan_advertising, sync_lan_advertising_after_config};
pub use snapshot::build_snapshot;

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, ports::storage::SecretVault};
use nndesk_infrastructure::{HOST_CONTROL_PIPE_NAME, HostServiceRequest, HostServiceResponse};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use self::{
    config_patch::apply_config_patch,
    snapshot::{
        handle_adopt_and_sync, kick_all_incoming_sessions, kick_incoming_session,
        rebind_local_host, refresh_drivers_and_broadcast, rotate_pin,
    },
};
use crate::{cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY, headless_host::HeadlessHostRuntime};

/// 标记服务目录已完成桌面端老节点身份移交的状态文件名。
pub const IDENTITY_ADOPTED_MARKER_FILENAME: &str = ".identity_adopted";

/// 默认控制面管道名称再导出，便于服务运行器与测试统一引用。
pub fn default_control_pipe_name() -> &'static str {
    HOST_CONTROL_PIPE_NAME
}

/// 在系统服务 Worker 进程内运行控制面命名管道服务端，直到 `cancel` 或 `restart_trigger` 触发。
pub async fn run_host_control_pipe_server(
    pipe_name: &str,
    host: Arc<HeadlessHostRuntime>,
    restart_trigger: CancellationToken,
    enforce_console_session: bool,
    cancel: CancellationToken,
) -> Result<(), AppError> {
    #[cfg(windows)]
    {
        use nndesk_infrastructure::{
            create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
            write_host_ipc_frame,
        };
        use tracing::{debug, info};

        let mut next_server = create_host_control_pipe_server(pipe_name, true)?;
        info!(%pipe_name, "系统服务控制面命名管道已就绪");
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = restart_trigger.cancelled() => break,
                res = next_server.connect() => {
                    if let Err(err) = res {
                        warn!("控制面命名管道等待客户端连接异常：{err}");
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        next_server = create_host_control_pipe_server(pipe_name, false)?;
                        continue;
                    }
                    let mut connected = next_server;
                    next_server = create_host_control_pipe_server(pipe_name, false)?;
                    let host_conn = Arc::clone(&host);
                    let restart_conn = restart_trigger.clone();
                    tokio::spawn(async move {
                        if let Err(err) =
                            verify_host_control_pipe_client(&connected, enforce_console_session)
                        {
                            warn!("已拒绝未授权的控制面命名管道连接：{err}");
                            let _ = write_host_ipc_frame(
                                &mut connected,
                                &HostServiceResponse::Error {
                                    message: err.to_string(),
                                },
                            )
                            .await;
                            return;
                        }
                        let req: HostServiceRequest = match read_host_ipc_frame(&mut connected).await
                        {
                            Ok(Some(r)) => r,
                            Ok(None) => return,
                            Err(err) => {
                                debug!("读取控制面请求帧失败：{err}");
                                return;
                            }
                        };
                        let (resp, should_restart) =
                            execute_control_request(&host_conn, req).await;
                        let _ = write_host_ipc_frame(&mut connected, &resp).await;
                        drop(connected);
                        if should_restart {
                            info!("控制面身份移交完成，触发 Worker 优雅退出以由 Session 0 监管器无缝冷重启");
                            restart_conn.cancel();
                        }
                    });
                }
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (
            pipe_name,
            host,
            restart_trigger,
            enforce_console_session,
            cancel,
        );
        Ok(())
    }
}


/// 执行单条控制面请求，返回响应消息以及是否需要在刷出响应后触发 Worker 优雅重启。
pub async fn execute_control_request(
    host: &Arc<HeadlessHostRuntime>,
    request: HostServiceRequest,
) -> (HostServiceResponse, bool) {
    match request {
        HostServiceRequest::GetSnapshot => (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        ),
        HostServiceRequest::AdoptAndSync(payload) => handle_adopt_and_sync(host, payload).await,
        HostServiceRequest::UpdateConfig(patch) => match apply_config_patch(host, patch).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RotatePin => match rotate_pin(host) {
            Ok(pin) => (HostServiceResponse::PinRotated { pin }, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::KickSession { session_id } => {
            match kick_incoming_session(host, session_id).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::KickAllSessions => match kick_all_incoming_sessions(host).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RefreshDriversAndBroadcast => {
            refresh_drivers_and_broadcast(host).await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::ReprobeHardwareCodecs => {
            let _codec_guard = host.codec_mutation_lock.lock().await;
            match codec::reprobe_hardware_codecs_and_refresh(host, true).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::AwaitHardwareCodecProbe => {
            loop {
                let notified = host.codec_probe_settled.notified();
                if host.codec_probe_inflight.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
            let _codec_guard = host.codec_mutation_lock.lock().await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::RebindLocalHost {
            server_url,
            user_id,
            operation_id,
        } => match rebind_local_host(host, &server_url, user_id.as_deref(), operation_id).await {
            Ok(snapshot) => (HostServiceResponse::Snapshot(Box::new(snapshot)), false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::ClearCloudSession => {
            let _tx_guard = host.config_tx_lock.lock().await;
            if let Some(ref mgr) = host.cloud_sync {
                let had_session = mgr.has_session()
                    || host
                        .vault
                        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                        .await
                        .ok()
                        .flatten()
                        .is_some();
                if let Err(message) = mgr.clear_session().await {
                    return (HostServiceResponse::Error { message }, false);
                }
                // 登出后立即剥离旧账号自建中继/STUN/QAD 提示与额外根证书，避免残留到服务重启。
                if had_session && !host.loopback_only {
                    mgr.schedule_relay_rebind_and_sync(
                        Some(host.endpoint.relay_policy()),
                        false,
                        false,
                    );
                }
            } else if let Err(err) = host
                .vault
                .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
            {
                return (
                    HostServiceResponse::Error {
                        message: format!("清除服务 Vault 云端会话失败：{err}"),
                    },
                    false,
                );
            }
            (HostServiceResponse::Ok, false)
        }
    }
}

pub(super) fn identity_adopted_marker_path(host: &HeadlessHostRuntime) -> PathBuf {
    host.layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME)
}
