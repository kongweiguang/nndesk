//! 桌面内嵌被控端入站连接接受循环、鉴权拉起与会话回收（拆离自 `host_service.rs`）。
//
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use chrono::Utc;
use nndesk_net::{IrohPeerTransport, IrohTransportEndpoint};
use nndesk_proto::SessionId;
use nndesk_session_core::{ControlMessage, ShutdownDeadline, ports::transport::PeerTransport};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{HostRuntimeService, SESSION_RECLAIM_TIMEOUT};
use crate::{
    host_pumps::{RunningHostSession, spawn_session_pumps},
    shared_peer::{SharedPeerTransport, format_media_start_failure},
};

impl HostRuntimeService {
    /// 持续接受 Iroh 入站 `nndesk/1` 连接；仅持 `Weak<Self>` 避免 `accept_task -> Arc<Self> -> accept_task` 强引用环。
    pub(super) async fn run_accept_loop(
        weak_self: std::sync::Weak<Self>,
        endpoint: Arc<IrohTransportEndpoint>,
        cancel: CancellationToken,
    ) {
        loop {
            let peer = tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = endpoint.accept_peer() => match accepted {
                    Ok(peer) => Arc::new(peer),
                    Err(err) => {
                        if cancel.is_cancelled() || endpoint.is_closed() {
                            break;
                        }
                        warn!("被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let Some(svc) = weak_self.upgrade() else {
                break;
            };
            let svc_for_task = Arc::clone(&svc);
            let task = tokio::spawn(async move {
                svc_for_task.handle_accepted_peer(peer).await;
            });
            let mut tasks = svc.accepted_tasks.lock().unwrap_or_else(|p| p.into_inner());
            tasks.retain(|handle| !handle.is_finished());
            tasks.push(task);
        }
    }

    /// 对单条已建立的 Iroh 连接执行应用层握手、鉴权、协商，并在成功后拉起受管媒体与四平面任务。
    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        let maybe_hook = self
            .pre_handshake_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = maybe_hook {
            hook(peer.remote_endpoint_id()).await;
        }

        let handshake_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let mut record = match self
            .deps
            .orchestrator
            .handle_incoming_peer(shared, Utc::now(), handshake_deadline)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                debug!("入站连接未通过握手或鉴权：{err}");
                return;
            }
        };
        struct StartingPeerMapGuard<'a> {
            map: &'a StdMutex<HashMap<SessionId, Arc<IrohPeerTransport>>>,
            session_id: SessionId,
            armed: bool,
        }
        impl Drop for StartingPeerMapGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.map
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&self.session_id);
                }
            }
        }
        self.starting_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(record.session_id, Arc::clone(&peer));
        let mut starting_peer_guard = StartingPeerMapGuard {
            map: &self.starting_peers,
            session_id: record.session_id,
            armed: true,
        };

        let is_video_session = record.is_desktop_video_session();
        // 仅桌面视频会话全程持有 desktop_media_gate，确保旧会话 DXGI 句柄完全释放后再启新采集器；
        // 免视频轻量工具连接不触碰此门，绝不被慢速媒体拆建阻塞。
        let _desktop_media_guard = if is_video_session {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&record.session_id);
                    return;
                }
                guard = self.desktop_media_gate.lock() => Some(guard),
            }
        } else {
            None
        };

        if is_video_session {
            self.reap_stale_sessions().await;
        } else if record.owns_interactive_slot() {
            // 交互式单应用接管桌面会话时仅在确有陈旧桌面会话待回收时借用互斥门。
            let has_stale_desktop = {
                let live_ids: HashSet<SessionId> = self
                    .deps
                    .orchestrator
                    .active_sessions()
                    .into_iter()
                    .map(|r| r.session_id)
                    .collect();
                let guard = self.active_sessions.lock().await;
                guard.iter().any(|(sid, sess)| {
                    sess.is_desktop_video_session()
                        && (!live_ids.contains(sid) || sess.is_cancelled())
                })
            };
            if has_stale_desktop {
                let _gate = tokio::select! {
                    _ = self.cancel.cancelled() => {
                        self.starting_peers
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&record.session_id);
                        return;
                    }
                    guard = self.desktop_media_gate.lock() => guard,
                };
                self.reap_stale_sessions().await;
            }
        }

        info!(
            session_id = %record.session_id,
            peer = %record.peer_endpoint.short_label(),
            video_free = !record.owns_interactive_slot(),
            codec = ?record.negotiated.selected_codec,
            "被控端入站会话握手完成，启动受管管线"
        );

        let pump_hooks = self.snapshot_pump_hooks();
        if is_video_session {
            peer.set_video_backpressure_hub(Arc::clone(&self.video_backpressure_hub));
        }
        // 对桌面视频会话，在建立 DXGI 采集前提前启用防休眠并主动发送亮屏唤醒脉冲，
        // 避免显示器处于熄屏低功耗态时首帧 DuplicateOutput 直接返回 0x80070005。
        if is_video_session && self.deps.sleep_inhibitor.is_some() {
            let existing_desktop = self
                .active_sessions
                .lock()
                .await
                .values()
                .filter(|s| !s.is_video_free())
                .count();
            self.sync_sleep_inhibition(existing_desktop.saturating_add(1));
            let _ = tokio::task::spawn_blocking(nndesk_media::wake_windows_display).await;
        }

        // 保留原始 `prefer_hardware_encoder` 与 `prefer_vram_zero_copy` 传入会话控制上下文；
        // 当前实时能力门控在 `spawn_session_pumps` 启动边界与每次热操作中动态裁决，避免首次无硬编永久锁死后续重测恢复。
        let mut session_deps = self.deps.clone();
        let prepare_result = if is_video_session {
            self.prepare_headless_display_after_auth(&mut record, &mut session_deps, peer.as_ref())
                .await
        } else {
            Ok(())
        };
        let started = match prepare_result {
            Ok(()) => {
                spawn_session_pumps(
                    &session_deps,
                    &self.cancel,
                    record.clone(),
                    Arc::clone(&peer),
                    pump_hooks,
                )
                .await
            }
            Err(err) => Err(err),
        };
        match started {
            Ok(running) => {
                let sid = running.session_id();
                let is_video_free = running.is_video_free();
                let reclaim_notify = running.reclaim_token();
                // 写入 active_sessions 前复核 orchestrator 仍保有该会话；若建泵期间已被更新会话顶替，
                // 在仍持 desktop_media_gate 的状态下立即关闭回收，严防僵尸登记与 DXGI 句柄泄漏。
                let orchestrator_sessions = self.deps.orchestrator.active_sessions();
                if !orchestrator_sessions
                    .iter()
                    .any(|rec| rec.session_id == sid)
                {
                    let same_peer_still_active = orchestrator_sessions.iter().any(|rec| {
                        rec.is_desktop_video_session() && rec.peer_endpoint == record.peer_endpoint
                    });
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&sid);
                    if is_video_session {
                        let desktop_count = self
                            .active_sessions
                            .lock()
                            .await
                            .values()
                            .filter(|s| !s.is_video_free())
                            .count();
                        self.sync_sleep_inhibition(desktop_count);
                        self.release_headless_display_for_session(sid);
                    }
                    let deadline = ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT);
                    if same_peer_still_active {
                        running.shutdown_for_reconnect(deadline).await;
                    } else {
                        running.shutdown(deadline).await;
                    }
                    debug!(%sid, "建泵期间会话已被顶替，已直接关闭回收而不写入活跃表");
                    return;
                }
                // 闭合 `spawn_session_pumps` 首次发包与插入活跃表之间的能力更新窗口，仍由同一串行发布任务发送。
                let (previous, desktop_count, catchup_notify) = {
                    let mut guard = self.active_sessions.lock().await;
                    let current_bits = nndesk_proto::encode_host_video_capability_bits(
                        &self.deps.orchestrator.host_capabilities(),
                    );
                    let notify = running.video_caps_notify_if_stale(current_bits);
                    let prev = guard.insert(sid, running);
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&sid);
                    starting_peer_guard.armed = false;
                    let count = guard.values().filter(|s| !s.is_video_free()).count();
                    (prev, count, notify)
                };
                if let Some(notify) = catchup_notify {
                    notify.notify_one();
                }
                self.sync_sleep_inhibition(desktop_count);
                if !is_video_free {
                    self.notify_sessions_changed();
                }
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let svc_weak = Arc::downgrade(&self);
                let host_cancel = self.cancel.clone();
                let reclaim_task = tokio::spawn(async move {
                    tokio::select! {
                        _ = host_cancel.cancelled() => return,
                        _ = reclaim_notify.cancelled() => {}
                    }
                    if let Some(svc_reap) = svc_weak.upgrade() {
                        svc_reap.reclaim_session(sid).await;
                    }
                });
                let mut reclaim_tasks =
                    self.reclaim_tasks.lock().unwrap_or_else(|p| p.into_inner());
                reclaim_tasks.retain(|handle| !handle.is_finished());
                reclaim_tasks.push(reclaim_task);
            }
            Err(err) => {
                self.starting_peers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&record.session_id);
                self.release_headless_display_for_session(record.session_id);
                if is_video_session {
                    let desktop_count = self
                        .active_sessions
                        .lock()
                        .await
                        .values()
                        .filter(|s| !s.is_video_free())
                        .count();
                    self.sync_sleep_inhibition(desktop_count);
                }
                let readable_reason = format_media_start_failure(&err);
                warn!(session_id = %record.session_id, "启动被控端会话媒体管线失败：{err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.send_control(&ControlMessage::SessionClosing {
                        reason: readable_reason.clone(),
                    }),
                )
                .await;
                let _ = self
                    .deps
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        &readable_reason,
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
            }
        }
    }

    /// 宿主编码能力矩阵变更后通知全部活跃桌面视频会话的串行发布任务重通告 `PeerCapabilitiesExt`。
    ///
    /// 优先无阻塞 `try_lock` 采集唤醒句柄并立即释放会话表锁；
    /// 若锁竞争，则借用传入运行时句柄（或当前 Tokio 运行时）异步采集句柄后再唤醒，绝不在持锁期间等待网络 I/O。
    #[doc(hidden)]
    pub fn broadcast_peer_capabilities_ext(&self, runtime: Option<&tokio::runtime::Handle>) {
        let current_handle = tokio::runtime::Handle::try_current().ok();
        let handle = runtime.or(current_handle.as_ref());
        if let Ok(guard) = self.active_sessions.try_lock() {
            let notifies: Vec<_> = guard
                .values()
                .filter_map(RunningHostSession::video_caps_notify)
                .collect();
            drop(guard);
            for notify in notifies {
                notify.notify_one();
            }
            return;
        }
        if let Some(rt) = handle {
            let sessions = Arc::clone(&self.active_sessions);
            rt.spawn(async move {
                let notifies: Vec<_> = {
                    let guard = sessions.lock().await;
                    guard
                        .values()
                        .filter_map(RunningHostSession::video_caps_notify)
                        .collect()
                };
                for notify in notifies {
                    notify.notify_one();
                }
            });
        }
    }

    /// 摘除并有界关闭单个已退出入站会话的 `HostMediaRunner` 与全部后台任务（并发幂等），返回是否实际移除。
    ///
    /// 锁序约束：`desktop_media_gate -> active_sessions -> starting_peers`；仅桌面视频会话获取互斥门，
    /// 保证释放采集线程（join）完成前新桌面会话无法调用 `DuplicateOutput`，且不阻塞免视频工具连接。
    pub(super) async fn reclaim_session(&self, session_id: SessionId) -> bool {
        let is_desktop_video = {
            let guard = self.active_sessions.lock().await;
            guard
                .get(&session_id)
                .is_some_and(RunningHostSession::is_desktop_video_session)
        };
        let _desktop_media_guard = if is_desktop_video {
            Some(self.desktop_media_gate.lock().await)
        } else {
            None
        };
        let (removed, desktop_count) = {
            let mut guard = self.active_sessions.lock().await;
            self.starting_peers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session_id);
            let r = guard.remove(&session_id);
            let count = guard.values().filter(|s| !s.is_video_free()).count();
            (r, count)
        };
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.sync_sleep_inhibition(desktop_count);
        self.release_headless_display_for_session(session_id);
        if let Some(session) = removed {
            let was_video_free = session.is_video_free();
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
            let _ = self
                .deps
                .orchestrator
                .disconnect_session(
                    session_id,
                    "session exited",
                    ShutdownDeadline::from_timeout(Duration::from_secs(1)),
                )
                .await;
            debug!(%session_id, "已自动回收退出或被顶替的被控端会话资源");
            if !was_video_free {
                self.notify_sessions_changed();
            }
            true
        } else {
            false
        }
    }

    /// `Drop` 兜底路径：仅当 `shutdown()` 尚未完成时尽力同步恢复系统与设备状态，避免异常退出遗留锁定或虚拟屏。
    pub(super) fn emergency_restore_on_drop(&self) {
        if !self
            .shutdown_completed
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.headless_display.clear_all();
            self.sync_sleep_inhibition(0);
            if let Some(ref audio_ep) = self.deps.audio_endpoint {
                let _ = audio_ep.restore_original_default_mic();
            }
            if let Some(port) = self.headless_display.port() {
                use nndesk_session_core::ports::media::VirtualDisplayPort;
                let _ = port.restore_all();
            }
            let _ = self.deps.system_control.force_release_input_lock();
            let _ = self.deps.system_control.reconcile_security_resources();
            let _ = self.deps.system_control.restore_display_settings();
        }
    }
}
