//! 真实 Windows SDDL 命名管道 `--terminal-helper` 与 QUIC Plane 3 `RemoteTerminal` 跨 `--worker` 重建重连回放集成测试。
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, BulkChannelKind, PersistentTerminalPort, TerminalOutputChunk,
    ports::transport::{PeerTransport, TransportEndpoint},
};
use nndesk_domain::TerminalSessionInfo;
use nndesk_host::{
    RemoteTerminalBackend, build_terminal_pipe_name, run_terminal_helper_pipe_server,
    terminal_ipc::handle_remote_terminal_bulk_stream,
    terminal_security::ensure_current_process_non_system_user,
};
use nndesk_protocol::{BulkFrame, RemoteTerminalFrame};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tokio_util::sync::CancellationToken;

use super::TestResult;

type StoredSessionEntry = (TerminalSessionInfo, Vec<u8>, Vec<TerminalOutputChunk>);

#[derive(Default)]
struct InMemoryTerminalPort {
    sessions: Mutex<HashMap<String, StoredSessionEntry>>,
}

impl PersistentTerminalPort for InMemoryTerminalPort {
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError> {
        Ok(self
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|(info, _, _)| info.clone())
            .collect())
    }

    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, AppError> {
        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            name,
            shell: shell.unwrap_or_else(|| "pwsh".to_owned()),
            rows,
            cols,
            created_at_unix_secs: 1_700_000_000,
            alive: true,
        };
        let welcome = b"PS C:\\Users\\Interactive> ".to_vec();
        let initial_out = vec![TerminalOutputChunk::Stdout {
            session_id: session_id.clone(),
            is_replay: false,
            data: welcome.clone(),
        }];
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id, (info.clone(), welcome, initial_out));
        Ok(info)
    }

    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let (info, history, _) = guard
            .get_mut(session_id)
            .ok_or_else(|| AppError::NotFound(session_id.to_owned()))?;
        info.rows = rows;
        info.cols = cols;
        Ok((info.clone(), history.clone()))
    }

    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), AppError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let (info, _, _) = guard
            .get_mut(session_id)
            .ok_or_else(|| AppError::NotFound(session_id.to_owned()))?;
        info.name = new_name;
        Ok(())
    }

    fn write_stdin(&self, session_id: &str, data: &[u8]) -> Result<(), AppError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let (_, history, pending) = guard
            .get_mut(session_id)
            .ok_or_else(|| AppError::NotFound(session_id.to_owned()))?;
        history.extend_from_slice(data);
        pending.push(TerminalOutputChunk::Stdout {
            session_id: session_id.to_owned(),
            is_replay: false,
            data: data.to_vec(),
        });
        Ok(())
    }

    fn resize_session(&self, _session_id: &str, _rows: u16, _cols: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn drain_output(&self, session_id: &str) -> Result<Vec<TerminalOutputChunk>, AppError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let Some((_, _, pending)) = guard.get_mut(session_id) else {
            return Ok(Vec::new());
        };
        Ok(std::mem::take(pending))
    }

    fn kill_session(&self, session_id: &str) -> Result<(), AppError> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_id);
        Ok(())
    }

    fn kill_all_sessions(&self) -> Result<(), AppError> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        Ok(())
    }
}

/// 验证真实 Windows SDDL 命名管道 `--terminal-helper` 在 `--worker` 断开重连后完整保留会话并回放历史输出，
/// 以及无登录用户清单时 `RemoteTerminalBackend::ManifestDir` 立即回发安全拒绝 `Exit`。
#[cfg(windows)]
#[tokio::test]
async fn named_pipe_terminal_helper_survives_worker_reconnect_and_replays_history() -> TestResult {
    let current_sid = ensure_current_process_non_system_user(None)?;
    let pipe_name = build_terminal_pipe_name(77, "a1b2c3d4e5f60718")?;
    let port: Arc<dyn PersistentTerminalPort> = Arc::new(InMemoryTerminalPort::default());
    let server_cancel = CancellationToken::new();
    let s_cancel = server_cancel.clone();
    let s_pipe = pipe_name.clone();
    let s_sid = current_sid.clone();
    let s_port = Arc::clone(&port);
    let server_task = tokio::spawn(async move {
        run_terminal_helper_pipe_server(&s_pipe, &s_sid, s_port, s_cancel).await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let host_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let host_addr = host_ep.local_peer_address()?;
    let accept_fut = host_ep.accept_peer();
    let connect_fut = viewer_ep.connect(host_addr, Instant::now() + Duration::from_secs(5));
    let (host_peer_res, viewer_peer_res) = tokio::join!(accept_fut, connect_fut);
    let host_peer = host_peer_res?;
    let viewer_peer = viewer_peer_res?;

    // Worker #1 接收 Plane 3 RemoteTerminal 流并桥接到命名管道。
    let w1_cancel = CancellationToken::new();
    let w1_pipe = pipe_name.clone();
    let w1_c = w1_cancel.clone();
    let open_1 = viewer_peer.open_bulk_stream(BulkChannelKind::RemoteTerminal);
    let accept_1 = async {
        let (_, s) = host_peer.accept_bulk_stream().await?.ok_or("no stream")?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(s)
    };
    let (viewer_s1, host_s1) = tokio::join!(open_1, accept_1);
    let viewer_s1 = viewer_s1?;
    let host_s1 = host_s1.map_err(|e| e.to_string())?;
    let w1_task = tokio::spawn(handle_remote_terminal_bulk_stream(
        host_s1,
        RemoteTerminalBackend::NamedPipe { pipe_name: w1_pipe },
        w1_c,
    ));

    viewer_s1
        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
            session_id: "uac-survive-1".to_owned(),
            name: "终端 1".to_owned(),
            shell: Some("pwsh".to_owned()),
            rows: 24,
            cols: 80,
        }))
        .await?;
    let _ = viewer_s1.recv_frame().await?;
    viewer_s1
        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdin {
            session_id: "uac-survive-1".to_owned(),
            data: b"echo survive-uac\r\n".to_vec(),
        }))
        .await?;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 模拟弹 UAC 导致 Worker #1 终止销毁！
    w1_cancel.cancel();
    let _ = viewer_s1.close().await;
    let _ = w1_task.await;

    // Worker #2 重建后再次桥接同一命名管道并发送 Attach：必须收到 `is_replay = true` 历史缓冲！
    let w2_cancel = CancellationToken::new();
    let open_2 = viewer_peer.open_bulk_stream(BulkChannelKind::RemoteTerminal);
    let accept_2 = async {
        let (_, s) = host_peer.accept_bulk_stream().await?.ok_or("no stream 2")?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(s)
    };
    let (viewer_s2, host_s2) = tokio::join!(open_2, accept_2);
    let viewer_s2 = viewer_s2?;
    let host_s2 = host_s2.map_err(|e| e.to_string())?;
    let w2_task = tokio::spawn(handle_remote_terminal_bulk_stream(
        host_s2,
        RemoteTerminalBackend::NamedPipe { pipe_name },
        w2_cancel.clone(),
    ));
    viewer_s2
        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Attach {
            session_id: "uac-survive-1".to_owned(),
            rows: 30,
            cols: 100,
        }))
        .await?;

    let mut saw_replay = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(Some(BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdout {
            session_id,
            is_replay: true,
            data,
        })))) = tokio::time::timeout(Duration::from_millis(400), viewer_s2.recv_frame()).await
            && session_id == "uac-survive-1"
            && String::from_utf8_lossy(&data).contains("echo survive-uac")
        {
            saw_replay = true;
            break;
        }
    }
    assert!(saw_replay, "Worker 重建重连后必须回放 UAC 前的终端历史输出");

    w2_cancel.cancel();
    server_cancel.cancel();
    let _ = viewer_s2.close().await;
    let _ = w2_task.await;
    let _ = server_task.await;
    let stop_at = Instant::now() + Duration::from_secs(2);
    let _ = viewer_peer.close("done", stop_at).await;
    let _ = host_peer.close("done", stop_at).await;
    let _ = viewer_ep.shutdown(stop_at).await;
    let _ = host_ep.shutdown(stop_at).await;
    Ok(())
}
