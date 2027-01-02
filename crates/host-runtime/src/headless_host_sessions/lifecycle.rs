//! 无头被控端虚拟显示器挂载/回收、停机排空与析构兜底生命周期（`headless_host_sessions` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_media::CaptureFactory;
use nndesk_proto::SessionId;
use nndesk_session_core::{
    AppError, ShutdownDeadline,
    ports::transport::{LanDiscovery, PeerTransport, TransportEndpoint},
};

use super::super::HeadlessHostRuntime;
use crate::{session_pumps::RunningHostSession, shared_peer::display_infos_to_descriptors};

impl HeadlessHostRuntime {
    /// 仅在入站视频会话鉴权通过后核验是否存在活跃显示器；若为无头主机（且无测试覆盖）则自动挂载虚拟主屏并同步拓扑。
    pub(super) async fn prepare_headless_display_after_auth(
        &self,
        record: &mut nndesk_session_core::HostSessionRecord,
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
    pub(super) fn release_headless_display_for_session(&self, session_id: SessionId) {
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
                    .filter(|r| r.is_desktop_video_session())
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

        // 先收束异步回收任务并按与运行期一致的锁序获取 desktop_media_gate，
        // 防止在旧桌面会话采集线程尚未 join/DXGI 释放时提前摘除活跃会话或析构编排器（P3-2）。
        let reclaim_tasks: Vec<tokio::task::JoinHandle<()>> = self
            .reclaim_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        drain_and_join_tasks(reclaim_tasks, deadline).await;

        let gate_remaining = deadline.remaining();
        let _desktop_media_guard = if gate_remaining.is_zero() {
            None
        } else {
            tokio::time::timeout(gate_remaining, self.desktop_media_gate.lock())
                .await
                .ok()
        };

        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.headless_display.clear_all();
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }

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
pub(super) fn resolve_runtime_download_dir(fallback: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Some(dirs) = nndesk_platform::resolve_active_console_user_known_dirs() {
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
    nndesk_platform::resolve_system_default_drop_dir(fallback)
}
