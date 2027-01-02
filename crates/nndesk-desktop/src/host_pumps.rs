//! 被控端单会话四平面异步泵（主屏/从属副屏视频发送、光标增量、控制指令、Datagram 输入、
//! Plane 3 批量流、双向剪贴板轮询、静止感知 ABR、免视频轻量 Plane 0+3 模式与可热切音频采集）。
//!
//! @author kongweiguang

#[path = "host_standalone_app.rs"]
pub(crate) mod app;
pub(crate) use nndesk_host_runtime::session_pumps::clip_bulk;
#[path = "host_pumps_fatal.rs"]
mod fatal;
pub(crate) use nndesk_host_runtime::session_pumps::session_cursor as host_cursor;
#[path = "host_pumps_running.rs"]
mod running;
#[path = "host_pumps_subordinate.rs"]
pub(crate) mod subordinate;

pub(crate) use fatal::spawn_host_media_fatal_watcher;
pub use running::{
    PublishedPeerCapabilitiesState, RunningHostSession, run_video_capabilities_publisher,
};

#[path = "host_pumps_guards.rs"]
mod guards;
#[path = "host_pumps_media_init.rs"]
mod media_init;
use guards::{build_session_power_and_file_guards, maybe_start_standalone_app_pump};
pub(crate) use media_init::PendingRecoveryNegotiation;
pub use media_init::SessionPumpHooks;
use media_init::{
    PrimaryMediaInitInput, PrimaryMediaInitOutput, init_primary_media_pipeline,
    is_loopback_endpoint, maybe_spawn_video_caps_publisher, plan_initial_encoding,
    publish_initial_capabilities_ext, reconcile_startup_target_and_notify,
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use crossbeam_channel::bounded;
use nndesk_media::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig};
use nndesk_net::{
    AbrConfig, AbrController, IrohPeerTransport, RelayCapPolicy,
    initial_bitrate_for_path_with_relay, resolve_relay_cap_policy,
};
use nndesk_proto::{AccessMode, PrivacyScreenMode};
use nndesk_session_core::{
    AppError, ControlMessage, HostSessionRecord, InputUipiBlockTracker,
    ports::{
        media::{AudioPlayer, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use host_cursor::PrimaryCursorConfig;
use subordinate::{
    ClipboardTxArgs, DatagramRxArgs, NoopInputInjector, SubordinateDisplayMap, spawn_audio_tx_task,
    spawn_cursor_publisher, spawn_primary_video_bridge,
};

use crate::{
    host_bulk::{BulkRxConfig, DropTargetDirResolver, spawn_bulk_rx_task},
    host_control::{
        ControlRxArgs, HostPowerSessionGuard, build_clamped_stream_profile,
        enforce_software_codec_clamp, spawn_control_rx_task,
    },
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{
        build_host_peer_capabilities_ext, default_platform_capture_backend_label,
        warm_local_net_env_async,
    },
    host_service::{
        HostRuntimeDeps, apply_effective_hardware_encoder_deps, start_host_media_runner_with_meta,
    },
};

/// 为通过鉴权的单个入站会话拉起受管任务（自动识别免视频流轻量 Plane 0+3 会话与全量多屏桌面会话）。
/// 主副屏共用连接配置并由共享预算分配器驱动；应用连接仅挂控制与剪贴板，不启用桌面编码、全局输入或通用批量通道。
pub async fn spawn_session_pumps(
    deps: &HostRuntimeDeps,
    parent_cancel: &CancellationToken,
    mut record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
    hooks: SessionPumpHooks,
) -> Result<RunningHostSession, AppError> {
    let SessionPumpHooks {
        config_root,
        viewport_fit,
        drop_target_resolver,
        system_clipboard,
        preferred_virtual_mic,
        custom_relay_cap_bitrate_kbps,
        elevation_in_progress,
        window_cmd_tx,
        service_adopt_patch_builder,
    } = hooks;
    // 以拓扑刷新后的权威记录启动；若目标编号或几何改变，先让对端更新协商再启动首帧。
    record = reconcile_startup_target_and_notify(deps, &peer, record).await?;
    let session_cancel = parent_cancel.child_token();
    // 严格分离“原始请求偏好”与“启动时刻实时生效能力”：
    // 本轮协商钳制与启动运行器使用 `effective_deps`（消除虚假降级提示）；
    // 传给 `ControlRxContext` 的 `raw_deps` 保留原始 `prefer_hardware_encoder` 与 `prefer_vram_zero_copy`，
    // 使同宿主后续重测恢复时活跃会话仍可恢复硬编与 VRAM 零拷贝。
    let raw_deps = deps;
    let (effective_deps, _) =
        apply_effective_hardware_encoder_deps(raw_deps, raw_deps.prefer_hardware_encoder);
    let deps = &effective_deps;
    if !is_loopback_endpoint(&deps.endpoint) {
        warm_local_net_env_async(&tokio::runtime::Handle::current());
    }
    let standalone = record.connection_purpose
        == nndesk_session_core::ports::transport::ConnectionPurpose::StandaloneApp;
    let interactive = record.owns_interactive_slot();
    let video_free = !record.is_desktop_video_session();
    // 仅当原始配置明确要求软编时才持久化会话请求偏好为 `false`；
    // 若仅因当前快照无硬编而软启动，只钳制本次启动协商副本，不抹除用户/会话硬编请求偏好。
    if interactive && !raw_deps.prefer_hardware_encoder {
        let _ = deps
            .orchestrator
            .set_session_hardware_codec(record.session_id, false);
    }
    if interactive && !deps.prefer_hardware_encoder {
        let n = &mut record.negotiated;
        let before = (n.selected_codec, n.chroma, n.color_depth);
        enforce_software_codec_clamp(n, false);
        if (n.selected_codec, n.chroma, n.color_depth) != before && !session_cancel.is_cancelled() {
            let _ = peer
                .send_control(&ControlMessage::NegotiateStream(record.negotiated.clone()))
                .await;
        }
    }
    let clamped_profile = build_clamped_stream_profile(&record.initial_profile, &record.negotiated);
    let st = peer.stats();
    let endpoint_for_cap = Arc::clone(&deps.endpoint);
    let cap_for_provider = Arc::clone(&custom_relay_cap_bitrate_kbps);
    let relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync> =
        Arc::new(move || {
            resolve_relay_cap_policy(
                &endpoint_for_cap.relay_policy(),
                cap_for_provider.load(Ordering::Acquire),
            )
        });
    let (abr_cfg, initial_fps, enc_cfg) = plan_initial_encoding(
        &record,
        &clamped_profile,
        &st,
        &peer,
        &relay_cap_policy_provider,
    );
    let requested_negotiation = record.negotiated.clone();
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg.clone()));
    let media_runner = Arc::new(Mutex::new(None));
    let mut subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&media_runner), Arc::clone(&active_enc_cfg));
    let mut primary_recovery_rx = None;
    let mut tasks = Vec::new();

    let PrimaryMediaInitOutput {
        encoded_rx_slot,
        injector,
        initial_hw_encode,
        initial_runner_hw_allowed,
        capture_backend,
    } = init_primary_media_pipeline(PrimaryMediaInitInput {
        deps,
        record: &mut record,
        requested_negotiation: &requested_negotiation,
        enc_cfg: &enc_cfg,
        initial_fps,
        video_free,
        peer: &peer,
        media_runner: &media_runner,
        active_enc_cfg: &active_enc_cfg,
        subordinate_runners: &mut subordinate_runners,
        primary_recovery_rx: &mut primary_recovery_rx,
        session_cancel: &session_cancel,
        tasks: &mut tasks,
    })
    .await?;

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    // 使用运行器启动边界最终真实采用的硬编准入值初始化，杜绝外层二次采样漂移或文案判定。
    let active_runner_hw_allowed = Arc::new(AtomicBool::new(initial_runner_hw_allowed));
    let push_initial_ext = interactive
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();
    let initial_published_state = publish_initial_capabilities_ext(
        deps,
        &record,
        interactive,
        &peer,
        initial_hw_encode,
        capture_backend,
        &session_cancel,
    )
    .await;
    let active_capture_backend = Arc::new(Mutex::new(capture_backend));
    let published_video_caps_state = Arc::new(Mutex::new(initial_published_state));

    let (webrtc_slot, webrtc_ctrl_rx, webrtc_dgram_rx) = WebRtcSessionSlot::new();
    subordinate_runners.attach_webrtc_bridge_slot(webrtc_slot.bridge_arc());
    let (cursor_publisher, cursor_publisher_task) = spawn_cursor_publisher(
        Arc::clone(&peer),
        webrtc_slot.clone(),
        session_cancel.clone(),
    );
    subordinate_runners.attach_cursor_publisher(cursor_publisher);
    tasks.push(cursor_publisher_task);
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

    let abr = Arc::new(Mutex::new(AbrController::new_for_path(
        abr_cfg.clone(),
        st.path_kind,
        st.rtt_ms,
    )));
    let active_codec = Arc::new(Mutex::new(record.negotiated.selected_codec));
    let audio_enabled = Arc::new(AtomicBool::new(
        !video_free && record.negotiated.audio_enabled && deps.enable_audio_capture,
    ));
    let selected_output_device = Arc::new(Mutex::new(None::<String>));
    let selected_input_device = Arc::new(Mutex::new(None::<String>));
    let audio_rebind_notify = Arc::new(Notify::new());
    let clipboard_sync = Arc::new(AtomicBool::new(
        interactive && record.initial_profile.clipboard_sync,
    ));
    // 出站去重与入站覆写共享同一代次：远端写入本机剪贴板后必须作废旧出站摘要。
    let clipboard_outbound = nndesk_platform::ClipboardOutboundGuard::new();
    let (power_guard, file_guard) = build_session_power_and_file_guards(
        deps,
        &record,
        config_root.as_deref(),
        viewport_fit.as_ref(),
        video_free,
    );
    let mic_passthrough_enabled = Arc::new(AtomicBool::new(false));
    let voice_intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let voice_op_lock = Arc::new(AsyncMutex::new(()));

    if !video_free {
        debug!("已挂载桌面被控端主屏视频与光标泵");
        if let Some(task) = subordinate_runners.spawn_primary_cursor_pump(&session_cancel) {
            tasks.push(task);
        }
        spawn_primary_video_bridge(
            &peer,
            &subordinate_runners,
            &encoded_rx_slot,
            &session_cancel,
            &mut tasks,
        );
    }

    let input_uipi_blocked = Arc::new(InputUipiBlockTracker::new());
    let local_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    let clip_gate = Arc::new(clip_bulk::ClipGate::new(
        clipboard_sync.load(Ordering::SeqCst),
    ));
    let vclip_mount = Arc::new(crate::virtual_clip_bridge::DesktopVirtualClipboardMount::new());
    let reclaim_notify = CancellationToken::new();
    let app = maybe_start_standalone_app_pump(
        standalone,
        &peer,
        &record,
        deps,
        viewport_fit.clone(),
        enc_cfg,
        abr_cfg,
        &relay_cap_policy_provider,
        &local_clip_shelf,
        &vclip_mount,
        &session_cancel,
    );
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let video_caps_notify = (!video_free && app.is_none()).then(|| Arc::new(Notify::new()));
    let video_caps_force_publish =
        (!video_free && app.is_none()).then(|| Arc::new(AtomicBool::new(false)));
    tasks.push(spawn_control_rx_task(ControlRxArgs {
        app: app.clone(),
        deps: raw_deps.clone(),
        peer_ctrl: Arc::clone(&peer),
        webrtc_slot: webrtc_slot.clone(),
        webrtc_ctrl_rx,
        drop_target_resolver: drop_target_resolver.clone(),
        file_guard: Arc::clone(&file_guard),
        local_clip_shelf: Arc::clone(&local_clip_shelf),
        vclip_mount: Arc::clone(&vclip_mount),
        ext_replied: AtomicBool::new(push_initial_ext),
        orchestrator: Arc::clone(&deps.orchestrator),
        clipboard: deps.clipboard.clone(),
        system_clipboard: system_clipboard.clone(),
        system_control: Arc::clone(&deps.system_control),
        power_guard: power_guard.clone(),
        runner_for_ctrl: Arc::clone(&media_runner),
        subordinate_runners: subordinate_runners.clone(),
        encoded_rx_slot,
        injector_for_ctrl: Arc::clone(&injector),
        abr_for_ctrl: Arc::clone(&abr),
        relay_cap_policy_provider: Arc::clone(&relay_cap_policy_provider),
        cfg_for_ctrl: Arc::clone(&active_enc_cfg),
        active_codec,
        active_hw_encode: Arc::clone(&active_hw_encode),
        active_runner_hw_allowed: Arc::clone(&active_runner_hw_allowed),
        active_capture_backend: Arc::clone(&active_capture_backend),
        capture_backend,
        video_caps_notify: video_caps_notify.clone(),
        video_caps_force_publish: video_caps_force_publish.clone(),
        audio_enabled: Arc::clone(&audio_enabled),
        selected_output_device: Arc::clone(&selected_output_device),
        selected_input_device,
        preferred_virtual_mic,
        audio_rebind_notify: Arc::clone(&audio_rebind_notify),
        clipboard_sync: Arc::clone(&clipboard_sync),
        clipboard_outbound: clipboard_outbound.clone(),
        clip_gate: Arc::clone(&clip_gate),
        mic_passthrough_enabled: Arc::clone(&mic_passthrough_enabled),
        voice_intercom_enabled: Arc::clone(&voice_intercom_enabled),
        mic_player: Arc::clone(&mic_player),
        voice_op_lock: Arc::clone(&voice_op_lock),
        runner_op_lock: Arc::clone(&runner_op_lock),
        input_uipi_blocked: Arc::clone(&input_uipi_blocked),
        elevation_in_progress,
        window_cmd_tx,
        service_adopt_patch_builder,
        peer_capabilities: record.peer_capabilities,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free,
        cancel_ctrl: session_cancel.clone(),
        reclaim_notify: reclaim_notify.clone(),
        primary_recovery_rx,
    }));

    // 4. Plane 1 Datagram 接收泵（高频鼠标移动 + 相对游戏位移 + 反向虚拟麦克风/语音对讲 + 携带编码耗时的 RTT Pong）。
    if standalone {
        tasks.push(clip_bulk::spawn_clipboard_bulk(
            Arc::clone(&peer),
            Arc::clone(&deps.file_transfer),
            Arc::clone(&local_clip_shelf),
            Arc::clone(&clip_gate),
            session_cancel.clone(),
        ));
    }

    if !standalone {
        tasks.push(subordinate::spawn_datagram_rx_task(DatagramRxArgs {
            peer_dgram: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            webrtc_dgram_rx,
            injector_dgram: Arc::clone(&injector),
            runner_dgram: Arc::clone(&media_runner),
            mic_enabled_dgram: Arc::clone(&mic_passthrough_enabled),
            intercom_enabled_dgram: Arc::clone(&voice_intercom_enabled),
            mic_player_dgram: Arc::clone(&mic_player),
            input_uipi_blocked: Arc::clone(&input_uipi_blocked),
            granted_mode: record.granted_mode,
            orchestrator: Arc::clone(&deps.orchestrator),
            session_id: record.session_id,
            cancel_dgram: session_cancel.clone(),
        }));

        let orch_bulk = Arc::clone(&deps.orchestrator);
        let sid_bulk = record.session_id;
        tasks.push(spawn_bulk_rx_task(BulkRxConfig {
            peer: Arc::clone(&peer),
            file_transfer: Arc::clone(&deps.file_transfer),
            download_dir_resolver: Arc::clone(&deps.download_dir_resolver),
            drop_target_resolver,
            allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
            file_guard: Some(Arc::clone(&file_guard)),
            local_clip_shelf: Some(Arc::clone(&local_clip_shelf)),
            terminal_port: deps.terminal_port.clone(),
            granted_mode: record.granted_mode,
            peer_supports_resolved_path: Some(Arc::new(move || {
                orch_bulk
                    .peer_capabilities_ext(sid_bulk)
                    .is_some_and(|c| c.supports(nndesk_proto::FEAT_TRANSFER_RESOLVED_PATH))
            })),
            cancel: session_cancel.clone(),
        }));
    }

    if !video_free {
        tasks.push(subordinate::spawn_abr_loop_task(subordinate::AbrLoopArgs {
            peer_abr: Arc::clone(&peer),
            webrtc_slot: webrtc_slot.clone(),
            streams: subordinate_runners.clone(),
            runner_abr: Arc::clone(&media_runner),
            abr,
            relay_cap_policy_provider,
            cfg_abr: Arc::clone(&active_enc_cfg),
            runner_op_lock: Arc::clone(&runner_op_lock),
            session_id: record.session_id,
            orchestrator: Arc::clone(&deps.orchestrator),
            injector: Arc::clone(&injector),
            cancel_abr: session_cancel.clone(),
        }));
    }
    if interactive {
        if let Some(clipboard) = deps.clipboard.clone()
            && record.granted_mode == AccessMode::FullControl
        {
            tasks.push(subordinate::spawn_clipboard_tx_task(ClipboardTxArgs {
                clipboard,
                system_clipboard,
                file_guard: Arc::clone(&file_guard),
                local_clip_shelf: Arc::clone(&local_clip_shelf),
                orchestrator: Arc::clone(&deps.orchestrator),
                session_id: record.session_id,
                allow_file_transfer: Arc::clone(&deps.allow_file_transfer),
                peer_clip: Arc::clone(&peer),
                webrtc_slot: webrtc_slot.clone(),
                clip_enabled: clipboard_sync,
                clipboard_outbound,
                clip_gate: standalone.then(|| Arc::clone(&clip_gate)),
                cancel_clip: session_cancel.clone(),
            }));
        }

        // 8. 可热开关与热切设备的系统音频环回采集发送泵。
        if !video_free && deps.enable_audio_capture {
            tasks.push(spawn_audio_tx_task(
                Arc::clone(&peer),
                webrtc_slot.clone(),
                audio_enabled,
                selected_output_device,
                audio_rebind_notify,
                session_cancel.clone(),
            ));
        }
    }

    // 每个桌面视频会话仅派生一个串行能力发布任务并纳入 `tasks` 统一取消与回收，
    // 消除异步广播、热重建与对端能力回复之间的乱序覆盖，并确保首次发送完成后才允许后续重通告。
    maybe_spawn_video_caps_publisher(
        &video_caps_notify,
        &video_caps_force_publish,
        deps,
        &peer,
        &webrtc_slot,
        &active_hw_encode,
        &active_capture_backend,
        &published_video_caps_state,
        &session_cancel,
        &mut tasks,
    );

    Ok(RunningHostSession {
        app,
        session_id: record.session_id,
        granted_mode: record.granted_mode,
        video_free: !interactive,
        published_video_caps_state,
        video_caps_notify,
        peer,
        webrtc_slot,
        cancel: session_cancel,
        reclaim_notify,
        media_runner,
        subordinate_runners,
        injector,
        power_guard,
        audio_endpoint: deps.audio_endpoint.clone(),
        mic_passthrough_enabled,
        voice_intercom_enabled,
        mic_player,
        voice_op_lock,
        local_clip_shelf,
        vclip_mount,
        tasks,
    })
}
