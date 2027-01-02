//! 主控端 Plane 3 持久化远程终端桥接实现（`DesktopTerminalBridge`）：
//! - **控制与输入双通道隔离（P2-2）**：`Open`/`Attach`/`Rename`/`Resize`/`Kill`/`ListSessions` 走独立有界控制通道，
//!   大容量粘贴 `Stdin` 分片走独立数据通道并在泵端 `biased;` 优先排空控制命令；
//! - **入队成功后提交与重连对账**：仅当 `ctrl_tx.try_send` 成功后才更新 `state.sessions`，
//!   并在重连后自动回放待决 `Kill`/`Resize`，避免幽灵会话、丢失关闭或旧缓存连接卡死；
//! - **陈旧缓存连接自动失效重试**：`open_bulk_stream` 在缓存复用连接上失败时调用 `evict_file_transport` 重试一次。
//!
//! @author kongweiguang

mod pump;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_proto::{
    BulkFrame, DeviceId, EndpointIdentity, RemoteTerminalFrame, validate_terminal_dimensions,
};
use nndesk_session_core::{
    BulkChannelKind, MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalOutputChunk, TerminalSessionInfo,
    ports::{
        system::{ClipboardPayload, ClipboardPort},
        transport::{BulkStream, PeerTransport},
    },
};
use nndesk_ui::{TerminalSessionBridge, i18n};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[cfg(test)]
use self::pump::apply_inbound_terminal_frame;
use self::pump::{spawn_clipboard_cache_sync, spawn_terminal_io_pump};
use crate::runtime::DesktopRuntime;

/// 控制命令专用有界通道容量（与高吞吐粘贴 `Stdin` 严格隔离）。
pub(super) const TERMINAL_CTRL_CHANNEL_CAPACITY: usize = 64;

#[derive(Default)]
pub(super) struct TerminalBridgeState {
    pub(super) sessions: Vec<TerminalSessionInfo>,
    pub(super) events: VecDeque<TerminalOutputChunk>,
    pub(super) clipboard_text: Option<String>,
    /// 已成功入队但尚未被远端 `SessionsListed` 确认消失的待决终止会话 ID。
    pub(super) pending_kills: HashSet<String>,
    /// 已成功入队待在重连时回放的最新终端尺寸 `(rows, cols)`。
    pub(super) pending_resizes: HashMap<String, (u16, u16)>,
}

/// 生产级持久化远程终端会话桥接器（连接 `TerminalView` 与 Plane 3 `RemoteTerminalFrame`）。
pub struct DesktopTerminalBridge {
    runtime: Arc<DesktopRuntime>,
    state: Arc<Mutex<TerminalBridgeState>>,
    ctrl_tx: mpsc::Sender<RemoteTerminalFrame>,
    stdin_tx: mpsc::Sender<RemoteTerminalFrame>,
    cancel: CancellationToken,
}

/// 打开远程终端 Plane 3 批量流；若复用缓存连接失败，则主动驱逐陈旧缓存并重连重试一次。
pub(super) async fn open_terminal_stream_with_retry(
    runtime: &Arc<DesktopRuntime>,
    device_id: DeviceId,
) -> Result<
    (
        EndpointIdentity,
        Arc<dyn PeerTransport>,
        Box<dyn BulkStream>,
    ),
    String,
> {
    let (ep, transport, from_cache) = runtime.get_or_connect_file_transport(device_id).await?;
    match transport
        .open_bulk_stream(BulkChannelKind::RemoteTerminal)
        .await
    {
        Ok(stream) => Ok((ep, transport, stream)),
        Err(first_err) if from_cache => {
            warn!(%device_id, error = %first_err, "缓存连接打开远程终端流失败，驱逐陈旧连接并重试一次");
            runtime.evict_file_transport(&ep);
            let (ep2, transport2, _) = runtime.get_or_connect_file_transport(device_id).await?;
            let stream = transport2
                .open_bulk_stream(BulkChannelKind::RemoteTerminal)
                .await
                .map_err(|err| format!("{}: {err}", i18n::t("tools.terminal.error.not_ready")))?;
            Ok((ep2, transport2, stream))
        }
        Err(err) => Err(format!(
            "{}: {err}",
            i18n::t("tools.terminal.error.not_ready")
        )),
    }
}

impl DesktopTerminalBridge {
    /// 在后台 Tokio 任务中建立（或复用）目标设备 Plane 3 `RemoteTerminal` 流，预拉取远端持久会话列表并返回就绪桥接句柄。
    pub async fn connect_and_prefetch(
        runtime: Arc<DesktopRuntime>,
        device_id: DeviceId,
    ) -> Result<Arc<Self>, String> {
        let (_ep, _transport, stream) =
            open_terminal_stream_with_retry(&runtime, device_id).await?;

        let mut initial_sessions = Vec::new();
        let mut initial_events = VecDeque::new();
        stream
            .send_frame(&BulkFrame::RemoteTerminal(
                RemoteTerminalFrame::ListSessions,
            ))
            .await
            .map_err(|err| format!("{}: {err}", i18n::t("tools.terminal.error.not_ready")))?;

        if let Ok(Ok(Some(BulkFrame::RemoteTerminal(frame)))) =
            tokio::time::timeout(Duration::from_secs(5), stream.recv_frame()).await
        {
            match frame {
                RemoteTerminalFrame::SessionsListed { sessions, .. } => {
                    initial_sessions = sessions;
                }
                RemoteTerminalFrame::Stdout {
                    session_id,
                    is_replay,
                    data,
                } => {
                    initial_events.push_back(TerminalOutputChunk::Stdout {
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
                    if exit_code < 0
                        && let Some(msg) = reason
                    {
                        let _ = stream.close().await;
                        return Err(msg);
                    }
                    initial_events.push_back(TerminalOutputChunk::Exited {
                        session_id,
                        exit_code,
                        reason,
                    });
                }
                _ => {}
            }
        }

        let initial_clip = match runtime.clipboard.read().await {
            Ok(Some(ClipboardPayload::Text(t))) => Some(t),
            _ => None,
        };

        let state = Arc::new(Mutex::new(TerminalBridgeState {
            sessions: initial_sessions,
            events: initial_events,
            clipboard_text: initial_clip,
            pending_kills: HashSet::new(),
            pending_resizes: HashMap::new(),
        }));
        let (ctrl_tx, ctrl_rx) = mpsc::channel(TERMINAL_CTRL_CHANNEL_CAPACITY);
        let (stdin_tx, stdin_rx) =
            mpsc::channel(nndesk_client_runtime::TERMINAL_CMD_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();

        spawn_terminal_io_pump(
            Arc::clone(&runtime),
            device_id,
            stream,
            ctrl_rx,
            stdin_rx,
            Arc::clone(&state),
            cancel.child_token(),
        );
        spawn_clipboard_cache_sync(
            Arc::clone(&runtime),
            Arc::clone(&state),
            cancel.child_token(),
        );

        Ok(Arc::new(Self {
            runtime,
            state,
            ctrl_tx,
            stdin_tx,
            cancel,
        }))
    }

    /// 终端窗口关闭时停止本地转发流与剪贴板同步（远端持久化 PTY 会话保持后台常驻不销毁）。
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }

    /// 向控制专用有界通道入队；队满或关闭时统一返回本地化错误且不提交本地状态变更。
    fn enqueue_control(&self, frame: RemoteTerminalFrame) -> Result<(), String> {
        self.ctrl_tx
            .try_send(frame)
            .map_err(|_| i18n::t("tools.terminal.error.not_ready").to_owned())
    }
}

impl TerminalSessionBridge for DesktopTerminalBridge {
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, String> {
        let _ = self.ctrl_tx.try_send(RemoteTerminalFrame::ListSessions);
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .clone())
    }

    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let alive_count = guard.sessions.iter().filter(|s| s.alive).count();
            if alive_count >= MAX_PERSISTENT_TERMINAL_SESSIONS {
                let max_str = MAX_PERSISTENT_TERMINAL_SESSIONS.to_string();
                return Err(i18n::tf(
                    "tools.terminal.error.limit_reached",
                    &[("max", &max_str)],
                ));
            }
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            name: name.clone(),
            shell: shell.clone().unwrap_or_else(|| "default".to_owned()),
            rows,
            cols,
            created_at_unix_secs: now_secs,
            alive: true,
        };
        info.validate().map_err(|e| e.to_string())?;

        // P2-2：先确认控制帧入队成功，再提交本地 `sessions` 快照，杜绝幽灵页签。
        self.enqueue_control(RemoteTerminalFrame::Open {
            session_id: session_id.clone(),
            name,
            shell,
            rows,
            cols,
        })?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_kills.remove(&session_id);
        guard.pending_resizes.insert(session_id, (rows, cols));
        guard.sessions.push(info.clone());
        Ok(info)
    }

    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        let exists = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .iter()
            .any(|s| s.session_id == session_id);
        if !exists {
            return Err(i18n::t("tools.terminal.error.not_found").to_owned());
        }
        self.enqueue_control(RemoteTerminalFrame::Attach {
            session_id: session_id.to_owned(),
            rows,
            cols,
        })?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .pending_resizes
            .insert(session_id.to_owned(), (rows, cols));
        let entry = guard
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
            .ok_or_else(|| i18n::t("tools.terminal.error.not_found").to_owned())?;
        entry.rows = rows;
        entry.cols = cols;
        Ok((entry.clone(), Vec::new()))
    }

    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), String> {
        let trimmed = new_name.trim().to_owned();
        if trimmed.is_empty() {
            return Err(i18n::t("tools.terminal.error.empty_name").to_owned());
        }
        self.enqueue_control(RemoteTerminalFrame::Rename {
            session_id: session_id.to_owned(),
            new_name: trimmed.clone(),
        })?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        {
            entry.name = trimmed;
        }
        Ok(())
    }

    fn send_stdin(&self, session_id: &str, data: Vec<u8>) -> Result<(), String> {
        self.stdin_tx
            .try_send(RemoteTerminalFrame::Stdin {
                session_id: session_id.to_owned(),
                data,
            })
            .map_err(|_| i18n::t("tools.terminal.error.not_ready").to_owned())
    }

    fn resize_session(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        validate_terminal_dimensions(rows, cols).map_err(|e| e.to_string())?;
        self.enqueue_control(RemoteTerminalFrame::Resize {
            session_id: session_id.to_owned(),
            rows,
            cols,
        })?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .pending_resizes
            .insert(session_id.to_owned(), (rows, cols));
        if let Some(entry) = guard
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        {
            entry.rows = rows;
            entry.cols = cols;
        }
        Ok(())
    }

    fn kill_session(&self, session_id: &str) -> Result<(), String> {
        self.enqueue_control(RemoteTerminalFrame::Kill {
            session_id: session_id.to_owned(),
        })?;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_resizes.remove(session_id);
        guard.pending_kills.insert(session_id.to_owned());
        guard.sessions.retain(|s| s.session_id != session_id);
        Ok(())
    }

    fn poll_events(&self) -> Vec<TerminalOutputChunk> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .events
            .drain(..)
            .collect()
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clipboard_text = Some(text.to_owned());
        let clip = Arc::clone(&self.runtime.clipboard);
        let payload = ClipboardPayload::Text(text.to_owned());
        self.runtime.runtime_handle.spawn(async move {
            if let Err(err) = clip.write(&payload).await {
                warn!("写入终端复制文本至系统剪贴板失败：{err}");
            }
        });
        Ok(())
    }

    fn read_clipboard_text(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clipboard_text
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn p2_2_control_commits_only_after_enqueue_and_survives_full_stdin() {
        let temp = tempfile::tempdir().unwrap();
        let layout = nndesk_platform::DataDirLayout::from_root(temp.path()).unwrap();
        let runtime = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
            .await
            .unwrap();
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(1);
        let (stdin_tx, _stdin_rx) = mpsc::channel(1);
        let bridge = DesktopTerminalBridge {
            runtime,
            state: Arc::new(Mutex::new(TerminalBridgeState::default())),
            ctrl_tx,
            stdin_tx,
            cancel: CancellationToken::new(),
        };
        // 填满 Stdin 数据通道后，控制通道仍可正常 Open 并提交会话。
        bridge.send_stdin("s1", vec![b'a'; 16]).unwrap();
        assert!(bridge.send_stdin("s1", vec![b'b'; 16]).is_err());
        let opened = bridge
            .open_session("s1".to_owned(), "main".to_owned(), None, 24, 80)
            .unwrap();
        assert_eq!(opened.session_id, "s1");
        assert_eq!(bridge.state.lock().unwrap().sessions.len(), 1);
        // 控制通道已满时，Open/Rename/Resize/Kill 失败且不得提前篡改本地 `sessions`。
        assert!(
            bridge
                .open_session("s2".to_owned(), "ghost".to_owned(), None, 24, 80)
                .is_err()
        );
        assert!(bridge.rename_session("s1", "renamed".to_owned()).is_err());
        assert!(bridge.resize_session("s1", 50, 100).is_err());
        assert!(bridge.kill_session("s1").is_err());
        {
            let guard = bridge.state.lock().unwrap();
            assert_eq!(guard.sessions.len(), 1);
            assert_eq!(guard.sessions[0].name, "main");
            assert_eq!((guard.sessions[0].rows, guard.sessions[0].cols), (24, 80));
            assert!(guard.pending_kills.is_empty());
        }
        assert!(matches!(
            ctrl_rx.try_recv().unwrap(),
            RemoteTerminalFrame::Open { session_id, .. } if session_id == "s1"
        ));
    }

    #[test]
    fn p2_2_reconcile_filters_pending_kills_and_applies_pending_resizes() {
        let state = Mutex::new(TerminalBridgeState::default());
        {
            let mut g = state.lock().unwrap();
            g.pending_kills.insert("dead".to_owned());
            g.pending_resizes.insert("live".to_owned(), (42, 132));
        }
        apply_inbound_terminal_frame(
            &state,
            RemoteTerminalFrame::SessionsListed {
                sessions: vec![
                    TerminalSessionInfo {
                        session_id: "dead".to_owned(),
                        name: "dead".to_owned(),
                        shell: "default".to_owned(),
                        rows: 24,
                        cols: 80,
                        created_at_unix_secs: 0,
                        alive: true,
                    },
                    TerminalSessionInfo {
                        session_id: "live".to_owned(),
                        name: "live".to_owned(),
                        shell: "default".to_owned(),
                        rows: 24,
                        cols: 80,
                        created_at_unix_secs: 0,
                        alive: true,
                    },
                ],
                max_sessions: MAX_PERSISTENT_TERMINAL_SESSIONS as u8,
            },
        );
        let g = state.lock().unwrap();
        assert_eq!(g.sessions.len(), 1);
        assert_eq!(g.sessions[0].session_id, "live");
        assert_eq!((g.sessions[0].rows, g.sessions[0].cols), (42, 132));
        assert!(g.pending_kills.contains("dead"));
        drop(g);

        // 当远端最终确认不再包含 `dead` 时，待决集合自动清理。
        apply_inbound_terminal_frame(
            &state,
            RemoteTerminalFrame::SessionsListed {
                sessions: vec![],
                max_sessions: MAX_PERSISTENT_TERMINAL_SESSIONS as u8,
            },
        );
        assert!(state.lock().unwrap().pending_kills.is_empty());
    }
}
