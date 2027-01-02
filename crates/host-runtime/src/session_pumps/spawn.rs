//! 无头被控端单会话四平面任务泵总装启动流程（`session_pumps` 子模块）。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord, InputUipiBlockTracker,
    ports::{
        media::{AudioPlayer, EncoderConfig},
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::AccessMode;
use nndesk_transport::{
    AbrConfig, AbrController, IrohPeerTransport, initial_bitrate_for_path_with_relay,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use super::{
    SessionPumpDeps, app, clip_bulk,
    media::{
        AbrTaskArgs, TopologyDriftSync, build_negotiated_stream_profile, spawn_abr_task,
        spawn_audio_tx_task, spawn_cursor_publisher,
    },
    media_init::{PrimaryMediaInitArgs, PrimaryMediaInitOutput, init_primary_media_pipeline},
    running::{RunningHostSession, run_video_capabilities_publisher},
    subordinate::{DatagramRxArgs, SubordinateDisplayMap, spawn_datagram_rx_task},
};
use crate::{
    bulk_handler::{BulkRxDeps, spawn_bulk_rx_task},
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{build_host_peer_capabilities_ext, warm_local_net_env_async},
    session_control::{
        ClipboardTxArgs, ControlRxArgs, SessionControlState, enforce_software_codec_clamp,
        spawn_clipboard_tx_task, spawn_control_rx_task,
    },
    session_vclip_bridge::HostVirtualClipboardMount,
};

/// 携带环回隔离标记启动单会话四平面任务泵：
/// `loopback_only == true` 时跳过后台 `warm_local_net_env_async`，防止环回测试拉起公网 DNS/STUN 探测。
pub(crate) async fn spawn_session_pumps_with_loopback(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
    loopback_only: bool,
) -> Result<RunningHostSession, AppError> {
    // 以拓扑刷新后的权威记录启动；若目标编号或几何改变，先让对端更新协商再启动首帧。
    let previous_target = (
        record.negotiated.display_id,
        record.negotiated.width,
        record.negotiated.height,
    );
    let current_record = deps
        .orchestrator
        .reconcile_startup_capture_target(record.session_id, None)
        .ok_or_else(|| AppError::NotFound("入站会话已在媒体启动前结束".to_owned()))?;
    if previous_target
        != (
            current_record.negotiated.display_id,
            current_record.negotiated.width,
            current_record.negotiated.height,
        )
    {
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            peer.send_control(&ControlMessage::NegotiateStream(
                current_record.negotiated.clone(),
            )),
        )
        .await
        .map_err(|_| AppError::Timeout("同步刷新后的采集目标协商超时".to_owned()))??;
    }
    record = current_record;
    let session_cancel = parent_cancel.child_token();
    if !loopback_only {
        warm_local_net_env_async(&tokio::runtime::Handle::current());
    }
    let standalone = record.connection_purpose
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
    let interactive = record.owns_interactive_slot();
    let video_free = !record.is_desktop_video_session();
    if interactive && !deps.prefer_hardware_encoder {
        let _ = deps
            .orchestrator
            .set_session_hardware_codec(record.session_id, false);
        let n = &mut record.negotiated;
        let before = (n.selected_codec, n.chroma, n.color_depth);
        enforce_software_codec_clamp(n, false);
        if (n.selected_codec, n.chroma, n.color_depth) != before && !session_cancel.is_cancelled() {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(record.negotiated.clone()))
                .await;
        }
    }
    let negotiated_profile =
        build_negotiated_stream_profile(&record.initial_profile, &record.negotiated);
    let st = peer.stats();
    let relay_cap_policy = (deps.relay_cap_policy_provider)();
    peer.set_video_relay_cap_policy(relay_cap_policy);
    let path_kbps = initial_bitrate_for_path_with_relay(
        &negotiated_profile,
        st.path_kind,
        st.rtt_ms,
        relay_cap_policy,
    );
    let mut abr_cfg = AbrConfig::from_profile_with_relay(&negotiated_profile, relay_cap_policy);
    // 按真实路径与 RTT 的有效边界钳位首帧码率与帧率：Relay/Connecting 绝不能被 profile 的
    // `min_bitrate_kbps`（2~10 Mbps）反向抬升或从首帧起就跑满 60/120fps，避免启动瞬间撑爆中继缓冲区。
    let (path_floor_kbps, path_cap_kbps) =
        abr_cfg.effective_path_bitrate_bounds(st.path_kind, st.rtt_ms);
    let initial_bitrate_kbps = path_kbps
        .min(record.negotiated.initial_bitrate_kbps)
        .clamp(path_floor_kbps, path_cap_kbps);
    let (path_min_fps, path_max_fps) = abr_cfg.effective_path_fps_bounds(st.path_kind, st.rtt_ms);
    let initial_fps = record
        .negotiated
        .target_fps
        .clamp(path_min_fps, path_max_fps);
    abr_cfg.initial_bitrate_kbps = initial_bitrate_kbps;

    let enc_cfg = EncoderConfig {
        width: record.negotiated.width,
        height: record.negotiated.height,
        target_fps: initial_fps,
        bitrate_kbps: initial_bitrate_kbps,
        chroma: record.negotiated.chroma,
        color_depth: record.negotiated.color_depth,
        intra_refresh: true,
    };

    let initial_bridge_cancel = session_cancel.child_token();
    let (webrtc_slot, webrtc_ctrl_rx, webrtc_dgram_rx) = WebRtcSessionSlot::new();
    let media_runner = Arc::new(Mutex::new(None));
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg.clone()));
    let mut subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&media_runner), Arc::clone(&active_enc_cfg));
    subordinate_runners.attach_webrtc_bridge_slot(webrtc_slot.bridge_arc());
    let (cursor_publisher, cursor_publisher_task) = spawn_cursor_publisher(
        Arc::clone(&peer),
        webrtc_slot.clone(),
        session_cancel.clone(),
    );
    subordinate_runners.attach_cursor_publisher(cursor_publisher);
    let mut tasks = vec![cursor_publisher_task];
    let requested_negotiation = record.negotiated.clone();
    let push_initial_ext = interactive
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();

    let PrimaryMediaInitOutput {
        injector,
        initial_hw_encode,
        capture_backend,
        primary_recovery_rx,
        initial_published_state,
    } = init_primary_media_pipeline(PrimaryMediaInitArgs {
        deps,
        record: &mut record,
        requested_negotiation: &requested_negotiation,
        enc_cfg: &enc_cfg,
        initial_fps,
        video_free,
        push_initial_ext,
        peer: &peer,
        media_runner: &media_runner,
        active_enc_cfg: &active_enc_cfg,
        subordinate_runners: &mut subordinate_runners,
        session_cancel: &session_cancel,
        initial_bridge_cancel: &initial_bridge_cancel,
        tasks: &mut tasks,
    })
    .await?;

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    let active_capture_backend = Arc::new(Mutex::new(capture_backend));
    let published_video_caps_state = Arc::new(Mutex::new(initial_published_state));
    if video_free && push_initial_ext && !session_cancel.is_cancelled() {
        let host_caps = deps.orchestrator.host_capabilities();
        let _ = peer
            .send_control(&build_host_peer_capabilities_ext(
                initial_hw_encode,
                capture_backend,
                &host_caps,
            ))
            .await;
    }

    if !video_free {
        let primary_idr = Arc::clone(&media_runner);
        let sub_idr = subordinate_runners.clone();
        peer.set_on_display_idr_needed(Arc::new(move |display_id| {
            if !sub_idr.request_idr_for(display_id)
                && let Some(r) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                r.request_idr();
            }
        }));
    }

    let runner_bridge_cancel = Arc::new(Mutex::new(initial_bridge_cancel));
    let abr = Arc::new(Mutex::new(AbrController::new_for_path(
        abr_cfg.clone(),
        st.path_kind,
        st.rtt_ms,
    )));
    let clipboard_sync_enabled = Arc::new(AtomicBool::new(
        interactive && record.initial_profile.clipboard_sync,
    ));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_notify = Arc::new(Notify::new());
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(ref vf) = deps.viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let control_state = Arc::new(
        SessionControlState::new(deps.prefer_hardware_encoder)
            .with_input_lock_owner(format!("host-session:{}", record.session_id.0))
            .with_viewport_fit(deps.viewport_fit.clone()),
    );
    if inherit_viewport_fit {
        control_state
            .viewport_fit_touched
            .store(true, Ordering::SeqCst);
    }
    let file_guard = crate::host_file_security::build_headless_file_access_guard(
        deps.config_root.as_deref(),
        &deps.download_dir,
        deps.is_system_service,
        record.auth_method,
        deps.allow_file_transfer,
    );
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let voice_intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));

    let voice_op_lock = Arc::new(AsyncMutex::new(()));
    let input_uipi_blocked = Arc::new(InputUipiBlockTracker::new());
    let virtual_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    // 出站去重与入站覆写共享同一代次：远端写入本机剪贴板后必须作废旧出站摘要。
    let clipboard_outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
    let clip_gate = Arc::new(clip_bulk::ClipGate::new(
        clipboard_sync_enabled.load(Ordering::SeqCst),
    ));
    let vclip_mount = Arc::new(HostVirtualClipboardMount::new(deps.clipboard.clone()));
    let reclaim_notify = CancellationToken::new();
    let app = standalone.then(|| {
        let shelf = virtual_clip_shelf.clone();
        let mount = vclip_mount.clone();
        app::AppPump::start(app::Start {
            peer: peer.clone(),
            record: record.clone(),
            orchestrator: Arc::clone(&deps.orchestrator),
            system: deps.system_control.clone(),
            viewport: deps.viewport_fit.clone(),
            hardware: deps.prefer_hardware_encoder,
            vram: deps.prefer_vram_zero_copy,
            config: enc_cfg,
            abr: abr_cfg,
            relay_cap_policy_provider: Arc::clone(&deps.relay_cap_policy_provider),
            cancel: session_cancel.clone(),
            withdraw: Box::new(move || {
                mount.withdraw();
                shelf.clear_and_withdraw();
            }),
        })
    });
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let video_caps_notify = (!video_free && app.is_none()).then(|| Arc::new(Notify::new()));
    let video_caps_force_publish =
        (!video_free && app.is_none()).then(|| Arc::new(AtomicBool::new(false)));
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        app: app.clone(),
        deps: deps.clone(),
        peer: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_ctrl_rx,
        file_guard: Arc::clone(&file_guard),
        virtual_clip_shelf: Arc::clone(&virtual_clip_shelf),
        vclip_mount: Arc::clone(&vclip_mount),
        ext_replied: AtomicBool::new(push_initial_ext),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
        clipboard_outbound: clipboard_outbound.clone(),
        clip_gate: Arc::clone(&clip_gate),
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        audio_notify: Arc::clone(&audio_notify),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        voice_op_lock: Arc::clone(&voice_op_lock),
        runner_op_lock: Arc::clone(&runner_op_lock),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        control_state: Arc::clone(&control_state),
        system_control: deps.system_control.clone(),
        media_runner: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        runner_bridge_cancel,
        injector: Arc::clone(&injector),
        abr: Arc::clone(&abr),
        active_enc_cfg: Arc::clone(&active_enc_cfg),
        active_codec,
        active_hw_encode: Arc::clone(&active_hw_encode),
        active_capture_backend: Arc::clone(&active_capture_backend),
        capture_backend,
        video_caps_notify: video_caps_notify.clone(),
        video_caps_force_publish: video_caps_force_publish.clone(),
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel: session_cancel.clone(),
        reclaim_notify: reclaim_notify.clone(),
        primary_recovery_rx,
    }));

    if interactive
        && record.granted_mode == AccessMode::FullControl
        && let Some(clip) = &deps.clipboard
    {
        tasks.push(spawn_clipboard_tx_task(ClipboardTxArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            file_guard: Arc::clone(&file_guard),
            virtual_clip_shelf: Arc::clone(&virtual_clip_shelf),
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            allow_file_transfer: deps.allow_file_transfer,
            clipboard: Arc::clone(clip),
            clipboard_sync_enabled: Arc::clone(&clipboard_sync_enabled),
            clipboard_outbound,
            clip_gate: standalone.then(|| Arc::clone(&clip_gate)),
            cancel: session_cancel.clone(),
        }));
    }

    if standalone {
        tasks.push(clip_bulk::spawn_clipboard_bulk(
            Arc::clone(&peer),
            Arc::clone(&deps.file_transfer),
            Arc::clone(&virtual_clip_shelf),
            Arc::clone(&clip_gate),
            session_cancel.clone(),
        ));
    }

    if !standalone {
        tasks.push(spawn_datagram_rx_task(DatagramRxArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            webrtc_dgram_rx,
            injector: Arc::clone(&injector),
            media_runner: Arc::clone(&media_runner),
            mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
            voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
            mic_player: Arc::clone(&mic_player),
            input_uipi_blocked: Arc::clone(&input_uipi_blocked),
            granted_mode: record.granted_mode,
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            cancel: session_cancel.clone(),
        }));

        let orch_bulk = Arc::clone(&deps.orchestrator);
        let sid_bulk = record.session_id;
        tasks.push(spawn_bulk_rx_task(BulkRxDeps {
            peer: Arc::clone(&peer),
            file_transfer: Arc::clone(&deps.file_transfer),
            download_dir: deps.download_dir.clone(),
            file_guard: Some(file_guard),
            virtual_clip_shelf: Some(Arc::clone(&virtual_clip_shelf)),
            terminal_backend: deps.terminal_backend.clone(),
            granted_mode: record.granted_mode,
            allow_file_transfer: deps.allow_file_transfer,
            peer_supports_resolved_path: Some(Arc::new(move || {
                orch_bulk
                    .peer_capabilities_ext(sid_bulk)
                    .is_some_and(|c| c.supports(nndesk_protocol::FEAT_TRANSFER_RESOLVED_PATH))
            })),
            cancel: session_cancel.clone(),
        }));
    }

    if !video_free {
        tasks.push(spawn_abr_task(AbrTaskArgs {
            peer: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            streams: subordinate_runners.clone(),
            media_runner: Arc::clone(&media_runner),
            abr: Arc::clone(&abr),
            relay_cap_policy_provider: Arc::clone(&deps.relay_cap_policy_provider),
            active_enc_cfg: Arc::clone(&active_enc_cfg),
            runner_op_lock: Arc::clone(&runner_op_lock),
            drift_sync: TopologyDriftSync {
                session_id: record.session_id,
                orchestrator: Arc::clone(&deps.orchestrator),
                injector: Arc::clone(&injector),
                allow_live_enumerate: deps.displays_override.is_none(),
            },
            cancel: session_cancel.clone(),
        }));

        if deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                webrtc_slot.clone(),
                audio_enabled,
                selected_output_device,
                audio_notify,
                session_cancel.clone(),
            ));
        }
    }

    // 每个桌面视频会话仅派生一个串行能力发布任务并纳入 `tasks` 统一取消与回收，
    // 消除异步广播、热重建与对端能力回复之间的乱序覆盖，并确保首次发送完成后才允许后续重通告。
    if let (Some(notify), Some(force_publish)) = (
        video_caps_notify.as_ref(),
        video_caps_force_publish.as_ref(),
    ) {
        let orch_pub = Arc::clone(&deps.orchestrator);
        let peer_pub = Arc::clone(&peer);
        let webrtc_slot_pub = webrtc_slot.clone();
        let hw_encode_pub = Arc::clone(&active_hw_encode);
        let backend_pub = Arc::clone(&active_capture_backend);
        let published_pub = Arc::clone(&published_video_caps_state);
        let notify_pub = Arc::clone(notify);
        let force_pub = Arc::clone(force_publish);
        let cancel_pub = session_cancel.clone();
        tasks.push(tokio::spawn(run_video_capabilities_publisher(
            notify_pub,
            force_pub,
            published_pub,
            cancel_pub,
            move || {
                (
                    orch_pub.host_capabilities(),
                    hw_encode_pub.load(Ordering::Acquire),
                    *backend_pub.lock().unwrap_or_else(|p| p.into_inner()),
                )
            },
            move |host_caps, hw_encode, capture_backend| {
                let msg = build_host_peer_capabilities_ext(hw_encode, capture_backend, &host_caps);
                let webrtc_slot = webrtc_slot_pub.clone();
                let peer = Arc::clone(&peer_pub);
                async move {
                    webrtc_slot
                        .send_control_prefer_p2p(&peer, &msg)
                        .await
                        .is_ok()
                }
            },
        )));
    }

    Ok(RunningHostSession {
        app,
        interactive,
        video_free,
        session_id: record.session_id,
        peer,
        webrtc_slot,
        granted_mode: record.granted_mode,
        published_video_caps_state,
        video_caps_notify,
        cancel: session_cancel,
        reclaim_notify,
        media_runner,
        subordinate_runners,
        injector,
        system_control: Arc::clone(&deps.system_control),
        audio_endpoint: deps.audio_endpoint.clone(),
        control_state,
        virtual_clip_shelf,
        vclip_mount,
        mic_passthrough_enabled,
        voice_intercom_enabled,
        mic_player,
        voice_op_lock,
        tasks,
    })
}
