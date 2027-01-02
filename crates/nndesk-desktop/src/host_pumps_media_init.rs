//! 桌面内嵌被控端单会话启动前拓扑对账、钩子参数包与主屏媒体初始化（拆离自 `host_pumps.rs`）。
//!
//! @author kongweiguang

use super::*;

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
pub(super) fn is_loopback_endpoint(endpoint: &nndesk_transport::IrohTransportEndpoint) -> bool {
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
/// 启动前向编排器对账权威采集目标；若目标编号或几何改变，先同步对端协商再拉起首帧。
pub(super) async fn reconcile_startup_target_and_notify(
    deps: &HostRuntimeDeps,
    peer: &Arc<IrohPeerTransport>,
    record: HostSessionRecord,
) -> Result<HostSessionRecord, AppError> {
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
    Ok(current_record)
}

/// 主屏媒体管线初始化输出，供 `spawn_session_pumps` 装配后续四平面泵。
pub(super) struct PrimaryMediaInitOutput {
    pub encoded_rx_slot: Arc<
        Mutex<(
            crossbeam_channel::Receiver<nndesk_application::ports::media::EncodedFrame>,
            u64,
        )>,
    >,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub initial_hw_encode: bool,
    pub initial_runner_hw_allowed: bool,
    pub capture_backend: &'static str,
}

/// 主屏媒体管线初始化输入上下文。
pub(super) struct PrimaryMediaInitInput<'a> {
    pub deps: &'a HostRuntimeDeps,
    pub record: &'a mut HostSessionRecord,
    pub requested_negotiation: &'a nndesk_application::StreamNegotiation,
    pub enc_cfg: &'a EncoderConfig,
    pub initial_fps: u16,
    pub video_free: bool,
    pub peer: &'a Arc<IrohPeerTransport>,
    pub media_runner: &'a Arc<Mutex<Option<nndesk_media::HostMediaRunner>>>,
    pub active_enc_cfg: &'a Arc<Mutex<EncoderConfig>>,
    pub subordinate_runners: &'a mut SubordinateDisplayMap,
    pub primary_recovery_rx: &'a mut Option<nndesk_media::HostEncoderRecoveryReceiver>,
    pub session_cancel: &'a CancellationToken,
    pub tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
}

/// 初始化主屏采集编码管线与致命退出监听器；免视频轻量会话仅挂载空注入器。
pub(super) async fn init_primary_media_pipeline(
    input: PrimaryMediaInitInput<'_>,
) -> Result<PrimaryMediaInitOutput, AppError> {
    let PrimaryMediaInitInput {
        deps,
        record,
        requested_negotiation,
        enc_cfg,
        initial_fps,
        video_free,
        peer,
        media_runner,
        active_enc_cfg,
        subordinate_runners,
        primary_recovery_rx,
        session_cancel,
        tasks,
    } = input;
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
                    Arc::clone(peer),
                    record.negotiated.display_id,
                    Arc::clone(active_enc_cfg),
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
            *primary_recovery_rx = Some(started.runner.encoder_recovery_receiver());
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
                Arc::clone(peer),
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
    Ok(PrimaryMediaInitOutput {
        encoded_rx_slot,
        injector,
        initial_hw_encode,
        initial_runner_hw_allowed,
        capture_backend,
    })
}

/// 根据实时传输路径、RTT 与中继策略钳位首帧码率/帧率并构造 `AbrConfig` 与 `EncoderConfig`。
pub(super) fn plan_initial_encoding(
    record: &HostSessionRecord,
    clamped_profile: &nndesk_domain::StreamProfile,
    st: &nndesk_application::ports::transport::PeerConnectionStats,
    peer: &IrohPeerTransport,
    relay_cap_policy_provider: &Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
) -> (AbrConfig, u16, EncoderConfig) {
    let relay_cap_policy = relay_cap_policy_provider();
    peer.set_video_relay_cap_policy(relay_cap_policy);
    let path_kbps = initial_bitrate_for_path_with_relay(
        clamped_profile,
        st.path_kind,
        st.rtt_ms,
        relay_cap_policy,
    );
    let mut abr_cfg = AbrConfig::from_profile_with_relay(clamped_profile, relay_cap_policy);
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
    (abr_cfg, initial_fps, enc_cfg)
}

/// 若需在首帧阶段立即通告扩展视频能力，则尽力发送并记录已发布快照。
pub(super) async fn publish_initial_capabilities_ext(
    deps: &HostRuntimeDeps,
    record: &HostSessionRecord,
    interactive: bool,
    peer: &IrohPeerTransport,
    initial_hw_encode: bool,
    capture_backend: &'static str,
    session_cancel: &CancellationToken,
) -> Option<PublishedPeerCapabilitiesState> {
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
    initial_published_state
}

/// 为桌面被控端视频能力变化与硬编状态漂移挂载周期发布任务。
#[allow(clippy::too_many_arguments)]
pub(super) fn maybe_spawn_video_caps_publisher(
    video_caps_notify: &Option<Arc<Notify>>,
    video_caps_force_publish: &Option<Arc<AtomicBool>>,
    deps: &HostRuntimeDeps,
    peer: &Arc<IrohPeerTransport>,
    webrtc_slot: &WebRtcSessionSlot,
    active_hw_encode: &Arc<AtomicBool>,
    active_capture_backend: &Arc<Mutex<&'static str>>,
    published_video_caps_state: &Arc<Mutex<Option<PublishedPeerCapabilitiesState>>>,
    session_cancel: &CancellationToken,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    if let (Some(notify), Some(force_publish)) = (
        video_caps_notify.as_ref(),
        video_caps_force_publish.as_ref(),
    ) {
        let orch_pub = Arc::clone(&deps.orchestrator);
        let peer_pub = Arc::clone(peer);
        let webrtc_slot_pub = webrtc_slot.clone();
        let hw_encode_pub = Arc::clone(active_hw_encode);
        let backend_pub = Arc::clone(active_capture_backend);
        let published_pub = Arc::clone(published_video_caps_state);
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
}
