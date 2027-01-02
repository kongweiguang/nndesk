//! `LiveViewerSession` 建链鉴权回退、密码记忆提交、预设切屏与副屏重订子模块。
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_proto::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_session_core::{
    AppError, ControlMessage, ShutdownDeadline, ViewerConnectOptions, ViewerSessionSnapshot,
};
use tracing::warn;

use super::super::LiveViewerSession;
use crate::viewer_force_relay::apply_force_relay_to_target;

impl LiveViewerSession {
    /// 重连成功后自动向被控端重新订阅所有仍处于打开状态的独立副屏窗口。
    pub(super) async fn resubscribe_detached_displays(&self) {
        let detached = self.detached_display_ids();
        if detached.is_empty() {
            return;
        }
        // B14：订阅/重订副屏始终使用不可变的用户期望 `desired_profile`，绝不读取可能被临时降级污染的字段。
        let profile = self.desired_profile();
        for display_id in detached {
            if let Some(iroh) = self.current_iroh_transport() {
                iroh.register_expected_video_display(display_id);
            }
            if self
                .orchestrator
                .subscribe_display(display_id, profile.clone())
                .await
                .is_err()
                && let Some(iroh) = self.current_iroh_transport()
            {
                iroh.release_display(display_id);
            }
        }
    }

    /// 通知外部注册的传输就绪钩子（用于会话建链/重连后原地热更新端口映射隧道的底层连接）。
    pub(super) fn notify_transport_ready(&self) {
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
    pub(super) async fn dispatch_pending_launch_app(&self) {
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

    /// 执行建链或重连：支持强制安全中转（清空直连候选）、终态（`Closed`/`Failed`）自动走 `begin_connect` 推进代次重连，以及 6 位数字密码回退 `UnattendedPassword`。
    pub(super) async fn connect_or_reconnect_with_fallback(
        &self,
        is_reconnect: bool,
        reason: &str,
        options: ViewerConnectOptions,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let mut req = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // 重连前刷新目标节点的最新云端心跳与 mDNS 直连地址，避免继续拨打对端换绑/重启前遗留的失效 UDP 端口。
        if is_reconnect
            && let Some(refresher) = self
                .peer_address_refresher
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        {
            let refreshed = refresher(&req.target);
            req.target = refreshed.clone();
            self.request
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .target = refreshed;
        }
        if self.force_relay.load(Ordering::Acquire) {
            let local_relay = self.local_home_relay();
            let resolution =
                apply_force_relay_to_target(&mut req.target, true, local_relay.as_deref());
            if !resolution.has_relay() {
                return Err(AppError::InvalidState(
                    crate::viewer_force_relay::FORCE_RELAY_UNAVAILABLE_REASON.to_owned(),
                ));
            }
        }
        if !self.prefer_hardware_decoder() && !req.capabilities.supported_codecs.is_empty() {
            req.capabilities.supported_codecs = vec![VideoCodecKind::H264];
            req.capabilities.supports_yuv444 = false;
            req.capabilities.supports_hdr10 = false;
            req.profile.preferred_codec = VideoCodecKind::H264;
            req.profile.chroma = ChromaSubsampling::Yuv420;
            req.profile.color_depth = ColorDepth::Bit8;
        }
        // 统一凭据解析优先级：显式输入 → 同账号先试 TrustedPeerKey（被拒再回退 Vault）→ Vault 记忆密码 → TrustedPeerKey。
        let cred_store = self
            .peer_credentials
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut resolved_fallback_cred: Option<Vec<u8>> = None;
        let mut fallback_uses_saved_password = false;
        let mut resolved_fallback_method = *self
            .fallback_auth_method
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if req.auth_method == nndesk_session_core::AuthMethod::TrustedPeerKey
            && req.credential == b"trusted-peer"
        {
            let resolved = crate::peer_credentials::resolve_peer_auth_with_store(
                cred_store.as_deref(),
                &req.target.endpoint_id,
                None,
                self.same_account_synced.load(Ordering::Acquire),
            )
            .await;
            req.auth_method = resolved.primary_method;
            req.credential = resolved.primary_credential;
            self.used_saved_password
                .store(resolved.used_saved_password, Ordering::Release);
            if resolved.fallback_method.is_some() {
                resolved_fallback_method = resolved.fallback_method;
                resolved_fallback_cred = resolved.fallback_credential;
                fallback_uses_saved_password = resolved.fallback_uses_saved_password;
            }
        } else {
            self.used_saved_password.store(false, Ordering::Release);
        }
        let target_endpoint = req.target.endpoint_id.clone();

        let first = if is_reconnect && !self.orchestrator.snapshot().phase.is_terminal() {
            self.orchestrator
                .reconnect_with_options(reason, req.clone(), options, deadline)
                .await
        } else {
            self.orchestrator
                .connect_with_options(req.clone(), options, deadline)
                .await
        };

        let snapshot = match first {
            Ok(snapshot) => Ok(snapshot),
            Err(AppError::AuthFailed(first_err)) => {
                // 鉴权失败绝不保存错误密码；若使用的是 Vault 记忆密码则立即删除密文防死循环爆破。
                *self
                    .pending_remember_password
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
                self.remember_password_on_auth
                    .store(false, Ordering::Release);
                if self.used_saved_password.swap(false, Ordering::AcqRel) {
                    if let Some(ref store) = cred_store {
                        let _ = store.delete_unattended_password(&target_endpoint).await;
                    }
                    self.notify_console_refresh();
                    return Err(AppError::AuthFailed(
                        "已保存的无人值守密码被拒绝并已自动清除，请重新输入密码连接".to_owned(),
                    ));
                }
                let Some(alt_method) = resolved_fallback_method.filter(|m| *m != req.auth_method)
                else {
                    return Err(AppError::AuthFailed(first_err));
                };
                if deadline.is_expired() {
                    return Err(AppError::AuthFailed(first_err));
                }
                let mut retry_req = req;
                retry_req.auth_method = alt_method;
                if let Some(alt_cred) = resolved_fallback_cred {
                    retry_req.credential = alt_cred;
                }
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
                    Err(AppError::AuthFailed(second_err)) => {
                        if fallback_uses_saved_password {
                            if let Some(ref store) = cred_store {
                                let _ = store.delete_unattended_password(&target_endpoint).await;
                            }
                            self.notify_console_refresh();
                            return Err(AppError::AuthFailed(
                                "已保存的无人值守密码被拒绝并已自动清除，请重新输入密码连接"
                                    .to_owned(),
                            ));
                        }
                        if second_err.contains("未启用所选鉴权方式") {
                            Err(AppError::AuthFailed(first_err))
                        } else {
                            Err(AppError::AuthFailed(second_err))
                        }
                    }
                    Err(err) => Err(err),
                }
            }
            Err(other) => Err(other),
        }?;
        if self.active_transport_forced_relay.load(Ordering::Acquire) {
            self.orchestrator.set_force_relay(true).await?;
            return Ok(self.orchestrator.snapshot());
        }
        Ok(snapshot)
    }

    /// 若启动请求指定了 `preferred_display_id` 且与初始协商显示器不同，立即下发切屏指令。
    pub(super) async fn apply_preferred_display_if_needed(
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
        // 切屏指令发出前先登记目标屏期望映射，确保切换瞬间首批包丢失/重置也能精确归因并自愈。
        if let Some(iroh) = self.current_iroh_transport() {
            iroh.register_expected_video_display(target_id);
        }
        match self.orchestrator.switch_display(target_id).await {
            Ok(()) => self.orchestrator.snapshot(),
            Err(err) => {
                self.release_unused_expected_video_display(target_id);
                warn!(
                    preferred_display_id = target_id,
                    "建链后切换预设目标显示器失败：{err}"
                );
                snapshot
            }
        }
    }

    /// 若本轮连接实际使用了 Vault 保存的无人值守密码，立即原子清除失效密文并刷新控制台（B09）。
    pub(crate) async fn purge_saved_password_if_used(&self) -> bool {
        if !self.used_saved_password.swap(false, Ordering::AcqRel) {
            return false;
        }
        let target_endpoint = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .endpoint_id
            .clone();
        let cred_store = self
            .peer_credentials
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(ref store) = cred_store {
            let _ = store.delete_unattended_password(&target_endpoint).await;
        }
        self.notify_console_refresh();
        true
    }

    /// 清除历史远端异常断开错误与 UAC 安全桌面告警标记。
    pub(super) fn clear_remote_failure(&self) {
        *self
            .remote_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.uac_warning.store(false, Ordering::Relaxed);
    }

    /// 仅在握手收到 `AuthResult { accepted: true }` 后将待记忆密码写入加密 `SecretVault` 并立即清零内存缓冲。
    pub(super) async fn commit_remembered_password_on_auth_success(
        &self,
        endpoint_id: &nndesk_proto::EndpointIdentity,
    ) {
        let should_remember = self.remember_password_on_auth.swap(false, Ordering::AcqRel);
        let pending = self
            .pending_remember_password
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if !should_remember {
            return;
        }
        let Some(password) = pending else {
            return;
        };
        let accepted_method = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .auth_method;
        if accepted_method != nndesk_session_core::AuthMethod::UnattendedPassword {
            return;
        }
        let store = self
            .peer_credentials
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(store) = store
            && let Err(err) = store
                .store_unattended_password(endpoint_id, password.as_str())
                .await
        {
            warn!("握手成功后保存对端无人值守密码失败：{err}");
        }
    }
}
