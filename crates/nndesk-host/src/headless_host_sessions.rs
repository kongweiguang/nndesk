//! 无头被控端入站连接受理、单会话泵托管、过期回收与停机清理生命周期（`headless_host` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline,
    ports::transport::{LanDiscovery, PeerTransport, TransportEndpoint},
};
use nndesk_domain::SessionId;
use nndesk_media::{
    CaptureFactory, has_audio_capture_endpoint, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{IrohPeerTransport, IrohTransportEndpoint};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::{HeadlessHostRuntime, SESSION_RECLAIM_TIMEOUT};
use crate::{
    session_pumps::{RunningHostSession, spawn_session_pumps_with_loopback},
    shared_peer::{SharedPeerTransport, display_infos_to_descriptors, format_media_start_failure},
};

impl HeadlessHostRuntime {
    /// 持续接受入站连接；仅持 `Weak<Self>` 避免 `accept_task -> Arc<Self> -> accept_task` 强引用环。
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
                        warn!("无头被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let Some(host) = weak_self.upgrade() else {
                break;
            };
            let host_for_task = Arc::clone(&host);
            let task = tokio::spawn(async move {
                host_for_task.handle_accepted_peer(peer).await;
            });
            let mut tasks = host
                .accepted_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            tasks.retain(|handle| !handle.is_finished());
            tasks.push(task);
        }
    }

    /// 先完成鉴权和互斥准入，防止探测连接触发唤屏、音频探测或显示器变更。
    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        if let Some(ref mgr) = self.cloud_sync {
            mgr.refresh_trust_for_incoming_peer(&peer.remote_endpoint_id())
                .await;
        }
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let mut record = match self
            .orchestrator
            .handle_incoming_peer(shared, Utc::now(), deadline)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                debug!("无头被控端入站握手或鉴权未通过：{err}");
                return;
            }
        };
        let is_desktop_video_session = record.is_desktop_video_session();
        // 仅桌面视频会话全程持有 desktop_media_gate，确保旧会话 DXGI 句柄完全释放后再启新采集器；
        // 免视频轻量工具连接不触碰此门，绝不被慢速媒体拆建阻塞。
        let _desktop_media_guard = if is_desktop_video_session {
            tokio::select! {
                _ = self.cancel.cancelled() => return,
                guard = self.desktop_media_gate.lock() => Some(guard),
            }
        } else {
            None
        };
        if is_desktop_video_session {
            self.reap_stale_sessions().await;
            self.sync_interactive_sleep();
        } else if record.owns_interactive_slot() {
            let has_stale_desktop = {
                let live_ids: HashSet<SessionId> = self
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
                    _ = self.cancel.cancelled() => return,
                    guard = self.desktop_media_gate.lock() => guard,
                };
                self.reap_stale_sessions().await;
            }
            self.sync_interactive_sleep();
        }
        let mut effective_deps = self.pump_deps.clone();
        effective_deps.allow_file_transfer = self.allow_file_transfer.load(Ordering::Relaxed);
        let hw_enabled = self.effective_session_prefer_hardware_encoder();
        effective_deps.prefer_hardware_encoder = hw_enabled;
        effective_deps.prefer_vram_zero_copy = self.pump_deps.prefer_vram_zero_copy && hw_enabled;
        if !self.loopback_only {
            effective_deps.download_dir =
                resolve_runtime_download_dir(&self.pump_deps.download_dir);
        }
        if is_desktop_video_session && self.sleep_inhibitor.is_some() {
            let refresh_displays = effective_deps.displays_override.is_none();
            let enable_audio = effective_deps.enable_audio_capture;
            if let Ok((live_displays, sys_audio, mic_ok, intercom_ok)) =
                tokio::task::spawn_blocking(move || {
                    let _ = nndesk_media::wake_windows_display();
                    let displays = if refresh_displays {
                        CaptureFactory::enumerate_displays().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    (
                        displays,
                        enable_audio && has_audio_capture_endpoint(),
                        has_paired_virtual_mic_endpoint(),
                        has_audio_playback_endpoint(),
                    )
                })
                .await
            {
                if refresh_displays && !live_displays.is_empty() {
                    let expected_device_name = self
                        .orchestrator
                        .displays()
                        .into_iter()
                        .find(|display| display.id == record.active_display_id)
                        .map(|display| display.name);
                    let previous_target = (
                        record.negotiated.display_id,
                        record.negotiated.width,
                        record.negotiated.height,
                    );
                    self.orchestrator
                        .update_displays(display_infos_to_descriptors(&live_displays));
                    effective_deps.displays = live_displays;
                    if let Some(current_record) =
                        self.orchestrator.reconcile_startup_capture_target(
                            record.session_id,
                            expected_device_name.as_deref(),
                        )
                    {
                        if previous_target
                            != (
                                current_record.negotiated.display_id,
                                current_record.negotiated.width,
                                current_record.negotiated.height,
                            )
                        {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(1),
                                peer.send_control(&ControlMessage::NegotiateStream(
                                    current_record.negotiated.clone(),
                                )),
                            )
                            .await;
                        }
                        record = current_record;
                    }
                }
                let mut caps = self.orchestrator.platform_capabilities();
                caps.supports_system_audio = sys_audio;
                caps.supports_mic_passthrough = mic_ok;
                caps.supports_voice_intercom = intercom_ok;
                self.orchestrator.set_platform_capabilities(caps);
            }
        }

        if is_desktop_video_session {
            peer.set_video_backpressure_hub(Arc::clone(&self.video_backpressure_hub));
            if let Err(err) = self
                .prepare_headless_display_after_auth(
                    &mut record,
                    &mut effective_deps,
                    peer.as_ref(),
                )
                .await
            {
                self.release_headless_display_for_session(record.session_id);
                let readable_reason = format_media_start_failure(&err);
                warn!(session_id = %record.session_id, "准备无头被控端虚拟显示器失败：{err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.send_control(&ControlMessage::SessionClosing {
                        reason: readable_reason.clone(),
                    }),
                )
                .await;
                let _ = self
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        &readable_reason,
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
                if record.owns_interactive_slot() {
                    self.sync_interactive_sleep();
                }
                return;
            }
        }

        match spawn_session_pumps_with_loopback(
            &effective_deps,
            &self.cancel,
            record.clone(),
            Arc::clone(&peer),
            self.loopback_only,
        )
        .await
        {
            Ok(running) => {
                let sid = running.session_id();
                let reclaim_notify = running.reclaim_token();
                // 写入 active_sessions 前复核 orchestrator 仍保有该会话；若建泵期间已被更新会话顶替，
                // 在仍持 desktop_media_gate 的状态下立即关闭回收，严防僵尸登记与 DXGI 句柄泄漏。
                let orchestrator_sessions = self.orchestrator.active_sessions();
                if !orchestrator_sessions
                    .iter()
                    .any(|rec| rec.session_id == sid)
                {
                    let same_peer_still_active = orchestrator_sessions.iter().any(|rec| {
                        rec.is_desktop_video_session() && rec.peer_endpoint == record.peer_endpoint
                    });
                    if is_desktop_video_session {
                        self.release_headless_display_for_session(sid);
                    }
                    if record.owns_interactive_slot() {
                        self.sync_interactive_sleep();
                    }
                    let deadline = ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT);
                    if same_peer_still_active {
                        running.shutdown_for_reconnect(deadline).await;
                    } else {
                        running.shutdown(deadline).await;
                    }
                    debug!(%sid, "无头宿主建泵期间会话已被顶替，已直接关闭回收而不写入活跃表");
                    return;
                }
                // 闭合 `spawn_session_pumps_with_loopback` 首次发包与插入活跃表之间的能力更新窗口，仍由同一串行发布任务发送。
                let (previous, catchup_notify) = {
                    let mut guard = self.active_sessions.lock().await;
                    let current_bits = nndesk_protocol::encode_host_video_capability_bits(
                        &self.orchestrator.host_capabilities(),
                    );
                    let notify = running.video_caps_notify_if_stale(current_bits);
                    (guard.insert(sid, running), notify)
                };
                if let Some(notify) = catchup_notify {
                    notify.notify_one();
                }
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let host_weak = Arc::downgrade(&self);
                let host_cancel = self.cancel.clone();
                let reclaim_task = tokio::spawn(async move {
                    tokio::select! {
                        _ = host_cancel.cancelled() => return,
                        _ = reclaim_notify.cancelled() => {}
                    }
                    if let Some(host_reap) = host_weak.upgrade() {
                        host_reap.reclaim_session(sid).await;
                    }
                });
                let mut reclaim_tasks =
                    self.reclaim_tasks.lock().unwrap_or_else(|p| p.into_inner());
                reclaim_tasks.retain(|handle| !handle.is_finished());
                reclaim_tasks.push(reclaim_task);
            }
            Err(err) => {
                if is_desktop_video_session {
                    self.release_headless_display_for_session(record.session_id);
                }
                let readable_reason = format_media_start_failure(&err);
                warn!(session_id = %record.session_id, "启动无头被控端会话媒体管线失败：{err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.send_control(&ControlMessage::SessionClosing {
                        reason: readable_reason.clone(),
                    }),
                )
                .await;
                let _ = self
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        &readable_reason,
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
                if record.owns_interactive_slot() {
                    self.sync_interactive_sleep();
                }
            }
        }
    }

    /// 以已鉴权的所有权表为准，避免工具连接和旧泵延迟退出导致防休眠计数失真。
    fn sync_interactive_sleep(&self) {
        let count = self
            .orchestrator
            .active_sessions()
            .iter()
            .filter(|record| record.owns_interactive_slot())
            .count();
        self.sync_sleep_inhibition(count);
    }

    /// 仅交互会话影响防休眠，避免工具断开覆盖正在启动的视频会话。
    ///
    /// 锁序约束：`desktop_media_gate -> active_sessions`；仅桌面视频会话获取互斥门，
    /// 保证释放采集线程（join）完成前新桌面会话无法调用 `DuplicateOutput`，且不阻塞免视频工具连接。
    pub(crate) async fn reclaim_session(&self, session_id: SessionId) {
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
        let removed = self.active_sessions.lock().await.remove(&session_id);
        if let Some(session) = removed {
            if session.interactive {
                self.sync_interactive_sleep();
                self.release_headless_display_for_session(session_id);
            }
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
    }

    /// 宿主编码能力矩阵变更后通知全部活跃桌面视频会话的串行发布任务重通告 `PeerCapabilitiesExt`。
    ///
    /// 锁顺序约束：调用方绝不可持有 `runtime_prefs` 锁；优先非阻塞 `try_lock` 采集唤醒句柄并立即释放会话表锁，
    /// 若锁竞争且存在 Tokio 运行时则异步采集句柄后再唤醒，绝不在持有 `active_sessions` 锁期间等待网络 I/O。
    pub(crate) fn broadcast_peer_capabilities_ext(&self) {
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
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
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

    /// 旧泵可能与新代次短暂并存，因此不能按泵总数开启防休眠。
    async fn reap_stale_sessions(&self) {
        let active_sessions = self.orchestrator.active_sessions();
        let live_ids: HashSet<SessionId> =
            active_sessions.iter().map(|rec| rec.session_id).collect();
        let active_desktop_peers: HashSet<_> = active_sessions
            .into_iter()
            .filter(|rec| rec.is_desktop_video_session())
            .map(|rec| rec.peer_endpoint)
            .collect();
        let stale: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !live_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect()
        };
        for session in stale {
            let sid = session.session_id();
            let same_peer_still_active =
                active_desktop_peers.contains(&session.peer().remote_endpoint_id());
            let deadline = ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT);
            if same_peer_still_active {
                session.shutdown_for_reconnect(deadline).await;
            } else {
                // 跨设备接管或彻底断线必须走完整停机以还原移动端视口自适应账本。
                session.shutdown(deadline).await;
            }
            self.release_headless_display_for_session(sid);
        }
    }

    /// 仅在入站视频会话鉴权通过后核验是否存在活跃显示器；若为无头主机（且无测试覆盖）则自动挂载虚拟主屏并同步拓扑。
    async fn prepare_headless_display_after_auth(
        &self,
        record: &mut nndesk_application::HostSessionRecord,
        effective_deps: &mut crate::session_pumps::SessionPumpDeps,
        peer: &dyn PeerTransport,
    ) -> Result<(), AppError> {
        if effective_deps.displays_override.is_some() || !effective_deps.displays.is_empty() {
            return Ok(());
        }
        let live_before = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if !live_before.is_empty() {
            self.orchestrator
                .update_displays(display_infos_to_descriptors(&live_before));
            effective_deps.displays = live_before;
            return Ok(());
        }
        match self
            .headless_display
            .ensure_display_after_auth(
                record.session_id,
                record.negotiated.width,
                record.negotiated.height,
                record.negotiated.target_fps,
                false,
            )
            .await
        {
            Ok(true) => {
                let expected_device_name = self
                    .orchestrator
                    .displays()
                    .into_iter()
                    .find(|display| display.id == record.active_display_id)
                    .map(|display| display.name);
                let latest = crate::headless_display_guard::wait_and_publish_headless_displays(
                    &self.orchestrator,
                    peer,
                )
                .await?;
                if latest.is_empty() {
                    return Err(AppError::Media(
                        "无头虚拟主屏挂载后未枚举到可用显示器".to_owned(),
                    ));
                }
                self.orchestrator
                    .reconcile_startup_capture_target(
                        record.session_id,
                        expected_device_name.as_deref(),
                    )
                    .ok_or_else(|| AppError::NotFound("显示拓扑刷新后会话已结束".to_owned()))?;
                effective_deps.displays = latest;
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(err) => Err(crate::headless_display_guard::map_headless_mount_failure(
                &err,
            )),
        }
    }

    /// 会话断开或媒体启动失败时始终释放无头虚拟主屏引用；末个会话归零后在锁内实时探测常驻开关决定是否延迟回收。
    fn release_headless_display_for_session(&self, session_id: SessionId) {
        let orchestrator = Arc::clone(&self.orchestrator);
        let orchestrator_keep = Arc::clone(&self.orchestrator);
        self.headless_display.release_session_with_keep_probe(
            session_id,
            move || orchestrator_keep.keep_virtual_displays_on_disconnect(),
            self.cancel.clone(),
            move || {
                orchestrator
                    .active_sessions()
                    .into_iter()
                    .filter(|r| r.is_desktop_video_session())
                    .count()
            },
        );
    }

    /// 关闭「断开远控后保留虚拟显示器」后触发暂缓回收的空闲无头主虚拟屏回收检查。
    pub(crate) fn reclaim_deferred_headless_display_if_idle(&self) -> bool {
        let orchestrator = Arc::clone(&self.orchestrator);
        let orchestrator_keep = Arc::clone(&self.orchestrator);
        self.headless_display.schedule_deferred_reclaim_if_idle(
            self.cancel.clone(),
            move || {
                orchestrator
                    .active_sessions()
                    .into_iter()
                    .filter(|r| !r.peer_capabilities.supported_codecs.is_empty())
                    .count()
            },
            move || orchestrator_keep.keep_virtual_displays_on_disconnect(),
        )
    }

    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.cancel.cancel();
        if let Some(handle) = self.accept_task.lock().await.take() {
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }

        // 先收束已接纳但仍在首帧验证/媒体启动中的连接任务，防止停机返回后再插入遗留会话。
        let accepted_tasks: Vec<tokio::task::JoinHandle<()>> = self
            .accepted_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        drain_and_join_tasks(accepted_tasks, deadline).await;

        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.headless_display.clear_all();
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }

        // 在 orchestrator.shutdown_all 与 endpoint.shutdown 前有界收束异步回收任务，消除停机期并发析构竞态。
        let reclaim_tasks: Vec<tokio::task::JoinHandle<()>> = self
            .reclaim_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        drain_and_join_tasks(reclaim_tasks, deadline).await;

        let orch_res = self.orchestrator.shutdown_all(deadline).await;
        if let Some(ref mgr) = self.cloud_sync {
            mgr.shutdown().await;
        }
        if let Some(mdns) = &self.lan_discovery {
            let _ = mdns.stop_advertising().await;
        }
        let ep_res = self.endpoint.shutdown(deadline.as_instant()).await;
        if let Some(ref audio_ep) = self.audio_endpoint {
            let _ = audio_ep.restore_original_default_mic();
        }
        let vdisp_res = self.virtual_display.restore_all();
        let sec_res = self.system_control.reconcile_security_resources();
        self.shutdown_completed.store(true, Ordering::SeqCst);

        orch_res.and(ep_res).and(vdisp_res).and(sec_res)
    }
}

impl Drop for HeadlessHostRuntime {
    fn drop(&mut self) {
        // 同步非阻塞地取消监听并中止全部任务与活跃会话（严禁调用 block_on / block_in_place），
        // 避免未显式调用 shutdown() 直接释放 Arc<HeadlessHostRuntime> 时拖死 current_thread 运行时析构。
        self.cancel.cancel();
        if let Ok(mut accept_guard) = self.accept_task.try_lock()
            && let Some(handle) = accept_guard.take()
        {
            handle.abort();
        }
        {
            let mut tasks = self
                .accepted_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        {
            let mut reclaim_tasks = self.reclaim_tasks.lock().unwrap_or_else(|p| p.into_inner());
            for handle in reclaim_tasks.drain(..) {
                handle.abort();
            }
        }
        if let Ok(mut sessions_guard) = self.active_sessions.try_lock() {
            for (_, session) in sessions_guard.drain() {
                session.cancel_and_abort_for_drop();
            }
        }
        if !self.shutdown_completed.load(Ordering::SeqCst) {
            if let Some(ref inh) = self.sleep_inhibitor {
                let _ = inh.set_inhibited(false, "host runtime dropped");
            }
            if let Some(ref audio_ep) = self.audio_endpoint {
                let _ = audio_ep.restore_original_default_mic();
            }
            let _ = self.virtual_display.restore_all();
            if let Err(err) = self.system_control.force_release_input_lock() {
                tracing::warn!("无头宿主退出强制解除物理输入锁失败，保留恢复责任：{err}");
            }
            if let Err(err) = self.system_control.reconcile_security_resources() {
                tracing::warn!("无头宿主退出兜底恢复安全资源失败，保留恢复责任：{err}");
            }
            let _ = self.system_control.restore_display_settings();
        }
    }
}

/// 在 `deadline` 内有界等待任务队列收束；超时或已到期后调用 `abort()`，
/// 并以 `deadline.remaining().min(250ms)` 封顶后续等待，避免不可让步的析构阻塞停机。
async fn drain_and_join_tasks(tasks: Vec<tokio::task::JoinHandle<()>>, deadline: ShutdownDeadline) {
    const POST_ABORT_AWAIT_CAP: Duration = Duration::from_millis(250);
    for mut task in tasks {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            task.abort();
            continue;
        }
        if tokio::time::timeout(remaining, &mut task).await.is_err() {
            task.abort();
            let abort_wait = deadline.remaining().min(POST_ABORT_AWAIT_CAP);
            if !abort_wait.is_zero() {
                let _ = tokio::time::timeout(abort_wait, &mut task).await;
            }
        }
    }
}

/// 在生产运行态动态解析文件接收默认目录：
/// - Windows `LocalSystem` 服务模式下通过 `WTSQueryUserToken` 优先落入当前真实登录用户的桌面或下载目录，
///   无登录用户时安全回退至 `C:\Users\Public\Downloads`，绝不写入仅 `SYSTEM` 可读的 `%ProgramData%\nnDesk\host`；
/// - 非 Windows 或普通用户态优先系统默认桌面/下载目录。
fn resolve_runtime_download_dir(fallback: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Some(dirs) = nndesk_infrastructure::resolve_active_console_user_known_dirs() {
            if let Some(desktop) = dirs.desktop.filter(|p| p.is_dir()) {
                return desktop;
            }
            if let Some(downloads) = dirs.downloads.filter(|p| p.is_dir()) {
                return downloads;
            }
        }
        let public_downloads = std::path::PathBuf::from(r"C:\Users\Public\Downloads");
        if public_downloads.is_dir() {
            return public_downloads;
        }
    }
    nndesk_infrastructure::resolve_system_default_drop_dir(fallback)
}
