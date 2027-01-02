//! 桌面内嵌被控端已授权控制消息副作用分发与 `SystemControlAck` 回执投递助手（`host_control` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    ControlMessage, HostMediaProfileTransaction, SystemControlKind, ports::transport::PeerTransport,
};
use nndesk_domain::AccessMode;

use super::{
    ControlRxContext,
    media_ops::{
        spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
        spawn_rebind_virtual_mic_op, spawn_subscribe_display_op, spawn_unsubscribe_display_op,
        spawn_voice_intercom_op,
    },
};
use crate::{
    host_control_os::{
        spawn_bounded_system_ack_op, spawn_list_display_modes_op, spawn_list_installed_apps_op,
        spawn_lock_remote_input_op, spawn_privacy_mode_op, spawn_privacy_screen_op,
        spawn_request_input_elevation_op, spawn_set_display_mode_op, spawn_set_display_scale_op,
        spawn_tracked_lock_remote_input_op, spawn_tracked_privacy_mode_op,
    },
    host_ext_handlers::{
        WebRtcOfferDeps, spawn_list_apps_catalog_v2_op, spawn_mobile_viewport_fit_op,
    },
    viewer_pumps::LatestClipboardWriter,
};

pub(crate) use nndesk_host_runtime::session_control::{
    TrackedSystemAckRequest, enqueue_system_control_ack, send_system_control_ack,
    send_system_control_ack_tracked, system_control_kind_for,
};

#[path = "host_control_switch.rs"]
mod display_switch;
pub(crate) use display_switch::{ExplicitSwitchArgs, run_locked_explicit_display_switch};

/// 分发通过编排器权限校验后的控制消息异步 OS/媒体副作用；所有耗时操作均下沉至独立后台任务以保持 Plane 0 零阻塞。
/// 应用质量和窗口命令不得复用桌面媒体管线，仅共享剪贴板处理。
pub(super) fn dispatch_authorized_side_effects(
    ctx: &Arc<ControlRxContext>,
    clip_writer: Option<&LatestClipboardWriter>,
    msg: ControlMessage,
    media_profile_transaction: Option<HostMediaProfileTransaction>,
    explicit_display_switch_revision: Option<u64>,
) {
    if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = &msg {
        ctx.subordinate_runners
            .handle_peer_capabilities(*feature_bits);
    }
    if let ControlMessage::GetAppIcons { paths } = msg {
        crate::host_ext_handlers::spawn_icons(
            ctx.peer_ctrl.clone(),
            ctx.system_control.clone(),
            paths,
            ctx.cancel_ctrl.clone(),
            ctx.webrtc_slot.clone(),
        );
        return;
    }
    if ctx.peer_ctrl.connection_purpose()
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp
        && !matches!(
            msg,
            ControlMessage::ClipboardUpdate(_) | ControlMessage::ClipboardVirtualFilesOffer { .. }
        )
    {
        if let ControlMessage::UpdateProfile(profile) = &msg
            && profile.validate().is_ok()
        {
            ctx.clipboard_sync
                .store(profile.clipboard_sync, Ordering::SeqCst);
            ctx.clip_gate.set_enabled(profile.clipboard_sync);
            if !profile.clipboard_sync {
                ctx.local_clip_shelf.clear_and_withdraw();
                ctx.file_guard.clear_clipboard_offered_files();
                ctx.vclip_mount.withdraw();
                // 关闭剪贴板同步的会话不得继续持有剪贴板归属，否则同对端其它会话永远无法同步。
                ctx.orchestrator.release_clipboard_owner_if(ctx.session_id);
            }
        }
        if let Some(app) = &ctx.app {
            app.submit(msg);
        }
        return;
    }
    if ctx.peer_ctrl.route_p2p_control(&msg) {
        return;
    }
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .runner_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        }
        ControlMessage::UpdateProfile(_) if !ctx.video_free => {
            let Some(tx) = media_profile_transaction else {
                tracing::error!(session_id = %ctx.session_id, "Profile 更新缺少原子事务");
                return;
            };
            spawn_hot_profile_update_op(Arc::clone(ctx), tx);
        }
        ControlMessage::SwitchDisplay { display_id } if !ctx.video_free => {
            let Some(expected_revision) = explicit_display_switch_revision else {
                tracing::error!(session_id = %ctx.session_id, display_id, "SwitchDisplay 缺少显式切屏修订号");
                return;
            };
            let c_switch = Arc::clone(ctx);
            tokio::spawn(async move {
                run_locked_explicit_display_switch(
                    ExplicitSwitchArgs {
                        runner_op_lock: &c_switch.runner_op_lock,
                        orchestrator: &c_switch.orchestrator,
                        session_id: c_switch.session_id,
                        subordinate_runners: &c_switch.subordinate_runners,
                        media_runner: &c_switch.runner_for_ctrl,
                        capture_backend: c_switch.capture_backend,
                        webrtc_slot: &c_switch.webrtc_slot,
                        peer: &c_switch.peer_ctrl,
                    },
                    display_id,
                    expected_revision,
                )
                .await;
            });
        }
        ControlMessage::SubscribeDisplay {
            display_id,
            profile,
        } if !ctx.video_free => {
            spawn_subscribe_display_op(Arc::clone(ctx), display_id, profile);
        }
        ControlMessage::UnsubscribeDisplay { display_id } => {
            spawn_unsubscribe_display_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect,
        } if ctx.granted_mode == AccessMode::FullControl => {
            ctx.power_guard
                .set_restore_host_audio_on_disconnect(restore_on_disconnect);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_rebind_notify.notify_one();
        }
        ControlMessage::SelectAudioInputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_input_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id.clone();
            if ctx.mic_passthrough_enabled.load(Ordering::SeqCst)
                && !ctx.voice_intercom_enabled.load(Ordering::SeqCst)
            {
                spawn_rebind_virtual_mic_op(Arc::clone(ctx), device_id);
            }
        }
        ControlMessage::SetHardwareCodec { enabled } if !ctx.video_free => {
            spawn_hardware_codec_toggle_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetMicPassthrough { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_mic_passthrough_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetVoiceIntercom { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_voice_intercom_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::ClipboardUpdate(payload)
            if ctx.granted_mode == AccessMode::FullControl
                && ctx.clipboard_sync.load(Ordering::Relaxed)
                && ctx.orchestrator.owns_clipboard_sync(ctx.session_id) =>
        {
            ctx.vclip_mount.withdraw();
            // 远端覆写了本机剪贴板：作废旧出站摘要，使本地重新复制回原内容能再次发送。
            ctx.clipboard_outbound.invalidate();
            if let Some(writer) = clip_writer {
                writer.submit(payload);
            }
        }
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn, entries, ..
        } if ctx.granted_mode == AccessMode::FullControl
            && ctx.clipboard_sync.load(Ordering::Relaxed)
            && ctx.orchestrator.owns_clipboard_sync(ctx.session_id)
            && (ctx.app.is_none()
                || ctx
                    .orchestrator
                    .peer_capabilities_ext(ctx.session_id)
                    .is_some_and(|caps| {
                        caps.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE)
                    })) =>
        {
            if withdrawn || entries.is_empty() {
                ctx.vclip_mount.withdraw();
            } else {
                let weak_peer = Arc::downgrade(&ctx.peer_ctrl);
                let provider: crate::viewer_virtual_files::TransportProviderFn =
                    Arc::new(move || {
                        weak_peer.upgrade().map(|peer| {
                            Arc::new(crate::shared_peer::SharedPeerTransport::new(peer))
                                as Arc<dyn nndesk_application::ports::transport::PeerTransport>
                        })
                    });
                ctx.vclip_mount.mount_tree(
                    tokio::runtime::Handle::current(),
                    provider,
                    &entries,
                    ctx.system_clipboard.clone(),
                );
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "执行远端电源或安全组合键",
                move || sys.execute_power_action(action),
                |_| {},
            );
        }
        ControlMessage::LockRemoteInput { locked }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_lock_remote_input_op(Arc::clone(ctx), locked);
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_privacy_screen_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::TrackedSetPrivacyMode { mode, request_seq }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_tracked_privacy_mode_op(Arc::clone(ctx), mode, request_seq);
        }
        ControlMessage::TrackedLockRemoteInput {
            locked,
            request_seq,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_tracked_lock_remote_input_op(Arc::clone(ctx), locked, request_seq);
        }
        ControlMessage::SystemControlAckTracked { .. } => {}
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let guard = ctx.power_guard.clone();
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "切换被控端物理扬声器静音",
                move || guard.run_host_mute_operation(muted),
                move |guard| guard.set_host_audio_muted_state(muted),
            );
        }
        ControlMessage::ListDisplayModes { display_id } => {
            spawn_list_display_modes_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetDisplayMode {
            display_id,
            width,
            height,
            refresh_hz,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_mode_op(Arc::clone(ctx), display_id, width, height, refresh_hz);
        }
        ControlMessage::SetDisplayScale {
            display_id,
            scale_percent,
        }
        | ControlMessage::SetDisplayDpiScale {
            display_id,
            scale_percent,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_scale_op(Arc::clone(ctx), display_id, scale_percent);
        }
        ControlMessage::ListInstalledApps => {
            spawn_list_installed_apps_op(Arc::clone(ctx));
        }
        ControlMessage::ListAppsCatalogV2 => {
            spawn_list_apps_catalog_v2_op(
                Arc::clone(&ctx.peer_ctrl),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel_ctrl.clone(),
            );
        }
        ControlMessage::ListStandaloneApps { request_id } => {
            crate::host_ext_handlers::spawn_list_standalone_apps_op(
                Arc::clone(&ctx.peer_ctrl),
                ctx.webrtc_slot.clone(),
                Arc::clone(&ctx.system_control),
                ctx.cancel_ctrl.clone(),
                request_id,
                ctx.granted_mode == AccessMode::FullControl,
            );
        }
        ControlMessage::PeerCapabilitiesExt { .. } => {
            if ctx.request_video_capabilities_publish(true) {
                ctx.ext_replied.store(true, Ordering::Release);
            } else if ctx.video_free && !ctx.ext_replied.swap(true, Ordering::AcqRel) {
                let peer = Arc::clone(&ctx.peer_ctrl);
                let slot = ctx.webrtc_slot.clone();
                let host_caps = ctx.orchestrator.host_capabilities();
                let capture_backend = *ctx
                    .active_capture_backend
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let reply = crate::host_net_diag::build_host_peer_capabilities_ext(
                    ctx.active_hw_encode.load(Ordering::Relaxed),
                    capture_backend,
                    &host_caps,
                );
                tokio::spawn(async move {
                    let _ = slot.send_control_prefer_p2p(&peer, &reply).await;
                });
            }
        }
        ControlMessage::MobileViewportFitRequest { .. }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            if let Some(params) = nndesk_protocol::MobileViewportFitParams::from_message(&msg) {
                spawn_mobile_viewport_fit_op(
                    Arc::clone(&ctx.peer_ctrl),
                    ctx.webrtc_slot.clone(),
                    Arc::clone(&ctx.system_control),
                    ctx.power_guard.clone(),
                    params,
                    ctx.cancel_ctrl.clone(),
                );
            }
        }
        ControlMessage::WebRtcSignal { kind, payload, .. } => {
            crate::host_ext_handlers::handle_desktop_webrtc_signal(
                &ctx.webrtc_slot,
                kind,
                payload,
                WebRtcOfferDeps {
                    peer: Arc::clone(&ctx.peer_ctrl),
                    session_id: ctx.session_id,
                    host_deps: ctx.deps.clone(),
                    drop_target_resolver: ctx.drop_target_resolver.clone(),
                    file_guard: Arc::clone(&ctx.file_guard),
                    local_clip_shelf: Arc::clone(&ctx.local_clip_shelf),
                    primary_runner: Arc::clone(&ctx.runner_for_ctrl),
                    subordinate_runners: ctx.subordinate_runners.clone(),
                    granted_mode: ctx.granted_mode,
                    cancel: ctx.cancel_ctrl.clone(),
                },
            );
        }
        ControlMessage::LaunchRemoteApp {
            name,
            executable_path,
            args,
        } if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LaunchApp,
                "远程启动桌面应用",
                move || sys.launch_remote_app(&name, &executable_path, &args),
                |_| {},
            );
        }
        ControlMessage::RequestInputElevation => {
            if ctx.granted_mode == AccessMode::FullControl {
                spawn_request_input_elevation_op(Arc::clone(ctx));
            } else {
                enqueue_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::EnableHostService,
                    false,
                    Some("观看模式会话禁止请求启用被控端高权限系统服务".to_owned()),
                );
            }
        }
        _ => {}
    }
}
