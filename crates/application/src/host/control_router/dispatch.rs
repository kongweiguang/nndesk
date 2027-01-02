//! 被控端控制路由：统一 ControlMessage 入站权限门禁与分发。
//!
//! @author kongweiguang

use super::{
    apply_media_profile_update, claims_clipboard_ownership, recompute_session_negotiation,
    require_full_control,
};
use crate::{
    error::AppError, host::host_orchestrator::HostSessionOrchestrator, ports::media::InputInjector,
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_protocol::{ControlMessage, PeerCapabilitiesExtInfo};

impl HostSessionOrchestrator {
    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 修改指令，虚拟屏拓扑控制直接委托给三阶段短锁入口。
    /// 批量还原按句柄来源分别回滚，仅本会话已卸载的屏幕可清理尚未出现在拓扑里的临时订阅。
    /// 单应用按用途白名单分流，免视频工具不占交互槽位，不能借完全控制权限注入输入或改变桌面拓扑。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some((removed, restore)) = self.remove_session_and_restore(session_id, false)
            else {
                return Ok(());
            };
            if removed.record.is_desktop_video_session()
                && removed.record.granted_mode == AccessMode::FullControl
            {
                let release = input_injector.release_all_modifiers();
                return restore.and(release);
            }
            return restore;
        }

        // 虚拟显示器控制走独立三阶段短锁入口，绝不占用 `input_injector` 锁或跨硬件 I/O 持有 `self.state`。
        if matches!(
            message,
            ControlMessage::AttachVirtualDisplay { .. }
                | ControlMessage::DetachVirtualDisplay { .. }
                | ControlMessage::RequestVirtualDisplay { .. }
                | ControlMessage::RestoreDisplays
        ) {
            return self.handle_virtual_display_control(session_id, message);
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        let entry = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
        let purpose = entry.record.connection_purpose;
        if !purpose.allows_host_control(message) {
            return Err(AppError::PermissionDenied(
                "该连接用途不允许此控制消息".into(),
            ));
        }
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp {
            if let ControlMessage::UpdateProfile(profile) = message {
                let host_caps = state.config.capabilities.clone();
                let displays = state.config.displays.clone();
                apply_media_profile_update(entry, profile, &host_caps, &displays, true)?;
            }
            return Ok(());
        }
        if !entry.record.is_desktop_video_session()
            && matches!(
                message,
                ControlMessage::InputReliable(_)
                    | ControlMessage::LockRemoteInput { .. }
                    | ControlMessage::TrackedLockRemoteInput { .. }
                    | ControlMessage::RequestInputElevation
                    | ControlMessage::PrivacyScreen { .. }
                    | ControlMessage::SetPrivacyMode { .. }
                    | ControlMessage::TrackedSetPrivacyMode { .. }
                    | ControlMessage::SwitchDisplay { .. }
                    | ControlMessage::SubscribeDisplay { .. }
                    | ControlMessage::UnsubscribeDisplay { .. }
                    | ControlMessage::UpdateProfile(_)
                    | ControlMessage::SetDisplayMode { .. }
                    | ControlMessage::SetDisplayScale { .. }
                    | ControlMessage::SetDisplayDpiScale { .. }
                    | ControlMessage::MobileViewportFitRequest { .. }
            )
        {
            return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
        }
        let host_caps = state.config.capabilities.clone();
        let displays_snapshot = state.config.displays.clone();

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)?;
                // 只有真实前台交互注入成功后才转移剪贴板归属：释放类事件与被拒输入绝不能抢归属。
                if claims_clipboard_ownership(event) {
                    let peer = entry.record.peer_endpoint.clone();
                    state.clipboard_owners.insert(peer, session_id);
                }
                Ok(())
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                entry.explicit_display_selection_revision =
                    entry.explicit_display_selection_revision.wrapping_add(1);
                entry.pending_explicit_display_selection_revision =
                    Some(entry.explicit_display_selection_revision);
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                apply_media_profile_update(entry, profile, &host_caps, &displays_snapshot, false)?;
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
                if entry.prefer_hardware_codec != *enabled {
                    entry.effective_fallback = None;
                }
                entry.prefer_hardware_codec = *enabled;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::SubscribeDisplay {
                display_id,
                profile,
            } => {
                entry
                    .display_slots
                    .subscribe_display(*display_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::UnsubscribeDisplay { display_id } => {
                entry.display_slots.unsubscribe_display(*display_id);
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::AttachVirtualDisplay { .. }
            | ControlMessage::DetachVirtualDisplay { .. }
            | ControlMessage::RequestVirtualDisplay { .. }
            | ControlMessage::RestoreDisplays => unreachable!("虚拟显示器控制消息已提前分派"),
            ControlMessage::SetForceRelay { enabled } => {
                entry.record.force_relay = *enabled;
                Ok(())
            }
            ControlMessage::SelectAudioOutputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端音频输出采集设备")?;
                entry.record.selected_audio_output_device = device_id.clone();
                Ok(())
            }
            ControlMessage::SelectAudioInputDevice { device_id } => {
                require_full_control(entry.record.granted_mode, "切换被控端麦克风注入设备")?;
                entry.record.selected_audio_input_device = device_id.clone();
                Ok(())
            }
            ControlMessage::PrivacyScreen { .. }
            | ControlMessage::SetPrivacyMode { .. }
            | ControlMessage::TrackedSetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. }
            | ControlMessage::TrackedLockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::SystemControlAckTracked { .. } => Ok(()),
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
            }
            ControlMessage::SetVoiceIntercom { .. } => {
                require_full_control(entry.record.granted_mode, "切换语音对讲")
            }
            ControlMessage::SetDisplayMode { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器分辨率")
            }
            ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端显示器缩放比例")
            }
            ControlMessage::LaunchRemoteApp { .. } => {
                require_full_control(entry.record.granted_mode, "启动被控端快速启动应用")
            }
            ControlMessage::PowerAction(_) => {
                require_full_control(entry.record.granted_mode, "执行远端电源或安全组合键动作")
            }
            ControlMessage::ClipboardUpdate(_) => {
                require_full_control(entry.record.granted_mode, "写入被控端剪贴板")
            }
            ControlMessage::RequestInputElevation => {
                require_full_control(entry.record.granted_mode, "请求启用被控端高权限系统服务")
            }
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                entry.peer_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits: *feature_bits,
                    hw_encode: *hw_encode,
                    capture_backend: capture_backend.clone(),
                });
                Ok(())
            }
            ControlMessage::RemoteFilesOffered { .. } => {
                require_full_control(entry.record.granted_mode, "向被控端投递远端文件供给")
            }
            ControlMessage::MobileViewportFitRequest { .. } => {
                require_full_control(entry.record.granted_mode, "调整被控端活动窗口视口自适应")
            }
            ControlMessage::DiagProbeRequest { .. }
            | ControlMessage::DiagProbeResponse { .. }
            | ControlMessage::MobileViewportFitAck { .. }
            | ControlMessage::ListAppsCatalogV2
            | ControlMessage::AppsCatalogV2 { .. }
            | ControlMessage::WebRtcSignal { .. } => Ok(()),
            _ => Ok(()),
        }
    }
}
