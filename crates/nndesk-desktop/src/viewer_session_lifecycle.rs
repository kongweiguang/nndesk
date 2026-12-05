//! 主控端会话建链、断线重连、单连接副屏分窗订阅/退订、强制安全中转（Relay）与优雅退出生命周期管理子模块。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{AppError, ControlMessage, ShutdownDeadline, ViewerSessionSnapshot};
use nndesk_domain::{ChromaSubsampling, ColorDepth, TransportPathKind, VideoCodecKind};
use nndesk_media::ViewerMediaRunner;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::LiveViewerSession;
use crate::viewer_pumps::start_viewer_pipelines;

/// 主控端活跃会话内部运行任务与主/副屏解码线程集合。
pub struct ActiveViewerPipelines {
    pub(crate) cancel: CancellationToken,
    pub(crate) decoder_runner: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(crate) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(crate) tasks: Vec<JoinHandle<()>>,
}

impl ActiveViewerPipelines {
    /// 单独停止并回收指定拆出副屏的从属解码 OS 线程。
    pub(crate) async fn stop_secondary_decoder(&self, display_id: u16) {
        let runner = self
            .secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        if let Some(mut runner) = runner {
            let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking(move || {
                    let _ = runner.shutdown(stop_deadline);
                }),
            )
            .await;
        }
    }

    /// 按共享截止时间停止全部接收任务、主屏解码器与所有副屏解码线程。
    pub(crate) async fn shutdown(self, deadline: ShutdownDeadline) {
        self.cancel.cancel();
        let mut runners: Vec<ViewerMediaRunner> = self
            .secondary_decoders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, r)| r)
            .collect();
        if let Some(primary) = self
            .decoder_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            runners.push(primary);
        }
        for mut runner in runners {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}

impl LiveViewerSession {
    /// 准备建链取消令牌并在可抢占的前提下获取 `lifecycle_lock`，避免慢速打洞期间取消/关闭窗口被互斥锁卡死。
    async fn prepare_cancellable_connect(
        &self,
        reset_token: bool,
    ) -> Result<(CancellationToken, tokio::sync::MutexGuard<'_, ()>), AppError> {
        let token = {
            let mut slot = self
                .connect_cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if reset_token {
                *slot = CancellationToken::new();
            }
            slot.clone()
        };
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(AppError::Transport("用户取消连接".to_owned())),
            guard = self.lifecycle_lock.lock() => Ok((token, guard)),
        }
    }

    /// 执行真实 Iroh QUIC 建链、鉴权（含 6 位数字无人值守密码回退）、流协商并启动解码与四平面接收泵；
    /// 建链成功后自动触发 `on_transport_ready` 热替换关联的端口映射隧道句柄。
    pub async fn connect_and_start(
        self: &Arc<Self>,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (connect_token, _lifecycle_guard) = self.prepare_cancellable_connect(false).await?;
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        let snapshot = tokio::select! {
            biased;
            _ = connect_token.cancelled() => {
                let _ = self.orchestrator.disconnect("用户取消连接", ShutdownDeadline::from_timeout(Duration::from_millis(500))).await;
                return Err(AppError::Transport("用户取消连接".to_owned()));
            }
            res = self.connect_or_reconnect_with_fallback(false, "", deadline) => res?,
        };
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        self.start_media_and_rx_loops(&snapshot).await?;
        self.notify_transport_ready();
        let final_snapshot = self.apply_preferred_display_if_needed(snapshot).await;
        self.resubscribe_detached_displays().await;
        self.dispatch_pending_launch_app().await;
        Ok(final_snapshot)
    }

    /// 断开旧管线后以新代次重新建链并恢复主屏及全部已拆出副屏解码，同时热替换端口映射底层连接不断监听端口。
    pub async fn reconnect_and_restart(
        self: &Arc<Self>,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (connect_token, _lifecycle_guard) = self.prepare_cancellable_connect(true).await?;
        self.clear_remote_failure();
        self.reset_host_mute_state();
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        self.stop_active_pipelines(deadline).await;
        self.clear_generation_caches();
        let snapshot = tokio::select! {
            biased;
            _ = connect_token.cancelled() => {
                let _ = self.orchestrator.disconnect("用户取消重连", ShutdownDeadline::from_timeout(Duration::from_millis(500))).await;
                return Err(AppError::Transport("用户取消重连".to_owned()));
            }
            res = self.connect_or_reconnect_with_fallback(true, reason, deadline) => res?,
        };
        if let Some(neg) = &snapshot.negotiated {
            self.sync_profile_from_negotiated(neg);
        }
        self.start_media_and_rx_loops(&snapshot).await?;
        self.notify_transport_ready();
        let final_snapshot = self.apply_preferred_display_if_needed(snapshot).await;
        self.resubscribe_detached_displays().await;
        Ok(final_snapshot)
    }

    /// 在同一 `LiveViewerSession` 内订阅指定副屏以供独立副屏窗口渲染（严禁新建第二条 `LiveViewerSession`）。
    pub async fn subscribe_detached_display(&self, display_id: u16) -> Result<(), AppError> {
        let _ = self.ensure_display_slot(display_id);
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id);
        let profile = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .clone();
        self.orchestrator
            .subscribe_display(display_id, profile)
            .await
    }

    /// 关闭拆出的独立副屏窗口时仅退订该 `display_id` 并回收其从属解码线程，绝不断开主连接或触发自动锁屏。
    pub async fn unsubscribe_detached_display(&self, display_id: u16) -> Result<(), AppError> {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        if let Some(pipelines) = self.active_pipelines.lock().await.as_ref() {
            pipelines.stop_secondary_decoder(display_id).await;
        }
        // 若该 display_id 恰好也是主窗口当前观察的 active_display_id，不向被控端发 UnsubscribeDisplay 以免停掉主画面。
        if self.orchestrator.snapshot().active_display_id == Some(display_id) {
            return Ok(());
        }
        self.orchestrator.unsubscribe_display(display_id).await
    }

    /// 仅针对本次会话开启或关闭强制安全中转（Relay）路径：下发 `SetForceRelay` 并在需要切换底层传输路径时平滑重连。
    pub async fn apply_force_relay(self: &Arc<Self>, enabled: bool) -> Result<(), AppError> {
        self.force_relay.store(enabled, Ordering::Release);
        let _ = self.orchestrator.set_force_relay(enabled).await;
        if let Some(transport) = self.active_transport() {
            let current_path = transport.stats().path_kind;
            let needs_rebind = (enabled && current_path != TransportPathKind::Relay)
                || (!enabled && current_path == TransportPathKind::Relay);
            if needs_rebind {
                let has_relay_hint = self
                    .request
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .target
                    .relay_url
                    .is_some();
                if !enabled || has_relay_hint {
                    let _ = self
                        .reconnect_and_restart(
                            if enabled {
                                "切换至强制安全中转路径"
                            } else {
                                "恢复 P2P 直连优先路径"
                            },
                            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
                        )
                        .await;
                }
            }
        }
        Ok(())
    }

    /// 清空旧代次残留的显示器分辨率档位缓存与未消费 `SystemControlAck` 队列。
    pub fn clear_generation_caches(&self) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// 按统一绝对截止时间停止全部主/副屏解码线程、收发循环并优雅关闭底层 Iroh 传输连接；
    /// 若存在正在打洞/重连中的挂起建链协程，先立即触发 `connect_cancel` 抢占唤醒以免阻塞在 `lifecycle_lock` 上。
    pub async fn disconnect_and_stop(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        self.connect_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cancel();
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.clear_remote_failure();
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.stop_active_pipelines(deadline).await;
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.orchestrator.disconnect(reason, deadline).await
    }

    /// 重连成功后自动向被控端重新订阅所有仍处于打开状态的独立副屏窗口。
    async fn resubscribe_detached_displays(&self) {
        let detached = self.detached_display_ids();
        if detached.is_empty() {
            return;
        }
        let profile = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .clone();
        for display_id in detached {
            let _ = self
                .orchestrator
                .subscribe_display(display_id, profile.clone())
                .await;
        }
    }

    /// 通知外部注册的传输就绪钩子（用于会话建链/重连后原地热更新端口映射隧道的底层连接）。
    fn notify_transport_ready(&self) {
        let Some(transport) = self.active_transport() else {
            return;
        };
        let hook = self
            .on_transport_ready
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(
                self.session_id(),
                Some(self.effective_device_id()),
                transport,
            );
        }
    }

    /// 若本次会话携带建链后立即启动的快速启动应用，则在进入推流态后立即派发 `LaunchRemoteApp`。
    async fn dispatch_pending_launch_app(&self) {
        let app = self
            .launch_app_on_connect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let Some(app) = app else {
            return;
        };
        let Some(transport) = self.active_transport() else {
            return;
        };
        if let Err(err) = transport
            .send_control(&ControlMessage::LaunchRemoteApp {
                name: app.name,
                executable_path: app.executable_path,
                args: app.args,
            })
            .await
        {
            warn!("建链后派发快速启动应用指令失败：{err}");
        }
    }

    /// 执行建链或重连：支持强制安全中转（清空直连候选）与 6 位数字密码回退 `UnattendedPassword`。
    async fn connect_or_reconnect_with_fallback(
        &self,
        is_reconnect: bool,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let mut req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if self.force_relay.load(Ordering::Acquire) && req.target.relay_url.is_some() {
            req.target.direct_addrs.clear();
        }
        if !self.prefer_hardware_decoder() && !req.capabilities.supported_codecs.is_empty() {
            req.capabilities.supported_codecs = vec![VideoCodecKind::H264];
            req.capabilities.supports_yuv444 = false;
            req.capabilities.supports_hdr10 = false;
            req.profile.preferred_codec = VideoCodecKind::H264;
            req.profile.chroma = ChromaSubsampling::Yuv420;
            req.profile.color_depth = ColorDepth::Bit8;
        }
        let fallback_method = *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let first = if is_reconnect {
            self.orchestrator
                .reconnect(reason, req.clone(), deadline)
                .await
        } else {
            self.orchestrator.connect(req.clone(), deadline).await
        };

        match first {
            Ok(snapshot) => Ok(snapshot),
            Err(AppError::AuthFailed(first_err)) => {
                let Some(alt_method) = fallback_method.filter(|m| *m != req.auth_method) else {
                    return Err(AppError::AuthFailed(first_err));
                };
                if deadline.is_expired() {
                    return Err(AppError::AuthFailed(first_err));
                }
                let mut retry_req = req;
                retry_req.auth_method = alt_method;
                match self.orchestrator.connect(retry_req, deadline).await {
                    Ok(snapshot) => {
                        self.request
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .auth_method = alt_method;
                        *self
                            .fallback_auth_method
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = None;
                        Ok(snapshot)
                    }
                    Err(AppError::AuthFailed(second_err))
                        if second_err.contains("未启用所选鉴权方式") =>
                    {
                        Err(AppError::AuthFailed(first_err))
                    }
                    Err(err) => Err(err),
                }
            }
            Err(other) => Err(other),
        }
    }

    /// 若启动请求指定了 `preferred_display_id` 且与初始协商显示器不同，立即下发切屏指令。
    async fn apply_preferred_display_if_needed(
        &self,
        snapshot: ViewerSessionSnapshot,
    ) -> ViewerSessionSnapshot {
        let preferred = *self
            .preferred_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(target_id) = preferred else {
            return snapshot;
        };
        let needs_switch = snapshot.active_display_id != Some(target_id)
            && (snapshot.displays.is_empty()
                || snapshot.displays.iter().any(|d| d.id == target_id));
        if !needs_switch {
            return snapshot;
        }
        match self.orchestrator.switch_display(target_id).await {
            Ok(()) => self.orchestrator.snapshot(),
            Err(err) => {
                warn!(
                    preferred_display_id = target_id,
                    "建链后切换预设目标显示器失败：{err}"
                );
                snapshot
            }
        }
    }

    /// 清除历史远端异常断开错误与 UAC 安全桌面告警标记。
    fn clear_remote_failure(&self) {
        *self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.uac_warning.store(false, Ordering::Relaxed);
    }

    /// 启动并注册当前活跃解码线程与异步接收泵。
    async fn start_media_and_rx_loops(
        self: &Arc<Self>,
        snapshot: &ViewerSessionSnapshot,
    ) -> Result<(), AppError> {
        self.stop_active_pipelines(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .await;
        let pipelines = start_viewer_pipelines(self, snapshot).await?;
        let mut guard = self.active_pipelines.lock().await;
        *guard = Some(pipelines);
        Ok(())
    }

    /// 停止并回收当前活跃解码线程、麦克风采集任务与异步接收泵。
    async fn stop_active_pipelines(&self, deadline: ShutdownDeadline) {
        self.mic_requested.store(false, Ordering::Release);
        self.stop_mic_capture_stream();
        *self.audio_cmd_tx.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let active = self.active_pipelines.lock().await.take();
        if let Some(pipelines) = active {
            pipelines.shutdown(deadline).await;
        }
    }
}
