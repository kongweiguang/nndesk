//! 被控端已建链会话可靠控制消息路由：执行 `FullControl` 权限门禁、多槽位虚拟屏挂载/单独拔除与单连接多屏订阅。
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, SessionId, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::{CodecCapabilities, ControlMessage, DisplayDescriptor};

use crate::{
    error::AppError,
    host::{
        auth::{apply_software_codec_clamp, negotiate_stream_for_display},
        display_slots::AUTO_VIRTUAL_DISPLAY_SLOT,
        host_orchestrator::{ActiveHostSession, HostSessionOrchestrator},
    },
    ports::media::{InputInjector, VirtualDisplaySpec},
};

impl HostSessionOrchestrator {
    /// 处理已建链会话的可靠控制消息：严格拦截 `ViewOnly` 修改指令，支持多槽位虚拟屏挂载/单独拔除与多屏订阅。
    pub fn handle_control_message(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        input_injector: &mut dyn InputInjector,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if matches!(message, ControlMessage::SessionClosing { .. }) {
            let Some(mut removed) = guard.sessions.remove(&session_id) else {
                return Ok(());
            };
            drop(guard);
            if removed.record.granted_mode == AccessMode::FullControl {
                let _ = input_injector.release_all_modifiers();
            }
            if let Some(port) = self.virtual_display_port.as_deref() {
                removed.display_slots.restore_all_for_session(port)?;
            }
            return Ok(());
        }

        let physical_display_count = guard
            .config
            .displays
            .iter()
            .filter(|d| !d.is_virtual)
            .count();
        let host_caps = guard.config.capabilities.clone();
        let displays_snapshot = guard.config.displays.clone();
        let fallback_primary_id = displays_snapshot
            .iter()
            .find(|d| d.is_primary && !d.is_virtual)
            .or_else(|| displays_snapshot.iter().find(|d| !d.is_virtual))
            .or_else(|| displays_snapshot.first())
            .map_or(0, |d| d.id);

        let entry = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;

        match message {
            ControlMessage::InputReliable(event) => {
                require_full_control(entry.record.granted_mode, "注入键鼠输入事件")?;
                input_injector.inject_reliable(event)
            }
            ControlMessage::SwitchDisplay { display_id } => {
                entry.record.active_display_id = *display_id;
                recompute_session_negotiation(entry, None, &host_caps, &displays_snapshot, None);
                Ok(())
            }
            ControlMessage::UpdateProfile(profile) => {
                profile.validate()?;
                let prev = entry.record.current_profile.clone();
                entry.record.current_profile = profile.clone();
                recompute_session_negotiation(
                    entry,
                    Some(&prev),
                    &host_caps,
                    &displays_snapshot,
                    None,
                );
                let active_id = entry.record.active_display_id;
                entry
                    .display_slots
                    .subscribe_display(active_id, profile.clone())?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                Ok(())
            }
            ControlMessage::SetHardwareCodec { enabled } => {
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
            ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            } => {
                require_full_control(entry.record.granted_mode, "挂载远端虚拟显示器")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let hz = u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60);
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count,
                    VirtualDisplaySpec {
                        slot: *slot,
                        width: *width,
                        height: *height,
                        refresh_hz: hz,
                        make_primary: *mode == VirtualDisplayMode::SuperScreenExclusive,
                        mode: *mode,
                    },
                )?;
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::DetachVirtualDisplay { display_id } => {
                require_full_control(entry.record.granted_mode, "卸载远端虚拟显示器")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                entry
                    .display_slots
                    .detach_by_display_id(port, *display_id)?;
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                if entry.record.active_display_id == *display_id {
                    entry.record.active_display_id = entry
                        .display_slots
                        .active_handles()
                        .last()
                        .map_or(fallback_primary_id, |h| h.display_id);
                    recompute_session_negotiation(
                        entry,
                        None,
                        &host_caps,
                        &displays_snapshot,
                        None,
                    );
                }
                Ok(())
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                require_full_control(entry.record.granted_mode, "变更远端显示器拓扑")?;
                let port = self.virtual_display_port.as_deref().ok_or_else(|| {
                    AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned())
                })?;
                let (slot, mode) = if *make_primary {
                    (0, VirtualDisplayMode::SuperScreenExclusive)
                } else {
                    (AUTO_VIRTUAL_DISPLAY_SLOT, VirtualDisplayMode::Extend)
                };
                let handle = entry.display_slots.attach_virtual_display(
                    port,
                    physical_display_count,
                    VirtualDisplaySpec {
                        slot,
                        width: *width,
                        height: *height,
                        refresh_hz: *refresh_hz,
                        make_primary: *make_primary,
                        mode,
                    },
                )?;
                entry.record.active_display_id = handle.display_id;
                recompute_session_negotiation(
                    entry,
                    None,
                    &host_caps,
                    &displays_snapshot,
                    Some((*width, *height)),
                );
                Ok(())
            }
            ControlMessage::RestoreDisplays => {
                require_full_control(entry.record.granted_mode, "还原远端显示器拓扑")?;
                if let Some(port) = self.virtual_display_port.as_deref() {
                    entry.display_slots.restore_all_for_session(port)?;
                    entry.record.subscribed_displays =
                        entry.display_slots.subscribed_displays().clone();
                    entry.record.active_display_id = fallback_primary_id;
                    recompute_session_negotiation(
                        entry,
                        None,
                        &host_caps,
                        &displays_snapshot,
                        None,
                    );
                }
                Ok(())
            }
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
            ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
                require_full_control(entry.record.granted_mode, "切换隐私黑屏")
            }
            ControlMessage::LockRemoteInput { .. } => {
                require_full_control(entry.record.granted_mode, "锁定远端键鼠")
            }
            ControlMessage::MuteHostAudio { .. } | ControlMessage::SetRestoreHostAudio { .. } => {
                require_full_control(entry.record.granted_mode, "切换被控端物理扬声器静音")
            }
            ControlMessage::SetMicPassthrough { .. } => {
                require_full_control(entry.record.granted_mode, "切换麦克风透传")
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
            _ => Ok(()),
        }
    }
}

/// 统一重算并写回会话权威 `StreamNegotiation`：保证切屏/挂载虚拟屏后 `negotiated.display_id`
/// 始终与 `active_display_id` 严格一致（绝不在拓扑尚未刷新时闪回 `0`），并在软编模式下强制钳制为 H.264 8-bit。
pub(crate) fn recompute_session_negotiation(
    entry: &mut ActiveHostSession,
    previous_profile: Option<&StreamProfile>,
    host_caps: &CodecCapabilities,
    displays_snapshot: &[DisplayDescriptor],
    explicit_geometry: Option<(u32, u32)>,
) {
    let active_id = entry.record.active_display_id;
    let mut negotiated = negotiate_stream_for_display(
        &entry.record.current_profile,
        previous_profile,
        &entry.record.peer_capabilities,
        host_caps,
        displays_snapshot,
        Some(active_id),
    );
    let in_snapshot = displays_snapshot.iter().any(|d| d.id == active_id);
    if !in_snapshot {
        negotiated.display_id = active_id;
        if let Some((w, h)) = explicit_geometry {
            negotiated.width = w
                .min(entry.record.peer_capabilities.max_width)
                .min(host_caps.max_width);
            negotiated.height = h
                .min(entry.record.peer_capabilities.max_height)
                .min(host_caps.max_height);
        }
    }
    if !entry.prefer_hardware_codec {
        apply_software_codec_clamp(&mut negotiated, &entry.record.current_profile);
    }
    entry.record.negotiated = negotiated;
}

/// 强制校验当前会话具有 `FullControl` 权限，拒绝 `ViewOnly` 修改被控端任何状态。
fn require_full_control(mode: AccessMode, action: &str) -> Result<(), AppError> {
    if mode == AccessMode::ViewOnly {
        return Err(AppError::PermissionDenied(format!(
            "观看模式会话禁止{action}"
        )));
    }
    Ok(())
}
