//! `DesktopSessionBridge` 命令辅助实现：输入入队、重连提示、画质/硬解/音量持久化、偏好与光标控制。
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_proto::{PrivacyScreenMode, StreamProfile};
use nndesk_session_core::{
    AppError, ControlMessage, IdrReason, ReliableInputEvent, ShutdownDeadline,
};
use nndesk_ui::{AckOutcome, SystemControlAck, bridge::SessionPointerLockMode};
use tokio::sync::mpsc;
use tracing::warn;

use super::super::{DesktopSessionBridge, ReliableInputQueueItem};
use crate::{
    runtime::WindowCommand,
    session_window_bounds::{PersistedScaleMode, PersistedScaleModeUiExt, SessionWindowSlot},
    win_cursor_lock::PointerLockMode,
    win_key_hook::KeyboardCaptureMode,
};

/// 将桥接持有的可选副屏编号映射为窗口偏好槽位，确保缩放记忆与窗口尺寸记忆采用同一套键规则。
fn window_slot_for_display(secondary_display_id: Option<u16>) -> SessionWindowSlot {
    match secondary_display_id {
        Some(display_id) => SessionWindowSlot::Secondary { display_id },
        None => SessionWindowSlot::Primary,
    }
}

/// 将手动重连失败转换为面向用户的可读中文原因，避免把内部状态前缀或中继预检提示包成嵌套技术错误。
fn format_manual_reconnect_failure(err: &AppError) -> String {
    match err {
        AppError::InvalidState(message) if message.contains("中继") => message.clone(),
        AppError::Transport(message)
            if matches!(
                message.as_str(),
                "用户取消连接" | "用户取消重连" | "会话已关闭"
            ) =>
        {
            message.clone()
        }
        other => format!("重新连接失败：{other}"),
    }
}

impl DesktopSessionBridge {
    /// 投递 Plane 0 可靠键鼠事件：仅在携带权威点击坐标的 `MouseButton { pos: Some(..), .. }` 前清空陈旧待发绝对移动，
    /// 避免覆盖滚轮或锁鼠无坐标点击前尚未发出的有效移动。
    pub(super) fn send_reliable_input_cmd(&self, event: ReliableInputEvent) -> Result<(), String> {
        self.session.record_user_interaction();
        if matches!(event, ReliableInputEvent::MouseButton { pos: Some(_), .. }) {
            self.mouse_coalescer.clear_pending_absolute();
        }
        // GPUI 直发路径的抢同步标记与本次事件合并成单个 FIFO 项，与钩子路径完全同构。
        let pre_paste = self.pending_pre_paste.swap(false, Ordering::AcqRel);
        self.enqueue_reliable_input(event, pre_paste)
    }

    /// 优先走零跳非阻塞直发 Datagram 快路径（P4）；仅在 `Streaming`+`FullControl` 且无积压/在途事件时直发。
    pub(super) fn send_mouse_move_cmd(
        &self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), String> {
        self.session.record_user_interaction();
        let target_display = self.secondary_display_id.unwrap_or(display_id);
        let direct_peer = self.session.direct_mouse_transport();
        let seq = self.session.orchestrator.next_mouse_seq();
        self.mouse_coalescer.send_or_coalesce_absolute(
            direct_peer.as_deref(),
            seq,
            target_display,
            x_norm,
            y_norm,
        );
        Ok(())
    }

    /// 在非原生硬件原始位移接管路径下优先零跳直发相对位移，拥塞或在途时饱和累加进合并器。
    pub(super) fn send_mouse_relative_cmd(&self, dx: i16, dy: i16) -> Result<(), String> {
        self.session.record_user_interaction();
        if self.pointer_lock.delivers_hardware_deltas() {
            return Ok(());
        }
        let direct_peer = self.session.direct_mouse_transport();
        let seq = self.session.orchestrator.next_mouse_seq();
        self.mouse_coalescer
            .send_or_coalesce_relative(direct_peer.as_deref(), seq, dx, dy);
        Ok(())
    }

    /// 入队全修饰键释放屏障；队满时推进 epoch 并登记挂起释放标志。
    pub(super) fn release_all_modifiers_cmd(&self) -> Result<(), String> {
        let epoch = self.input_sequence.snapshot_epoch();
        match self
            .reliable_input_tx
            .try_send(ReliableInputQueueItem::ReleaseAllModifiers { epoch })
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.pending_release_all.store(true, Ordering::Release);
                let _ = self.input_sequence.mark_overflow();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err("可靠输入发送通道已关闭".to_owned()),
        }
    }

    /// 向主控制台发送窗口工具命令，未挂载窗口时返回明确中文错误。
    pub(super) fn send_window_cmd(&self, cmd: WindowCommand) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or("当前会话未挂载主控制台窗口")?;
        let _ = tx.send(cmd);
        Ok(())
    }

    /// 在对端支持带序号回执时发送 `TrackedSetPrivacyMode`，否则降级至旧版控制消息。
    pub(super) fn set_privacy_mode_request_cmd(
        &self,
        mode: PrivacyScreenMode,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        if let Some(request_seq) = request_seq
            && self
                .session
                .orchestrator
                .remote_capabilities_ext()
                .is_some_and(|ext| ext.supports(nndesk_proto::FEAT_SYSTEM_CONTROL_TRACKED_ACK))
        {
            return self.spawn_control(
                ControlMessage::TrackedSetPrivacyMode { mode, request_seq },
                "set_privacy_mode",
            );
        }
        self.spawn_control(ControlMessage::SetPrivacyMode { mode }, "set_privacy_mode")
    }

    /// 在对端支持带序号回执时发送 `TrackedLockRemoteInput`，否则降级至旧版控制消息。
    pub(super) fn set_lock_remote_input_request_cmd(
        &self,
        locked: bool,
        request_seq: Option<u64>,
    ) -> Result<(), String> {
        if let Some(request_seq) = request_seq
            && self
                .session
                .orchestrator
                .remote_capabilities_ext()
                .is_some_and(|ext| ext.supports(nndesk_proto::FEAT_SYSTEM_CONTROL_TRACKED_ACK))
        {
            return self.spawn_control(
                ControlMessage::TrackedLockRemoteInput {
                    locked,
                    request_seq,
                },
                "set_lock_remote_input",
            );
        }
        self.spawn_control(
            ControlMessage::LockRemoteInput { locked },
            "set_lock_remote_input",
        )
    }

    /// 异步切换远端目标显示器并在失败时释放预登记的期望显示器槽位。
    pub(super) fn switch_display_cmd(&self, display_id: u16) -> Result<(), String> {
        // 在发送 `SwitchDisplay` 前先登记目标屏期望映射，防止新屏首批包丢失或流重置被误归因到旧主屏。
        if let Some(iroh) = self.session.current_iroh_transport() {
            iroh.register_expected_video_display(display_id);
        }
        let orch = Arc::clone(&self.session.orchestrator);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.switch_display(display_id).await {
                session.release_unused_expected_video_display(display_id);
                warn!(display_id, "切换远端显示器失败：{err}");
            }
        });
        Ok(())
    }

    /// 校验并乐观更新串流配置，随后异步下发热切换与持久化。
    pub(super) fn update_profile_cmd(&self, profile: StreamProfile) -> Result<(), String> {
        profile.validate().map_err(|err| err.to_string())?;
        self.session.remember_profile(profile.clone());
        self.session.persist_desired_profile(profile.clone());
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.orchestrator.update_profile_hot(profile).await {
                sess.clear_optimistic_profile();
                warn!("热切换串流画质档位失败：{err}");
            }
        });
        Ok(())
    }

    /// 先同步预检中继可用性，再异步切换强制安全中转路径。
    pub(super) fn set_force_relay_cmd(&self, enabled: bool) -> Result<(), String> {
        // 先同步预检中继可用性：不可用时直接把中文原因交给 UI 横幅，绝不静默跳过。
        self.session.precheck_force_relay(enabled)?;
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.apply_force_relay(enabled).await {
                warn!(enabled, "切换会话安全中转路径失败：{err}");
            }
        });
        Ok(())
    }

    /// 异步向主屏或指定拆出副屏请求 IDR 关键帧。
    pub(super) fn request_idr_cmd(&self, reason: IdrReason) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sec_id = self.secondary_display_id;
        self.session.runtime.spawn(async move {
            let res = match sec_id {
                Some(did) => orch.request_idr_for_display(did, reason).await,
                None => orch.request_idr(reason).await,
            };
            if let Err(err) = res {
                warn!("请求远端 IDR 关键帧失败：{err}");
            }
        });
        Ok(())
    }

    /// 触发一次有界手动重连；早期失败必须写入一次性错误槽并立即唤醒 UI，
    /// 避免等待覆盖层/失败卡片上的「重新连接」按钮永久停留在加载态。
    pub(super) fn reconnect_cmd(&self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        let reconnect_error = Arc::clone(&self.reconnect_error);
        *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
            if let Err(err) = session
                .reconnect_and_restart("user requested reconnect", deadline)
                .await
            {
                warn!("主控端手动重连失败：{err}");
                *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format_manual_reconnect_failure(&err));
                session.notify_all_session_windows();
            }
        });
        Ok(())
    }

    /// 触发一次用户显式确认的同账号接管重连，并将早期失败写入错误槽。
    pub(super) fn reconnect_with_takeover_cmd(&self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        let reconnect_error = Arc::clone(&self.reconnect_error);
        *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
            if let Err(err) = session
                .reconnect_and_takeover("user confirmed session takeover", deadline)
                .await
            {
                warn!("主控端显式接管重连失败：{err}");
                *reconnect_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format_manual_reconnect_failure(&err));
                session.notify_all_session_windows();
            }
        });
        Ok(())
    }

    /// 更新当前会话的无人值守拨号凭据与记忆偏好，随即发起一次有界手动重连。
    ///
    /// 设计原因：供 `SessionCommandBridge::reconnect_with_credential` 在合并接线时直接委托调用，
    /// 集中处理旧回退方式与错误槽清理，避免重试弹窗在 UI 层重复拼装会话请求。
    pub fn reconnect_with_credential_inner(
        &self,
        secret: String,
        remember_password: bool,
    ) -> Result<(), String> {
        let trimmed = secret.trim().to_owned();
        if trimmed.is_empty() {
            return Err(nndesk_ui::i18n::t("session.overlays.failed_auth_placeholder").to_owned());
        }
        {
            let mut req = self
                .session
                .request
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            req.auth_method = nndesk_session_core::AuthMethod::UnattendedPassword;
            req.credential = trimmed.as_bytes().to_vec();
        }
        *self
            .session
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.session
            .used_saved_password
            .store(false, Ordering::Release);
        self.session
            .configure_remember_password(remember_password, Some(&trimmed));
        self.reconnect_cmd()
    }

    /// 轮询上次游标之后的新系统控制回执并推进游标。
    pub(super) fn poll_system_control_acks_cmd(&self) -> Vec<SystemControlAck> {
        let after = self.last_seen_ack_seq.load(Ordering::Acquire);
        let (newest, acks) = self.session.system_control_acks_since(after);
        if newest > after {
            self.last_seen_ack_seq.store(newest, Ordering::Release);
        }
        acks
    }

    /// 轮询会话级安全反馈队列并推进本窗口独立游标。
    pub(super) fn poll_security_control_feedback_cmd(&self) -> Vec<AckOutcome> {
        let after = self.last_seen_security_feedback_seq.load(Ordering::Acquire);
        let (newest, outcomes) = self.session.security_feedback_since(after);
        if newest > after {
            self.last_seen_security_feedback_seq
                .store(newest, Ordering::Release);
        }
        outcomes
    }

    /// 更新并异步持久化按设备本地播放音量。
    pub(super) fn commit_audio_volume_cmd(&self, volume: f32) -> Result<(), String> {
        self.session.set_audio_volume(volume);
        if let Some(prefs) = self.prefs.as_ref().map(Arc::clone) {
            let device_id = self.session.device_id();
            let endpoint_id = self.session.snapshot().target_endpoint;
            self.session.runtime.spawn_blocking(move || {
                if let Err(err) =
                    prefs.save_session_audio_volume(device_id, Some(&endpoint_id), volume)
                {
                    warn!(?device_id, volume, "保存按设备本地播放音量失败：{err}");
                }
            });
        }
        Ok(())
    }

    /// 更新并异步持久化按设备硬解偏好，同时通知被控端切换硬编码偏好。
    pub(super) fn set_hardware_codec_cmd(&self, enabled: bool) -> Result<(), String> {
        self.session.set_prefer_hardware_decoder(enabled);
        if let Some(prefs) = self.prefs.as_ref().map(Arc::clone) {
            let device_id = self.session.device_id();
            let endpoint_id = self.session.snapshot().target_endpoint;
            self.session.runtime.spawn_blocking(move || {
                if let Err(err) =
                    prefs.save_session_prefer_hardware_codec(device_id, Some(&endpoint_id), enabled)
                {
                    warn!(?device_id, enabled, "保存按设备硬编解码偏好失败：{err}");
                }
            });
        }
        self.spawn_control(
            ControlMessage::SetHardwareCodec { enabled },
            "set_hardware_codec",
        )
    }

    /// 同步底层低级键盘钩子的目标窗口句柄、代次与捕获状态。
    pub(super) fn set_keyboard_hook_state_cmd(
        &self,
        canvas_active: bool,
        capture_system_combos: bool,
    ) {
        let hwnd = self
            .window_target
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(|target| target.win32_hwnd)
            .unwrap_or(0);
        let generation = self.hook_generation.load(Ordering::Acquire);
        self.keyboard_hook.update_capture_target(
            hwnd,
            KeyboardCaptureMode::Desktop,
            generation,
            canvas_active,
            capture_system_combos,
        );
    }

    /// 在后台阻塞线程异步持久化性能监控浮窗（HUD）显隐偏好。
    pub(super) fn set_show_telemetry_hud_cmd(&self, visible: bool) {
        let Some(prefs) = self.prefs.as_ref().map(Arc::clone) else {
            return;
        };
        self.session.runtime.spawn_blocking(move || {
            if let Err(err) = prefs.update_ui_preferences(|p| p.show_telemetry_hud = visible) {
                warn!(visible, "保存性能监控浮窗显隐偏好失败：{err}");
            }
        });
    }

    /// 在后台阻塞线程异步持久化「全屏自动锁定键鼠」偏好。
    pub(super) fn set_auto_lock_input_in_fullscreen_cmd(&self, enabled: bool) {
        let Some(prefs) = self.prefs.as_ref().map(Arc::clone) else {
            return;
        };
        self.session.runtime.spawn_blocking(move || {
            if let Err(err) =
                prefs.update_ui_preferences(|p| p.auto_lock_input_in_fullscreen = enabled)
            {
                warn!(enabled, "保存全屏自动锁定键鼠偏好失败：{err}");
            }
        });
    }

    /// 按「设备精确记忆 → 全局最近记忆 → Fit」三级解析会话初始画布缩放模式。
    pub(super) fn initial_scale_mode_cmd(&self) -> nndesk_ui::ScaleMode {
        let Some(prefs) = self.prefs.as_ref() else {
            return nndesk_ui::ScaleMode::Fit;
        };
        let slot = window_slot_for_display(self.secondary_display_id);
        prefs
            .resolve_session_scale_mode(self.session.device_id(), slot)
            .map(PersistedScaleMode::to_ui)
            .unwrap_or(nndesk_ui::ScaleMode::Fit)
    }

    /// 在后台阻塞线程立即落盘画布缩放模式记忆（按设备与主/副屏槽位隔离并同步更新全局兜底）。
    pub(super) fn set_remembered_scale_mode_cmd(&self, mode: nndesk_ui::ScaleMode) {
        let Some(prefs) = self.prefs.as_ref().map(Arc::clone) else {
            return;
        };
        let device_id = self.session.device_id();
        let slot = window_slot_for_display(self.secondary_display_id);
        let persisted = PersistedScaleMode::from_ui(mode);
        self.session.runtime.spawn_blocking(move || {
            if let Err(err) = prefs.save_session_scale_mode(device_id, slot, persisted) {
                warn!(
                    ?device_id,
                    ?slot,
                    ?persisted,
                    "保存会话画布缩放模式失败：{err}"
                );
            }
        });
    }

    /// 切换 OS 层指针约束模式并返回是否实际生效；离开 `RelativeRaw` 时清空残留相对位移累加器。
    pub(super) fn set_pointer_lock_mode_cmd(&self, mode: SessionPointerLockMode) -> bool {
        let target = match mode {
            SessionPointerLockMode::Off => PointerLockMode::Off,
            SessionPointerLockMode::ConfineToWindow => PointerLockMode::ConfineToWindow,
            SessionPointerLockMode::RelativeRaw => PointerLockMode::RelativeRaw,
        };
        if target != PointerLockMode::RelativeRaw {
            self.mouse_coalescer.clear_pending_relative();
        }
        self.pointer_lock.set_mode(target)
    }
}
