//! 无头被控端桌面视频会话主屏媒体运行器、视频桥与光标泵初始化（`session_pumps` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    AppError, ControlMessage, HostSessionRecord, StreamNegotiation,
    ports::{
        media::{EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, PrivacyScreenMode};
use nndesk_media::{
    FrameBufferPool, HostEncoderRecoveryReceiver, HostMediaConfig, HostMediaRunner,
};
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    SessionPumpDeps,
    fatal::spawn_host_media_fatal_watcher,
    media::{self, spawn_runner_bridges, start_host_media_runner_with_meta},
    running::PublishedPeerCapabilitiesState,
    session_cursor::PrimaryCursorConfig,
    subordinate::{NoopInputInjector, SubordinateDisplayMap},
};
use crate::host_net_diag::{
    build_host_peer_capabilities_ext, default_platform_capture_backend_label,
};

/// 以拓扑刷新后的权威记录启动；若目标编号或几何改变，先让对端更新协商再启动首帧。
pub(super) async fn reconcile_startup_target_and_notify(
    deps: &SessionPumpDeps,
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

/// 主屏媒体运行器初始化输入参数包。
pub(super) struct PrimaryMediaInitArgs<'a> {
    pub deps: &'a SessionPumpDeps,
    pub record: &'a mut HostSessionRecord,
    pub requested_negotiation: &'a StreamNegotiation,
    pub enc_cfg: &'a EncoderConfig,
    pub initial_fps: u16,
    pub video_free: bool,
    pub push_initial_ext: bool,
    pub peer: &'a Arc<IrohPeerTransport>,
    pub media_runner: &'a Arc<Mutex<Option<HostMediaRunner>>>,
    pub active_enc_cfg: &'a Arc<Mutex<EncoderConfig>>,
    pub subordinate_runners: &'a mut SubordinateDisplayMap,
    pub session_cancel: &'a CancellationToken,
    pub initial_bridge_cancel: &'a CancellationToken,
    pub tasks: &'a mut Vec<JoinHandle<()>>,
}

/// 主屏媒体初始化输出状态。
pub(super) struct PrimaryMediaInitOutput {
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub initial_hw_encode: bool,
    pub capture_backend: &'static str,
    pub primary_recovery_rx: Option<HostEncoderRecoveryReceiver>,
    pub initial_published_state: Option<PublishedPeerCapabilitiesState>,
}

/// 根据会话是否免视频决定拉起主屏采集编码运行器、发布初始扩展能力或回退到空输入注入器。
/// 约束：能力扩展消息必须先于 IDR、视频桥和光标泵发布，避免首帧抢先暴露未协商的光标语义。
pub(super) async fn init_primary_media_pipeline(
    args: PrimaryMediaInitArgs<'_>,
) -> Result<PrimaryMediaInitOutput, AppError> {
    let PrimaryMediaInitArgs {
        deps,
        record,
        requested_negotiation,
        enc_cfg,
        initial_fps,
        video_free,
        push_initial_ext,
        peer,
        media_runner,
        active_enc_cfg,
        subordinate_runners,
        session_cancel,
        initial_bridge_cancel,
        tasks,
    } = args;

    if video_free {
        return Ok(PrimaryMediaInitOutput {
            injector: Arc::new(Mutex::new(
                Box::new(NoopInputInjector) as Box<dyn InputInjector>
            )),
            initial_hw_encode: deps.prefer_hardware_encoder,
            capture_backend: default_platform_capture_backend_label(),
            primary_recovery_rx: None,
            initial_published_state: None,
        });
    }

    let planned_cursor_mode = subordinate_runners.configure_primary_cursor(PrimaryCursorConfig {
        display_id: record.negotiated.display_id,
        binding_generation: record.session_generation,
        requested_mode: record.current_profile.cursor_mode,
        backend_label: default_platform_capture_backend_label(),
        view_only: record.granted_mode == AccessMode::ViewOnly,
        peer_supported: deps
            .orchestrator
            .peer_capabilities_ext(record.session_id)
            .is_some_and(|caps| caps.supports(nndesk_protocol::FEAT_CURSOR_PRESENTATION)),
        privacy_active: deps.system_control.effective_privacy_mode() != PrivacyScreenMode::Off,
    });
    let still_refinement_enabled = deps
        .orchestrator
        .peer_capabilities_ext(record.session_id)
        .is_some_and(|caps| caps.supports(nndesk_protocol::FEAT_STILL_REFINEMENT));
    subordinate_runners.set_still_refinement_enabled(still_refinement_enabled);
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let media_config = HostMediaConfig {
        initial_display_id: record.negotiated.display_id,
        target_fps: initial_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    }
    .with_cursor_capture_mode(planned_cursor_mode)
    .with_backpressure_token(peer.video_send_backpressure_token(record.negotiated.display_id))
    .with_still_refinement_flag(
        subordinate_runners.still_refinement_enabled_flag(),
        media::build_still_refinement_link_probe(
            Arc::clone(peer),
            record.negotiated.display_id,
            Arc::clone(active_enc_cfg),
        ),
    );
    let started = start_host_media_runner_with_meta(
        deps,
        record.negotiated.selected_codec,
        enc_cfg.clone(),
        media_config,
        pool,
        &record.peer_capabilities,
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
    let negotiation_changed = next_negotiation.selected_codec != record.negotiated.selected_codec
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
    let mut initial_published_state = None;
    // 能力必须先于 IDR、视频桥和光标泵发布，避免首帧抢先暴露未协商的光标语义。
    if push_initial_ext && !session_cancel.is_cancelled() {
        let host_caps = deps.orchestrator.host_capabilities();
        let sent_bits = nndesk_protocol::encode_host_video_capability_bits(&host_caps);
        if peer
            .send_control(&build_host_peer_capabilities_ext(
                started.hw_encode,
                started.capture_backend,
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
                hw_encode: started.hw_encode,
                capture_backend: started.capture_backend,
            });
        }
    }
    let primary_recovery_rx = Some(started.runner.encoder_recovery_receiver());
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
    *media_runner.lock().unwrap_or_else(|p| p.into_inner()) = Some(started.runner);
    let current_privacy = deps.system_control.effective_privacy_mode() != PrivacyScreenMode::Off;
    let _ = subordinate_runners.set_cursor_privacy_active(current_privacy);
    subordinate_runners.reconcile_cursor_capture_modes().await;
    let video_bridge = {
        let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(runner) = runner_guard.as_ref() else {
            return Err(AppError::InvalidState(
                "启动期主媒体运行器已被并发回收".to_owned(),
            ));
        };
        spawn_runner_bridges(
            runner,
            Arc::clone(peer),
            subordinate_runners.clone(),
            initial_bridge_cancel.clone(),
            primary_generation,
        )
    };
    tasks.push(video_bridge);
    if let Some(task) = subordinate_runners.spawn_primary_cursor_pump(initial_bridge_cancel) {
        tasks.push(task);
    }
    let mut injector = (deps.injector_factory)(deps.displays.clone())?;
    injector.set_input_owner_session(record.session_id, record.session_generation);
    Ok(PrimaryMediaInitOutput {
        injector: Arc::new(Mutex::new(injector)),
        initial_hw_encode: started.hw_encode,
        capture_backend: started.capture_backend,
        primary_recovery_rx,
        initial_published_state,
    })
}
