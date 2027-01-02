//! 主控端 Plane 0 控制消息接收任务、剪贴板最新值写入器与远程提权状态判定子模块。
//!
//! @author kongweiguang

#[path = "../viewer_pumps_audio.rs"]
mod audio;
mod clipboard_writer;
mod lifecycle;
#[path = "../viewer_pumps_renegotiate.rs"]
mod renegotiate;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_media::ViewerMediaRunner;
use nndesk_proto::{CursorStreamScope, FEAT_CURSOR_PRESENTATION};
use nndesk_session_core::{ControlMessage, StreamNegotiation};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub use audio::ViewerAudioCommand;
pub(crate) use clipboard_writer::{LatestClipboardWriter, barrier_clipboard_before_paste};
pub use lifecycle::should_activate_uac_warning_for_rejection;
use lifecycle::spawn_serialized_voice_capture_start;
pub(in crate::viewer_pumps) use lifecycle::teardown_viewer_pipelines;
pub(super) use renegotiate::rebuild_secondary_decoders;
pub(in crate::viewer_pumps) use renegotiate::spawn_service_takeover_auto_reconnect;
use renegotiate::{handle_hot_stream_renegotiation, rebuild_viewer_decoder};

use super::telemetry::IdrRequestDispatcher;
use crate::{
    shared_peer::now_unix_us, viewer_clock_sync::ClockSyncFilter, viewer_session::LiveViewerSession,
};

#[cfg(test)]
#[path = "../../tests/suites/viewer_clipboard_barrier.rs"]
mod barrier_tests;

/// Plane 0 控制接收协程共享上下文。
pub(super) struct ViewerControlRxArgs {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) transport: Arc<dyn nndesk_session_core::ports::transport::PeerTransport>,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<StreamNegotiation>>,
    pub(super) hw_decoder: Arc<AtomicBool>,
    /// 最近一次显式下发/应用的硬解偏好，用于区分“用户切换偏好”与“实际硬解降级”。
    pub(super) last_applied_prefer_hw: Arc<AtomicBool>,
    /// 独立副屏解码器集合：硬解偏好切换时必须与主屏同步重建，避免旧硬件解码器继续钉在旧偏好。
    pub(super) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(super) reset_recovery_gate: Arc<AtomicBool>,
    pub(super) clock_sync: Arc<ClockSyncFilter>,
    pub(super) idr_dispatcher: IdrRequestDispatcher,
    pub(super) generation: nndesk_proto::SessionGeneration,
    pub(super) cancel: CancellationToken,
    pub(super) termination: Arc<super::termination::ViewerTerminationCoordinator>,
}

/// 生成主控端 Plane 0 控制消息接收任务，完整处理剪贴板、显示器拓扑、光标形状、热切解码器与异常断线收尾。
pub(super) fn spawn_viewer_control_rx(args: ViewerControlRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let clip_writer = args.session.clipboard.clone().map(|clip| {
            let writer = LatestClipboardWriter::default();
            let handle = writer.spawn_worker(clip, args.cancel.clone());
            (writer, handle)
        });
        let mut remote_disconnect_reason: Option<String> = None;
        loop {
            let msg = tokio::select! {
                _ = args.cancel.cancelled() => break,
                res = args.transport.recv_control() => match res {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        remote_disconnect_reason = Some("远端主机已关闭控制通道".to_owned());
                        break;
                    }
                    Err(err) => {
                        remote_disconnect_reason = Some(format!("远端控制通道连接中断：{err}"));
                        break;
                    }
                }
            };
            if args.session.diag_router.deliver_control_message(&msg) {
                continue;
            }
            if args.transport.route_p2p_control(&msg) {
                continue;
            }
            match msg {
                ControlMessage::PeerCapabilitiesExt {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                } => {
                    args.session
                        .catalog
                        .capabilities
                        .send_replace(Some(feature_bits));
                    let supports_cursor_presentation =
                        feature_bits & FEAT_CURSOR_PRESENTATION == FEAT_CURSOR_PRESENTATION;
                    // 喂入光标协调器：能力变化时立即清空旧状态，旧端按后端标签推断采集形态
                    // （<= v0.1.30 macOS "SCK" / Linux "PipeWire" → Embedded）。
                    args.session.cursor_coordinator().set_peer_capabilities(
                        supports_cursor_presentation,
                        Some(capture_backend.as_str()),
                    );
                    // 能力变化会清空协调器旧状态：对所有已知显示器递增脏版本号驱动重绘。
                    let known_displays: Vec<u16> = args
                        .session
                        .orchestrator
                        .snapshot()
                        .displays
                        .iter()
                        .map(|d| d.id)
                        .collect();
                    for display_id in known_displays {
                        args.session.bump_cursor_revision(display_id);
                    }
                    let _ = args.session.orchestrator.update_remote_capabilities_ext(
                        args.generation,
                        nndesk_session_core::PeerCapabilitiesExtInfo {
                            feature_bits,
                            hw_encode,
                            capture_backend,
                        },
                    );
                    args.session.notify_all_session_windows();
                }
                ControlMessage::RemoteFilesOffered { offer_id, files } => {
                    if args.session.clipboard_sync.load(Ordering::Relaxed) {
                        crate::viewer_virtual_files::mount_offered_remote_files(
                            &args.session,
                            offer_id,
                            files,
                        );
                        args.session.notify_all_session_windows();
                    }
                }
                ControlMessage::ClipboardVirtualFilesOffer {
                    offer_id,
                    withdrawn,
                    entries,
                    ..
                } => {
                    tracing::debug!(
                        offer_id,
                        withdrawn,
                        entry_count = entries.len(),
                        "主控端收到远端 ClipboardVirtualFilesOffer"
                    );
                    if args.session.clipboard_sync.load(Ordering::Relaxed) {
                        if withdrawn || entries.is_empty() {
                            crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
                        } else {
                            crate::viewer_virtual_files::mount_offered_virtual_tree(
                                &args.session,
                                offer_id,
                                entries,
                            );
                        }
                        args.session.notify_all_session_windows();
                    }
                }
                ControlMessage::AppIconsResponse { icons } => {
                    args.session.catalog.publish_icons(icons)
                }
                ControlMessage::AppsCatalogV2 { apps } => {
                    args.session.update_apps_catalog_v2(apps);
                }
                ControlMessage::StandaloneApps {
                    request_id,
                    apps,
                    error,
                } => {
                    args.session
                        .catalog
                        .publish_standalone(request_id, apps, error);
                }
                ControlMessage::ClipboardUpdate(payload) => {
                    crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
                    args.session.notify_all_session_windows();
                    if args.session.clipboard_sync.load(Ordering::Relaxed)
                        && let Some((ref writer, _)) = clip_writer
                    {
                        // 远端覆写了本机剪贴板：必须作废旧摘要，否则用户随后重新复制回原内容会被当成“已发送”而静默丢弃。
                        args.session.clipboard_outbound.invalidate();
                        writer.submit(payload);
                    }
                }
                ControlMessage::HostInfo {
                    host_os,
                    host_name,
                    capabilities,
                } => {
                    let _ = args.session.orchestrator.update_remote_host_info(
                        args.generation,
                        host_os,
                        Some(host_name.clone()),
                        capabilities,
                    );
                    args.session
                        .notify_remote_host_name(Some(host_os), &host_name);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::DisplayTopology(displays) => {
                    let _ = args
                        .session
                        .orchestrator
                        .update_displays(args.generation, displays);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::CursorShape(shape) => {
                    // 旧版光标形状消息：喂入协调器按旧后端推断采集形态，同时保留遗留路径兼容。
                    let display_id = args
                        .session
                        .orchestrator
                        .snapshot()
                        .active_display_id
                        .unwrap_or(0);
                    let accepted = args
                        .session
                        .cursor_coordinator()
                        .on_legacy_cursor_shape(display_id, shape.clone());
                    if accepted {
                        args.session.bump_cursor_revision(display_id);
                        args.session.notify_display_window(display_id);
                    }
                    args.session.record_cursor_shape(shape);
                }
                ControlMessage::CursorPresentationChanged(update) => {
                    // 现代光标呈现迁移：交由会话统一入口按流 Scope 喂入协调器、
                    // 取回精确 CommittedCursorPresentation 并原子调和会话 profile。
                    let _ = args.session.apply_cursor_presentation_update(update);
                }
                ControlMessage::CursorState(update) => {
                    // 现代按流光标状态：位置、可见性与形状增量喂入协调器。
                    let display_id = match &update.stream {
                        CursorStreamScope::Display { display_id, .. } => *display_id,
                        CursorStreamScope::AppWindow { stream_slot, .. } => *stream_slot,
                    };
                    let accepted = args.session.cursor_coordinator().on_cursor_state(update);
                    if accepted {
                        args.session.bump_cursor_revision(display_id);
                        args.session.notify_display_window(display_id);
                    }
                }
                ControlMessage::DisplayModesList { display_id, modes } => {
                    args.session.update_display_modes(display_id, modes);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::InstalledAppsList { apps } => {
                    args.session.update_installed_apps(apps);
                }
                ControlMessage::AudioDevicesUpdated { .. } => {
                    args.session.notify_all_session_windows();
                }
                ControlMessage::SystemControlAck {
                    action,
                    accepted,
                    detail,
                } => {
                    match action {
                        nndesk_session_core::SystemControlKind::InputElevationRequired => {
                            if accepted {
                                // 被动 UIPI 恢复探测（detail 为空）绝不自动撤掉横幅，防止用户点击提权途中横幅闪烁。
                                if detail
                                    .as_deref()
                                    .map(str::trim)
                                    .is_some_and(|s| !s.is_empty())
                                {
                                    args.session.uac_warning.store(false, Ordering::Relaxed);
                                }
                            } else if should_activate_uac_warning_for_rejection(detail.as_deref()) {
                                args.session.uac_warning.store(true, Ordering::Relaxed);
                            }
                        }
                        nndesk_session_core::SystemControlKind::EnableHostService if accepted => {
                            args.session.uac_warning.store(false, Ordering::Relaxed);
                        }
                        nndesk_session_core::SystemControlKind::HostServiceTakeover if accepted => {
                            args.session.uac_warning.store(false, Ordering::Relaxed);
                            args.termination.mark_service_takeover_auto_reconnect();
                        }
                        _ => {}
                    }
                    if action == nndesk_session_core::SystemControlKind::MuteHostAudio {
                        args.session.apply_host_mute_ack(accepted);
                    }
                    if action == nndesk_session_core::SystemControlKind::MicPassthrough {
                        if accepted && args.session.is_mic_requested() {
                            spawn_serialized_voice_capture_start(
                                Arc::clone(&args.session),
                                nndesk_session_core::SystemControlKind::MicPassthrough,
                                detail,
                                args.cancel.clone(),
                            );
                            continue;
                        }
                        args.session.mic_passthrough.store(false, Ordering::Release);
                        if !accepted {
                            args.session.set_mic_requested(false);
                        }
                        args.session.stop_mic_capture_if_idle();
                    }
                    if action == nndesk_session_core::SystemControlKind::VoiceIntercom {
                        if accepted && args.session.is_voice_intercom_requested() {
                            spawn_serialized_voice_capture_start(
                                Arc::clone(&args.session),
                                nndesk_session_core::SystemControlKind::VoiceIntercom,
                                detail,
                                args.cancel.clone(),
                            );
                            continue;
                        }
                        args.session.voice_intercom.store(false, Ordering::Release);
                        if !accepted {
                            args.session.set_voice_intercom_requested(false);
                        }
                        args.session.stop_mic_capture_if_idle();
                    }
                    if action == nndesk_session_core::SystemControlKind::HardwareCodec && accepted {
                        let prefer_hw = args.session.prefer_hardware_decoder();
                        // 比较已安装偏好而非实际加速状态：软件降级时 hw_decoder=false，
                        // 不能把同一偏好的迟到 ACK 误判为需要再次重建软件解码器。
                        if prefer_hw != args.last_applied_prefer_hw.load(Ordering::Acquire) {
                            let codec = args
                                .active_negotiated
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .selected_codec;
                            rebuild_viewer_decoder(&args, codec, prefer_hw).await;
                            rebuild_secondary_decoders(&args, prefer_hw).await;
                        }
                        args.last_applied_prefer_hw
                            .store(prefer_hw, Ordering::Release);
                    }
                    args.session
                        .push_system_control_ack(nndesk_ui::SystemControlAck {
                            action,
                            accepted,
                            detail,
                        });
                }
                ControlMessage::SystemControlAckTracked {
                    action,
                    request_seq,
                    accepted,
                    effective_privacy_mode,
                    input_locked,
                    recovery_pending,
                    detail,
                } => {
                    args.session.push_tracked_system_control_ack(
                        nndesk_ui::TrackedSystemControlAck {
                            action,
                            request_seq,
                            accepted,
                            effective_privacy_mode,
                            input_locked,
                            recovery_pending,
                            detail,
                        },
                    );
                }
                ControlMessage::NegotiateStream(next_neg) => {
                    handle_hot_stream_renegotiation(&args, next_neg).await;
                }
                ControlMessage::Pong {
                    client_ts_us,
                    host_rx_us,
                    ..
                } => {
                    args.clock_sync
                        .record_pong(client_ts_us, host_rx_us, now_unix_us());
                }
                ControlMessage::SessionClosing { reason } => {
                    info!("收到远端会话关闭通知：{reason}");
                    remote_disconnect_reason = Some(reason);
                    break;
                }
                ControlMessage::SessionTakenOver {
                    by_client_name,
                    reason,
                } => {
                    info!(
                        by_client_name = %by_client_name,
                        "当前远控会话已被同账号另一台设备接管，抑制自动重连：{reason}"
                    );
                    args.termination.suppress_auto_reconnect_for_takeover();
                    remote_disconnect_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }

        if let Some((_, handle)) = clip_writer {
            handle.abort();
        }
        crate::viewer_virtual_files::clear_offered_remote_files(&args.session);
        if let Some(reason) = remote_disconnect_reason {
            let _ = args.termination.handle_control_termination(reason).await;
        }
    })
}
