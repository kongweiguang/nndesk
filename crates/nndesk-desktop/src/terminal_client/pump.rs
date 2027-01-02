//! 远程终端异步 I/O 泵、双通道 `biased;` 优先级排空与断线待决状态对账。
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_proto::{BulkFrame, DeviceId, RemoteTerminalFrame};
use nndesk_session_core::{
    TerminalOutputChunk,
    ports::{
        system::{ClipboardPayload, ClipboardPort},
        transport::BulkStream,
    },
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{TerminalBridgeState, open_terminal_stream_with_retry};
use crate::runtime::DesktopRuntime;

/// 驱动远程终端控制通道与粘贴 `Stdin` 数据通道（控制命令 `biased;` 优先），
/// 并在闪断重连后按 `pending_kills` 与 `pending_resizes` 完整对账恢复。
pub(super) fn spawn_terminal_io_pump(
    runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    mut active_stream: Box<dyn BulkStream>,
    mut ctrl_rx: mpsc::Receiver<RemoteTerminalFrame>,
    mut stdin_rx: mpsc::Receiver<RemoteTerminalFrame>,
    state: Arc<Mutex<TerminalBridgeState>>,
    cancel: CancellationToken,
) {
    let rt_handle = runtime.runtime_handle.clone();
    rt_handle.spawn(async move {
        loop {
            let mut stdin_open = true;
            let stream_broken = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = active_stream.close().await;
                        return;
                    }
                    maybe_ctrl = ctrl_rx.recv() => match maybe_ctrl {
                        Some(frame) => {
                            if active_stream
                                .send_frame(&BulkFrame::RemoteTerminal(frame))
                                .await
                                .is_err()
                            {
                                break true;
                            }
                        }
                        None => {
                            let _ = active_stream.close().await;
                            return;
                        }
                    },
                    inbound = active_stream.recv_frame() => match inbound {
                        Ok(Some(BulkFrame::RemoteTerminal(frame))) => {
                            apply_inbound_terminal_frame(&state, frame);
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break true,
                    },
                    maybe_stdin = stdin_rx.recv(), if stdin_open => match maybe_stdin {
                        Some(frame) => {
                            if active_stream
                                .send_frame(&BulkFrame::RemoteTerminal(frame))
                                .await
                                .is_err()
                            {
                                break true;
                            }
                        }
                        None => stdin_open = false,
                    },
                }
            };

            let _ = active_stream.close().await;
            if !stream_broken || cancel.is_cancelled() {
                break;
            }

            // 底层连接闪断时自动重连（含陈旧缓存失效重试）并回放待决 Kill/Resize 与存活 Attach。
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(600)) => {}
            }
            let Ok((_, _, reconnected)) =
                open_terminal_stream_with_retry(&runtime, device_id).await
            else {
                continue;
            };
            active_stream = reconnected;
            let (pending_kills, active_tabs, pending_resizes) = {
                let guard = state.lock().unwrap_or_else(|p| p.into_inner());
                let kills: Vec<String> = guard.pending_kills.iter().cloned().collect();
                let tabs: Vec<(String, u16, u16)> = guard
                    .sessions
                    .iter()
                    .filter(|s| s.alive && !guard.pending_kills.contains(&s.session_id))
                    .map(|s| {
                        let (rows, cols) = guard
                            .pending_resizes
                            .get(&s.session_id)
                            .copied()
                            .unwrap_or((s.rows, s.cols));
                        (s.session_id.clone(), rows, cols)
                    })
                    .collect();
                let resizes: Vec<(String, u16, u16)> = guard
                    .pending_resizes
                    .iter()
                    .filter(|(sid, _)| !guard.pending_kills.contains(*sid))
                    .map(|(sid, &(r, c))| (sid.clone(), r, c))
                    .collect();
                (kills, tabs, resizes)
            };
            for sid in pending_kills {
                let _ = active_stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Kill {
                        session_id: sid,
                    }))
                    .await;
            }
            let _ = active_stream
                .send_frame(&BulkFrame::RemoteTerminal(
                    RemoteTerminalFrame::ListSessions,
                ))
                .await;
            for (sid, rows, cols) in active_tabs {
                let _ = active_stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Attach {
                        session_id: sid,
                        rows,
                        cols,
                    }))
                    .await;
            }
            for (sid, rows, cols) in pending_resizes {
                let _ = active_stream
                    .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Resize {
                        session_id: sid,
                        rows,
                        cols,
                    }))
                    .await;
            }
            debug!(%device_id, "远程终端批量流闪断后已完成待决状态对账与无损重附着");
        }
    });
}

/// 将远端入站终端帧合并到本地快照，并保留待决 `Kill`/`Resize` 防止旧列表回滚本地已提交意图。
pub(super) fn apply_inbound_terminal_frame(
    state: &Mutex<TerminalBridgeState>,
    frame: RemoteTerminalFrame,
) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    match frame {
        RemoteTerminalFrame::SessionsListed { mut sessions, .. } => {
            guard
                .pending_kills
                .retain(|sid| sessions.iter().any(|s| &s.session_id == sid));
            sessions.retain(|s| !guard.pending_kills.contains(&s.session_id));
            for item in &mut sessions {
                if let Some(&(rows, cols)) = guard.pending_resizes.get(&item.session_id) {
                    item.rows = rows;
                    item.cols = cols;
                }
            }
            guard
                .pending_resizes
                .retain(|sid, _| sessions.iter().any(|s| &s.session_id == sid));
            guard.sessions = sessions;
        }
        RemoteTerminalFrame::Stdout {
            session_id,
            is_replay,
            data,
        } => {
            guard.events.push_back(TerminalOutputChunk::Stdout {
                session_id,
                is_replay,
                data,
            });
        }
        RemoteTerminalFrame::Exit {
            session_id,
            exit_code,
            reason,
        } => {
            guard.pending_kills.remove(&session_id);
            guard.pending_resizes.remove(&session_id);
            if let Some(item) = guard
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
            {
                item.alive = false;
            }
            guard.events.push_back(TerminalOutputChunk::Exited {
                session_id,
                exit_code,
                reason,
            });
        }
        _ => {}
    }
}

/// 定期后台缓存系统剪贴板文本，确保终端窗口右键/快捷键粘贴零阻塞读取。
pub(super) fn spawn_clipboard_cache_sync(
    runtime: Arc<DesktopRuntime>,
    state: Arc<Mutex<TerminalBridgeState>>,
    cancel: CancellationToken,
) {
    let clip = Arc::clone(&runtime.clipboard);
    let rt_handle = runtime.runtime_handle.clone();
    rt_handle.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(600));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Ok(Some(ClipboardPayload::Text(text))) = clip.read().await {
                        state.lock().unwrap_or_else(|p| p.into_inner()).clipboard_text = Some(text);
                    }
                }
            }
        }
    });
}
