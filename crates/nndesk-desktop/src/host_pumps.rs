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
#[cfg(test)]
pub(crate) use subordinate::{
    AbrExhaustedSettlement, AbrSwitchConfirmArgs, RuntimeDisplayRecoveryReconcileArgs,
    apply_abr_exhausted_settlement, run_locked_abr_display_switch_confirm,
    run_locked_abr_display_switch_confirmed, run_locked_abr_display_switch_exhausted,
    run_locked_runtime_display_recovery_reconcile,
};

/// 待重试的运行期显示恢复协商状态：绑定运行器实例、恢复代次、设备身份、拓扑代际与显式切屏修订号，
/// 防止发送失败后拓扑将同一数字 ID 改绑他屏时误发错误几何参数。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingRecoveryNegotiation {
    pub(crate) runner_instance_id: u64,
    pub(crate) recovery_generation: u64,
    pub(crate) display_id: u16,
    pub(crate) device_name: String,
    pub(crate) validated_topology_gen: u64,
    pub(crate) explicit_selection_revision: u64,
}

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use crossbeam_channel::bounded;
use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord, InputUipiBlockTracker,
    ports::{
        media::{AudioPlayer, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, PrivacyScreenMode};
use nndesk_media::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig};
use nndesk_transport::{
    AbrConfig, AbrController, IrohPeerTransport, RelayCapPolicy,
    initial_bitrate_for_path_with_relay, resolve_relay_cap_policy,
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

impl crate::host_service::HostRuntimeService {
    /// 同步发出会话与监听取消信号；调用方可随后异步等待有界资源回收。
    pub fn request_shutdown(&self) {
        self.cancel.cancel();
    }

    /// 查询停止信号是否已发出，供托管者确认 Drop 兜底路径立即生效。
    pub fn is_shutdown_requested(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// 单会话入站管线共享的桌面宿主回调与跨会话并发守卫参数包（避免超长参数列表并保持调用点自解释）。
pub struct SessionPumpHooks {
    pub config_root: Option<PathBuf>,
    pub viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub drop_target_resolver: Option<DropTargetDirResolver>,
    pub system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub custom_relay_cap_bitrate_kbps: Arc<AtomicU32>,
    pub elevation_in_progress: Arc<AtomicBool>,
    pub window_cmd_tx: Option<crossbeam_channel::Sender<crate::runtime::WindowCommand>>,
    pub service_adopt_patch_builder: Option<crate::host_service::ServiceAdoptPatchBuilder>,
}

/// 判定端点是否处于禁用中继且仅绑定本机环回地址的隔离模式，
/// 避免环回测试会话在后台拉起公网 DNS 与 STUN 探测；生产局域网或中继模式保持原有预热行为。
fn is_loopback_endpoint(endpoint: &nndesk_transport::IrohTransportEndpoint) -> bool {
    matches!(
        endpoint.relay_policy(),
        nndesk_application::ports::transport::RelayPolicy::Disabled
    ) && endpoint.local_peer_address().is_ok_and(|addr| {
        addr.relay_url.is_none()
            && !addr.direct_addrs.is_empty()
            && addr.direct_addrs.iter().all(|raw| {
                raw.parse::<std::net::SocketAddr>()
                    .is_ok_and(|sock| sock.ip().is_loopback())
            })
    })
}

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
        == nndesk_application::ports::transport::ConnectionPurpose::StandaloneApp;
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
    let relay_cap_policy = relay_cap_policy_provider();
    peer.set_video_relay_cap_policy(relay_cap_policy);
    let path_kbps = initial_bitrate_for_path_with_relay(
        &clamped_profile,
        st.path_kind,
        st.rtt_ms,
        relay_cap_policy,
    );
    let mut abr_cfg = AbrConfig::from_profile_with_relay(&clamped_profile, relay_cap_policy);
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
    let requested_negotiation = record.negotiated.clone();
    let active_enc_cfg = Arc::new(Mutex::new(enc_cfg.clone()));
    let media_runner = Arc::new(Mutex::new(None));
    let mut subordinate_runners =
        SubordinateDisplayMap::new(Arc::clone(&media_runner), Arc::clone(&active_enc_cfg));
    let mut primary_recovery_rx = None;
    let mut tasks = Vec::new();

    let (encoded_rx_slot, injector, initial_hw_encode, initial_runner_hw_allowed, capture_backend) =
        if video_free {
            let (_etx, erx) = bounded(1);
            (
                Arc::new(Mutex::new((erx, 0))),
                Arc::new(Mutex::new(
                    Box::new(NoopInputInjector) as Box<dyn InputInjector>
                )),
                deps.prefer_hardware_encoder,
                deps.prefer_hardware_encoder,
                default_platform_capture_backend_label(),
            )
        } else {
            let planned_cursor_mode =
                subordinate_runners.configure_primary_cursor(PrimaryCursorConfig {
                    display_id: record.negotiated.display_id,
                    binding_generation: record.session_generation,
                    requested_mode: record.current_profile.cursor_mode,
                    backend_label: default_platform_capture_backend_label(),
                    view_only: record.granted_mode == AccessMode::ViewOnly,
                    peer_supported: deps
                        .orchestrator
                        .peer_capabilities_ext(record.session_id)
                        .is_some_and(|caps| {
                            caps.supports(nndesk_protocol::FEAT_CURSOR_PRESENTATION)
                        }),
                    privacy_active: deps.system_control.effective_privacy_mode()
                        != PrivacyScreenMode::Off,
                });
            let still_refinement_enabled = deps
                .orchestrator
                .peer_capabilities_ext(record.session_id)
                .is_some_and(|caps| caps.supports(nndesk_protocol::FEAT_STILL_REFINEMENT));
            subordinate_runners.set_still_refinement_enabled(still_refinement_enabled);
            let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
            let media_config = HostMediaConfig {
                initial_display_id: record.negotiated.display_id,
                target_fps: initial_fps,
                capture_timeout_ms: 16,
                encoded_queue_depth: 4,
                cursor_queue_depth: 16,
                ..HostMediaConfig::default()
            }
            .with_cursor_capture_mode(planned_cursor_mode)
            .with_backpressure_token(
                peer.video_send_backpressure_token(record.negotiated.display_id),
            )
            .with_still_refinement_flag(
                subordinate_runners.still_refinement_enabled_flag(),
                crate::host_service::build_still_refinement_link_probe(
                    Arc::clone(&peer),
                    record.negotiated.display_id,
                    Arc::clone(&active_enc_cfg),
                ),
            );
            let started = start_host_media_runner_with_meta(
                deps,
                record.negotiated.selected_codec,
                enc_cfg.clone(),
                &record.peer_capabilities,
                media_config,
                pool,
                true,
            )
            .await?;
            let primary_generation = subordinate_runners
                .attach_primary_runner(&started.runner, record.negotiated.display_id)
                .ok_or_else(|| AppError::InvalidState("主屏光标 runner 挂载失败".to_owned()))?;
            let effective = started.effective;
            let encoder_config = started.encoder_config.clone();
            let next_negotiation = nndesk_media::apply_effective_format_to_negotiation(
                &record.negotiated,
                requested_negotiation.selected_codec,
                requested_negotiation.chroma,
                requested_negotiation.color_depth,
                &effective,
                false,
            );
            let negotiation_changed = next_negotiation.selected_codec
                != record.negotiated.selected_codec
                || next_negotiation.chroma != record.negotiated.chroma
                || next_negotiation.color_depth != record.negotiated.color_depth
                || next_negotiation.adjustment_reasons != record.negotiated.adjustment_reasons;
            record.negotiated = next_negotiation.clone();
            *active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner()) = encoder_config;
            let _ = deps.orchestrator.commit_effective_stream(
                record.session_id,
                record.session_generation,
                next_negotiation.clone(),
            );
            if negotiation_changed && !session_cancel.is_cancelled() {
                let _ = peer
                    .send_control(&ControlMessage::NegotiateStream(next_negotiation))
                    .await;
            }
            primary_recovery_rx = Some(started.runner.encoder_recovery_receiver());
            if let Some(requested) = started.runner.validated_startup_request() {
                subordinate_runners
                    .cursor_registry()
                    .confirm_initial_fallback(
                        record.negotiated.display_id,
                        primary_generation,
                        started.runner.runner_id(),
                        requested,
                    );
            }
            // 光标回退已确认也不能保证接收端拿到首图，保留原有的启动刷新。
            started.runner.request_idr();
            tasks.push(spawn_host_media_fatal_watcher(
                started.runner.fatal_exit_receiver(),
                Arc::clone(&peer),
                Arc::clone(&deps.orchestrator),
                record.session_id,
                session_cancel.clone(),
            ));
            let erx = Arc::new(Mutex::new((
                started.runner.encoded_receiver().clone(),
                primary_generation,
            )));
            let mut inj_box = match started.paired_injector {
                Some(paired) => paired,
                None => (deps.injector_builder)(deps.displays.clone())?,
            };
            inj_box.set_input_owner_session(record.session_id, record.session_generation);
            *media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
            let current_privacy =
                deps.system_control.effective_privacy_mode() != PrivacyScreenMode::Off;
            let _ = subordinate_runners.set_cursor_privacy_active(current_privacy);
            subordinate_runners.reconcile_cursor_capture_modes().await;
            (
                erx,
                Arc::new(Mutex::new(inj_box)),
                started.hw_encode,
                started.effective_hw_allowed,
                started.capture_backend,
            )
        };

    let active_hw_encode = Arc::new(AtomicBool::new(initial_hw_encode));
    // 使用运行器启动边界最终真实采用的硬编准入值初始化，杜绝外层二次采样漂移或文案判定。
    let active_runner_hw_allowed = Arc::new(AtomicBool::new(initial_runner_hw_allowed));
    // 音视频会话或对端握手中已发送 PeerCapabilitiesExt 的 v3 轻量池立即回发扩展能力；纯单发 RPC 保持静默按需回包。
    let push_initial_ext = interactive
        || deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some();
    let mut initial_published_state = None;
    if push_initial_ext && !session_cancel.is_cancelled() {
        let host_caps = deps.orchestrator.host_capabilities();
        let sent_bits = nndesk_protocol::encode_host_video_capability_bits(&host_caps);
        if peer
            .send_control(&build_host_peer_capabilities_ext(
                initial_hw_encode,
                capture_backend,
                &host_caps,
            ))
            .await
            .is_ok()
            && nndesk_protocol::encode_host_video_capability_bits(
                &deps.orchestrator.host_capabilities(),
            ) == sent_bits
        {
            initial_published_state = Some(PublishedPeerCapabilitiesState {
                video_caps_bits: sent_bits,
                hw_encode: initial_hw_encode,
                capture_backend,
            });
        }
    }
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
    let clipboard_outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(ref vf) = viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let power_guard = HostPowerSessionGuard::new(Arc::clone(&deps.system_control))
        .with_input_lock_owner(format!("host-session:{}", record.session_id.0))
        .with_viewport_fit(viewport_fit.clone());
    if inherit_viewport_fit {
        power_guard.mark_viewport_fit_touched();
    }
    let file_guard = Arc::new(
        (*crate::host_file_security::build_desktop_file_access_guard(
            config_root.as_deref(),
            &(deps.download_dir_resolver)(),
            record.auth_method,
            deps.allow_file_transfer.load(Ordering::Relaxed),
        ))
        .clone()
        .with_dynamic_assist_toggle(Arc::clone(&deps.allow_file_transfer)),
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
    let app = standalone.then(|| {
        let shelf = local_clip_shelf.clone();
        let mount = vclip_mount.clone();
        app::AppPump::start(app::Start {
            peer: peer.clone(),
            record: record.clone(),
            orchestrator: Arc::clone(&deps.orchestrator),
            system: deps.system_control.clone(),
            viewport: viewport_fit,
            hardware: deps.prefer_hardware_encoder,
            vram: deps.prefer_vram_zero_copy,
            config: enc_cfg,
            abr: abr_cfg,
            relay_cap_policy_provider: Arc::clone(&relay_cap_policy_provider),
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
                    .is_some_and(|c| c.supports(nndesk_protocol::FEAT_TRANSFER_RESOLVED_PATH))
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
