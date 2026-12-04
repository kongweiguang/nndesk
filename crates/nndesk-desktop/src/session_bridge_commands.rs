//! `DesktopSessionBridge` 的 `SessionCommandBridge` Trait 全方法实现子模块：
//! 隔离输入投递、多槽位虚拟屏挂载/拔除、单连接副屏拆窗/合并、本地音频设备选择与精确会话句柄窗口操作。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    ControlMessage, DisplayModeDescriptor, IdrReason, ReliableInputEvent, RemotePowerAction,
    ShutdownDeadline, SystemControlKind, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{PrivacyScreenMode, StreamProfile, VirtualDisplayMode};
use nndesk_ui::{AudioDeviceItem, MacKeyMapping, SessionCommandBridge, SystemControlAck};
use tokio::sync::mpsc;
use tracing::warn;

use super::{
    DesktopSessionBridge, MouseMoveQueueItem, ReliableInputQueueItem,
    os_state::HIDDEN_CURSOR_OWNERS,
};
use crate::runtime::WindowCommand;

impl SessionCommandBridge for DesktopSessionBridge {
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String> {
        self.session.record_user_interaction();
        self.reliable_input_tx
            .try_send(ReliableInputQueueItem::Input(event))
            .map_err(|_| "可靠输入发送队列已满或会话已关闭".to_owned())
    }

    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String> {
        self.session.record_user_interaction();
        let target_display = self.secondary_display_id.unwrap_or(display_id);
        let _ = self.mouse_move_tx.try_send(MouseMoveQueueItem::Absolute {
            display_id: target_display,
            x_norm,
            y_norm,
        });
        Ok(())
    }

    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String> {
        self.session.record_user_interaction();
        if self.pointer_lock.delivers_hardware_deltas() {
            return Ok(());
        }
        let _ = self
            .mouse_move_tx
            .try_send(MouseMoveQueueItem::Relative { dx, dy });
        Ok(())
    }

    fn release_all_modifiers(&self) -> Result<(), String> {
        match self
            .reliable_input_tx
            .try_send(ReliableInputQueueItem::ReleaseAllModifiers)
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.pending_release_all.store(true, Ordering::Release);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err("可靠输入发送通道已关闭".to_owned()),
        }
    }

    fn switch_display(&self, display_id: u16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.switch_display(display_id).await {
                warn!(display_id, "切换远端显示器失败：{err}");
            }
        });
        Ok(())
    }

    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String> {
        if spec.mode == VirtualDisplayMode::SuperScreenExclusive || spec.make_primary {
            let orch = Arc::clone(&self.session.orchestrator);
            self.session.runtime.spawn(async move {
                if let Err(err) = orch
                    .attach_virtual_display(
                        0,
                        spec.width,
                        spec.height,
                        u32::from(spec.refresh_hz),
                        VirtualDisplayMode::SuperScreenExclusive,
                    )
                    .await
                {
                    warn!("挂载远端独占超级屏失败：{err}");
                }
            });
            return Ok(());
        }
        self.attach_virtual_display(
            spec.slot,
            spec.width,
            spec.height,
            u32::from(spec.refresh_hz),
        )
    }

    fn attach_virtual_display(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch
                .attach_virtual_display(slot, width, height, refresh_hz, VirtualDisplayMode::Extend)
                .await
            {
                sess.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted: false,
                    detail: Some(err.to_string()),
                });
            }
        });
        Ok(())
    }

    fn detach_virtual_display(&self, display_id: u16) -> Result<(), String> {
        let orch = Arc::clone(&self.session.orchestrator);
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = orch.detach_virtual_display(display_id).await {
                sess.push_system_control_ack(SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted: false,
                    detail: Some(err.to_string()),
                });
            }
        });
        Ok(())
    }

    fn restore_physical_displays(&self) -> Result<(), String> {
        self.spawn_control(ControlMessage::RestoreDisplays, "restore_physical_displays")
    }

    fn detach_display_window(&self, display_id: u16) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or_else(|| "当前会话未挂载窗口管理器，无法拆出独立副屏窗口".to_owned())?
            .clone();
        let snap = self.session.snapshot();
        if self.secondary_display_id.is_none()
            && snap.active_display_id == Some(display_id)
            && let Some(other) = snap.displays.iter().find(|d| d.id != display_id)
        {
            let _ = self.switch_display(other.id);
        }
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            let _ = session.subscribe_detached_display(display_id).await;
        });
        tx.send(WindowCommand::OpenSecondaryDisplayWindow {
            session: Arc::clone(&self.session),
            display_id,
        })
        .map_err(|err| format!("发送打开独立副屏窗口指令失败：{err}"))
    }

    fn merge_display_window(&self, display_id: u16) -> Result<(), String> {
        self.merge_display_window_internal(display_id)
    }

    fn detached_display_ids(&self) -> Vec<u16> {
        self.session.detached_display_ids()
    }

    fn is_secondary_display_window(&self) -> bool {
        self.secondary_display_id.is_some()
    }

    fn active_port_forward_count(&self) -> usize {
        self.port_forward_runtime.as_ref().map_or(0, |pf| {
            pf.active_count_for_session(
                self.session.session_id(),
                Some(self.session.effective_device_id()),
            )
        })
    }

    fn update_profile(&self, profile: StreamProfile) -> Result<(), String> {
        profile.validate().map_err(|err| err.to_string())?;
        self.session.remember_profile(profile.clone());
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.orchestrator.update_profile_hot(profile).await {
                sess.clear_optimistic_profile();
                warn!("热切换串流画质档位失败：{err}");
            }
        });
        Ok(())
    }

    fn set_force_relay(&self, enabled: bool) -> Result<(), String> {
        let sess = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = sess.apply_force_relay(enabled).await {
                warn!(enabled, "切换会话安全中转路径失败：{err}");
            }
        });
        Ok(())
    }

    fn is_force_relay_enabled(&self) -> bool {
        self.session.is_force_relay_enabled()
    }

    fn request_idr(&self, reason: IdrReason) -> Result<(), String> {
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

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::PrivacyScreen { enabled },
            "set_privacy_screen",
        )
    }

    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::LockRemoteInput { locked },
            "set_lock_remote_input",
        )
    }

    fn set_host_muted(&self, muted: bool) -> Result<(), String> {
        self.set_host_muted_impl(muted)
    }

    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String> {
        self.set_mic_passthrough_impl(enabled)
    }

    fn set_always_on_top(&self, enabled: bool) -> Result<(), String> {
        self.set_always_on_top_impl(enabled)
    }

    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String> {
        self.spawn_control(ControlMessage::PowerAction(action), "send_power_action")
    }

    fn capture_screenshot(&self) -> Result<String, String> {
        self.capture_screenshot_impl()
    }

    fn export_diagnostics(&self) -> Result<String, String> {
        self.export_diagnostics_impl()
    }

    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String> {
        self.upload_dropped_files_impl(paths)
    }

    fn open_file_transfer(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or_else(|| "当前会话未挂载主控制台窗口".to_owned())?;
        let _ = tx.send(WindowCommand::OpenFileTransferWindow {
            device_id: self.session.effective_device_id(),
        });
        Ok(())
    }

    fn open_port_forward(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or_else(|| "当前会话未挂载主控制台窗口".to_owned())?;
        let _ = tx.send(WindowCommand::OpenConsolePortForwardDrawer {
            device_id: Some(self.session.effective_device_id()),
        });
        Ok(())
    }

    fn open_remote_terminal(&self) -> Result<(), String> {
        let tx = self
            .window_cmd_tx
            .as_ref()
            .ok_or_else(|| "当前会话未挂载主控制台窗口".to_owned())?;
        let _ = tx.send(WindowCommand::OpenTerminalWindow {
            device_id: self.session.effective_device_id(),
        });
        Ok(())
    }

    fn open_shortcut_settings(&self) -> Result<(), String> {
        if let Some(tx) = &self.window_cmd_tx {
            let _ = tx.send(WindowCommand::OpenConsoleShortcutSettings);
        }
        Ok(())
    }

    fn reconnect(&self) -> Result<(), String> {
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
            if let Err(err) = session
                .reconnect_and_restart("user requested reconnect", deadline)
                .await
            {
                warn!("主控端手动重连失败：{err}");
            }
        });
        Ok(())
    }

    fn disconnect(&self, reason: &str) -> Result<(), String> {
        self.disconnect_impl(reason)
    }

    fn disconnect_with_auto_lock(&self, lock_before_disconnect: bool) -> Result<(), String> {
        self.disconnect_with_auto_lock_impl(lock_before_disconnect)
    }

    fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        self.local_display_spec_impl()
    }

    fn mac_key_mapping(&self) -> MacKeyMapping {
        self.session.mac_key_mapping()
    }

    fn set_local_cursor_hidden(&self, hidden: bool) {
        let prev = self.local_cursor_hidden.swap(hidden, Ordering::AcqRel);
        if prev == hidden {
            return;
        }
        if hidden {
            if HIDDEN_CURSOR_OWNERS.fetch_add(1, Ordering::AcqRel) == 0 {
                self.apply_or_dispatch_cursor_visibility();
            }
        } else {
            self.release_hidden_cursor_owner();
        }
    }

    fn poll_system_control_acks(&self) -> Vec<SystemControlAck> {
        self.session.drain_system_control_acks()
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), String> {
        self.spawn_control(ControlMessage::SetPrivacyMode { mode }, "set_privacy_mode")
    }

    fn set_lock_on_disconnect(&self, enabled: bool) {
        self.session.set_lock_on_disconnect(enabled);
    }

    fn set_restore_host_audio(&self, restore_on_disconnect: bool) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetRestoreHostAudio {
                restore_on_disconnect,
            },
            "set_restore_host_audio",
        )
    }

    fn set_audio_volume(&self, volume: f32) -> Result<(), String> {
        self.session.set_audio_volume(volume);
        Ok(())
    }

    fn audio_volume(&self) -> f32 {
        self.session.audio_volume()
    }

    fn audio_output_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_output_devices()
    }

    fn selected_audio_output_device(&self) -> Option<String> {
        self.session.selected_local_audio_output_device()
    }

    fn select_audio_output_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_output_device(device_id)
    }

    fn audio_input_devices(&self) -> Vec<AudioDeviceItem> {
        self.session.local_audio_input_devices()
    }

    fn selected_audio_input_device(&self) -> Option<String> {
        self.session.selected_local_audio_input_device()
    }

    fn select_audio_input_device(&self, device_id: Option<String>) -> Result<(), String> {
        self.session.select_local_audio_input_device(device_id)
    }

    fn set_hardware_codec(&self, enabled: bool) -> Result<(), String> {
        self.session.set_prefer_hardware_decoder(enabled);
        self.spawn_control(
            ControlMessage::SetHardwareCodec { enabled },
            "set_hardware_codec",
        )
    }

    fn request_display_modes(&self, display_id: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::ListDisplayModes { display_id },
            "request_display_modes",
        )
    }

    fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.session.available_display_modes(display_id)
    }

    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayMode {
                display_id,
                width,
                height,
                refresh_hz,
            },
            "set_display_mode",
        )
    }

    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), String> {
        self.spawn_control(
            ControlMessage::SetDisplayDpiScale {
                display_id,
                scale_percent,
            },
            "set_display_scale",
        )
    }

    fn set_keyboard_hook_state(&self, canvas_active: bool, capture_system_combos: bool) {
        self.keyboard_hook
            .update_state(canvas_active, capture_system_combos);
    }

    fn set_pointer_lock_active(&self, active: bool) {
        self.pointer_lock.set_active(active);
    }

    fn set_window_opacity(&self, opacity: f32) -> Result<(), String> {
        self.set_window_opacity_impl(opacity)
    }

    fn set_mini_window_mode(&self, enabled: bool) -> Result<(), String> {
        self.set_mini_window_mode_impl(enabled)
    }
}
