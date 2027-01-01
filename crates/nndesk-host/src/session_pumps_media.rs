//! 无头被控端媒体运行器启动（三级显存零拷贝回退）、帧桥接、静止感知 ABR 与音频环回发送任务（`session_pumps` 子模块）。
//!
//! @author kongweiguang

#[path = "session_pumps_vram.rs"]
mod vram;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, HostSessionOrchestrator, SessionTopologySyncState,
    StreamNegotiation,
    ports::media::{AudioFrame, DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::{SessionId, StreamProfile, TransportPathKind, VideoCodecKind};
use nndesk_media::{
    AudioCapturerFactory, CaptureFactory, EffectiveVideoFormat, FrameBufferPool, HostMediaConfig,
    HostMediaRunner, capture::is_display_resolution_drifted, has_audio_capture_endpoint,
};
use nndesk_protocol::{DatagramPacket, DisplayDescriptor};
use nndesk_transport::{
    AbrAdjustmentReason, AbrConfig, AbrController, CongestionLevel, IrohPeerTransport,
    RelayCapPolicy,
};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{
    SessionPumpDeps,
    session_cursor::{CursorPublisher, CursorTransport},
    subordinate::SubordinateDisplayMap,
};
use crate::{
    host_ext_handlers::WebRtcSessionSlot, host_net_diag::default_platform_capture_backend_label,
};

/// 启动无头会话唯一的光标 FIFO 消费者，与桌面宿主共用有界确认语义。
pub(super) fn spawn_cursor_publisher(
    peer: Arc<IrohPeerTransport>,
    slot: WebRtcSessionSlot,
    cancel: CancellationToken,
) -> (CursorPublisher, JoinHandle<()>) {
    let transport: CursorTransport = Arc::new(move |message| {
        let peer = Arc::clone(&peer);
        let slot = slot.clone();
        Box::pin(async move { slot.send_control_prefer_p2p(&peer, &message).await.is_ok() })
    });
    CursorPublisher::spawn(transport, 64, cancel)
}

/// 构造绑定到指定显示槽位的 Wave B 静止无损补帧链路健康探测钩子。
pub(crate) fn build_still_refinement_link_probe(
    peer: Arc<IrohPeerTransport>,
    display_id: u16,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
) -> nndesk_media::StillRefinementLinkProbe {
    let bp = peer.video_send_backpressure_token(display_id);
    let weak_peer = Arc::downgrade(&peer);
    nndesk_media::StillRefinementLinkProbe::new(move || {
        use nndesk_application::ports::transport::PeerTransport;
        let Some(peer) = weak_peer.upgrade() else {
            return nndesk_media::StillRefinementLinkHealth {
                is_direct_p2p: false,
                rtt_ms: u32::MAX,
                packet_loss_pct: 100.0,
                backpressured: true,
                target_bitrate_kbps: 0,
            };
        };
        let stats = peer.stats();
        let target_bitrate_kbps = active_enc_cfg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bitrate_kbps;
        nndesk_media::StillRefinementLinkHealth {
            is_direct_p2p: matches!(
                stats.path_kind,
                TransportPathKind::DirectLan | TransportPathKind::DirectWan
            ),
            rtt_ms: stats.rtt_ms,
            packet_loss_pct: stats.packet_loss_pct,
            backpressured: bp.is_backpressured(),
            target_bitrate_kbps,
        }
    })
}

/// 根据宿主机基础 `StreamProfile` 与真实协商出的 `StreamNegotiation` 合成会话初始有效配置。
pub fn build_negotiated_stream_profile(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> StreamProfile {
    let mut profile = base.clone();
    profile.preferred_codec = negotiated.selected_codec;
    profile.chroma = negotiated.chroma;
    profile.color_depth = negotiated.color_depth;
    profile.target_fps = negotiated.target_fps.clamp(1, 240);
    profile.audio_enabled = negotiated.audio_enabled;
    let init_kbps = negotiated.initial_bitrate_kbps.max(256);
    profile.min_bitrate_kbps = base.min_bitrate_kbps.min(init_kbps).max(256);
    profile.max_bitrate_kbps = base
        .max_bitrate_kbps
        .max(init_kbps)
        .max(profile.min_bitrate_kbps);
    profile
}

/// 使用协商后的真实 `StreamProfile` 与初始码率构造 `AbrController`。
pub fn build_negotiated_abr_controller(
    base: &StreamProfile,
    negotiated: &StreamNegotiation,
) -> AbrController {
    let negotiated_profile = build_negotiated_stream_profile(base, negotiated);
    let mut cfg = AbrConfig::from_profile(&negotiated_profile);
    cfg.initial_bitrate_kbps = negotiated
        .initial_bitrate_kbps
        .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
    AbrController::new(cfg)
}

/// 无头被控端媒体运行器启动结果：同时携带权威生效编码格式、归一化配置、启动边界硬编准入与采集后端短标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
    pub hw_encode: bool,
    pub effective_hw_allowed: bool,
    pub capture_backend: &'static str,
}

/// Stage 1 预构造的无头被控端候选编码器：确保在暂停旧采集租约或打开 DXGI 输出复制前完成初始化。
pub(crate) struct PreparedHostEncoder {
    kind: PreparedHostEncoderKind,
    #[cfg(any(windows, target_os = "macos"))]
    codec: VideoCodecKind,
    #[cfg(any(windows, target_os = "macos"))]
    requested_cfg: EncoderConfig,
    effective_hw_allowed: bool,
    #[cfg(windows)]
    fallback_request: nndesk_media::EncoderSelectionRequest,
    #[cfg(windows)]
    encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
    #[cfg(windows)]
    require_hardware_admission: bool,
}

enum PreparedHostEncoderKind {
    #[cfg(any(windows, target_os = "macos"))]
    ZeroCopy(vram::PreparedZeroCopyEncoder),
    Standard(Box<nndesk_media::SelectedEncoder>),
}

/// 启动无头主机普通采集路径，保留运行器跨屏复用的协商上限。
fn spawn_standard_runner(
    selected: nndesk_media::SelectedEncoder,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    capturer_factory: super::CapturerFactoryFn,
    effective_hw_allowed: bool,
) -> Result<StartedHostMedia, AppError> {
    let effective = selected.effective;
    let encoder_config = selected.config;
    let hw_encode = effective.hw_accelerated;
    let encoder = selected.encoder;
    let display_id = media_config.initial_display_id;
    let requested_cursor_mode = media_config.cursor_capture_mode;
    let pool_for_cap = pool.clone();
    let runner = HostMediaRunner::spawn_validated_with_capturer_builder(
        move || {
            let mut capturer = (capturer_factory)(display_id, pool_for_cap.clone())?;
            match capturer.set_cursor_capture_mode(requested_cursor_mode) {
                Ok(_) => Ok(capturer),
                Err(AppError::InvalidState(_)) if capturer.backend_label() == Some("PipeWire") => {
                    // 默认 Wayland 工厂可能已按 Excluded 完成 Portal 协商；先销毁旧会话再按新形态重建，避免二次授权串台。
                    drop(capturer);
                    CaptureFactory::create_with_cursor_mode(
                        Some(display_id),
                        pool_for_cap,
                        requested_cursor_mode,
                    )
                    .map(|(_, capturer)| capturer)
                }
                Err(err) => Err(err),
            }
        },
        encoder,
        media_config,
        Some(pool),
    )?;
    let capture_backend = runner
        .capture_backend_label()
        .unwrap_or_else(default_platform_capture_backend_label);
    Ok(StartedHostMedia {
        runner,
        effective,
        encoder_config,
        hw_encode,
        effective_hw_allowed,
        capture_backend,
    })
}

/// Stage 1：在阻塞线程内预构造无头被控端候选编码器，绝不接触旧运行器或打开 DXGI 输出复制。
/// 零拷贝候选仅在 Windows/macOS 参与预构造，其余平台直接进入标准编码选择以避免无用分支与死字段。
pub(crate) async fn prepare_host_media_encoder(
    deps: &SessionPumpDeps,
    request: nndesk_media::EncoderSelectionRequest,
    require_hardware_admission: bool,
) -> Result<PreparedHostEncoder, AppError> {
    let prefer_hw = request.prefer_hardware && nndesk_media::is_hardware_codec_allowed();
    #[cfg(any(windows, target_os = "macos"))]
    let prefer_vram = deps.prefer_vram_zero_copy
        && prefer_hw
        && deps.encoder_override.is_none()
        && request.resume_after.is_none();
    let encoder_override = deps.encoder_override.clone();
    #[cfg(any(windows, target_os = "macos"))]
    let h264_hint = request.h264_profile_hint;
    #[cfg(not(windows))]
    let _ = require_hardware_admission;

    tokio::task::spawn_blocking(move || -> Result<PreparedHostEncoder, AppError> {
        #[cfg(any(windows, target_os = "macos"))]
        let codec = request.codec;
        #[cfg(any(windows, target_os = "macos"))]
        let requested_cfg = request.config.clone();
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(zero_copy) = vram::prepare_zero_copy_host_encoder(
            prefer_vram,
            prefer_hw,
            codec,
            &requested_cfg,
            h264_hint,
        ) {
            return Ok(PreparedHostEncoder {
                kind: PreparedHostEncoderKind::ZeroCopy(zero_copy),
                codec,
                requested_cfg,
                effective_hw_allowed: prefer_hw,
                #[cfg(windows)]
                fallback_request: request,
                #[cfg(windows)]
                encoder_override,
                #[cfg(windows)]
                require_hardware_admission,
            });
        }

        let selected = nndesk_media::select_encoder(&request, encoder_override.as_ref(), None)?;
        Ok(PreparedHostEncoder {
            kind: PreparedHostEncoderKind::Standard(Box::new(selected)),
            #[cfg(any(windows, target_os = "macos"))]
            codec,
            #[cfg(any(windows, target_os = "macos"))]
            requested_cfg,
            effective_hw_allowed: prefer_hw,
            #[cfg(windows)]
            fallback_request: request,
            #[cfg(windows)]
            encoder_override,
            #[cfg(windows)]
            require_hardware_admission,
        })
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台预构造无头被控端编码器异常：{err}")))?
}

/// Stage 3：消费 Stage 1 预构造的候选编码器启动无头被控端媒体运行器。
/// 若 Windows VRAM 因 `is_dxgi_capture_unsupported_error` 失败，仅在非强制硬编准入时回退标准路径。
pub(crate) async fn spawn_prepared_host_media_runner(
    deps: &SessionPumpDeps,
    prepared: PreparedHostEncoder,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<StartedHostMedia, AppError> {
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let has_encoder_override = deps.encoder_override.is_some();
    let mut started = tokio::task::spawn_blocking(move || -> Result<StartedHostMedia, AppError> {
        let PreparedHostEncoder {
            kind,
            #[cfg(any(windows, target_os = "macos"))]
            codec,
            #[cfg(any(windows, target_os = "macos"))]
            requested_cfg,
            effective_hw_allowed,
            #[cfg(windows)]
            fallback_request,
            #[cfg(windows)]
            encoder_override,
            #[cfg(windows)]
            require_hardware_admission,
        } = prepared;
        match kind {
            #[cfg(any(windows, target_os = "macos"))]
            PreparedHostEncoderKind::ZeroCopy(zero_copy) => {
                match vram::spawn_prepared_zero_copy_host_runner(
                    zero_copy,
                    codec,
                    &requested_cfg,
                    effective_hw_allowed,
                    &media_config,
                    &pool,
                ) {
                    vram::ZeroCopySpawnOutcome::Started(started) => Ok(started),
                    #[cfg(windows)]
                    vram::ZeroCopySpawnOutcome::DxgiUnsupported(err)
                        if !require_hardware_admission =>
                    {
                        tracing::warn!(
                            "显存零拷贝因 DXGI 采集不支持失败，回退标准采集编码路径：{err}"
                        );
                        let selected = nndesk_media::select_encoder(
                            &fallback_request,
                            encoder_override.as_ref(),
                            None,
                        )?;
                        spawn_standard_runner(
                            selected,
                            media_config,
                            pool,
                            capturer_factory,
                            effective_hw_allowed,
                        )
                    }
                    #[cfg(windows)]
                    vram::ZeroCopySpawnOutcome::DxgiUnsupported(err) => Err(err),
                    vram::ZeroCopySpawnOutcome::Failed(err) => Err(err),
                }
            }
            PreparedHostEncoderKind::Standard(selected) => spawn_standard_runner(
                *selected,
                media_config,
                pool,
                capturer_factory,
                effective_hw_allowed,
            ),
        }
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动无头被控端媒体管线异常：{err}")))??;
    started.effective_hw_allowed = started.effective_hw_allowed
        && (has_encoder_override || nndesk_media::is_hardware_codec_allowed());
    Ok(started)
}

/// 在后台阻塞线程拉起无头被控端媒体运行器并返回权威生效格式与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<StartedHostMedia, AppError> {
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);
    let request = nndesk_media::EncoderSelectionRequest::new(
        codec,
        enc_cfg,
        deps.prefer_hardware_encoder,
        peer_capabilities.supported_codecs.clone(),
        h264_hint,
    );
    #[cfg(target_os = "macos")]
    let media_config = media_config
        .with_mac_capture_capabilities(&deps.orchestrator.host_capabilities(), peer_capabilities);
    start_host_media_runner_with_request(deps, request, media_config, pool).await
}

/// 按候选选择请求（含运行期 `resume_after` 恢复）依次执行 Stage 1 与 Stage 3 启动无头被控端媒体运行器。
pub(crate) async fn start_host_media_runner_with_request(
    deps: &SessionPumpDeps,
    request: nndesk_media::EncoderSelectionRequest,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
) -> Result<StartedHostMedia, AppError> {
    let prepared = prepare_host_media_encoder(deps, request, false).await?;
    spawn_prepared_host_media_runner(deps, prepared, media_config, pool).await
}

/// 无头被控端主屏编码帧桥接核心循环；通过接收闭包解耦具体通道类型，
/// 以便确定性验证 `recv_timeout` 等待期间取消后立即丢弃在途尾帧。
fn run_headless_primary_video_bridge_loop<R, F>(
    mut recv_next: R,
    video_cancel: CancellationToken,
    mut send_frame: F,
) where
    R: FnMut(
        Duration,
    ) -> Result<
        nndesk_application::ports::media::EncodedFrame,
        std::sync::mpsc::RecvTimeoutError,
    >,
    F: FnMut(nndesk_application::ports::media::EncodedFrame) -> Result<(), AppError>,
{
    while !video_cancel.is_cancelled() {
        match recv_next(Duration::from_millis(25)) {
            Ok(frame) => {
                // `recv_timeout` 阻塞等待期间可能已触发取消，送出前必须立即复查避免发出陈旧尾帧。
                if video_cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = send_frame(frame) {
                    debug!("无头被控端视频发送流结束：{err}");
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 为单个 `HostMediaRunner` 挂载零拷贝直连视频入队任务；光标由共享邮箱泵驱动。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    peer: Arc<IrohPeerTransport>,
    subordinate_runners: SubordinateDisplayMap,
    bridge_cancel: CancellationToken,
    runner_generation: u64,
) -> JoinHandle<()> {
    let encoded_rx = runner.encoded_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    tokio::task::spawn_blocking(move || {
        run_headless_primary_video_bridge_loop(
            |timeout| {
                encoded_rx.recv_timeout(timeout).map_err(|err| {
                    if err.is_timeout() {
                        std::sync::mpsc::RecvTimeoutError::Timeout
                    } else {
                        std::sync::mpsc::RecvTimeoutError::Disconnected
                    }
                })
            },
            video_cancel,
            |frame| {
                subordinate_runners.send_sequenced_video_frame_owned(
                    &peer,
                    frame.header,
                    frame.payload,
                    runner_generation,
                )
            },
        );
    })
}

#[cfg(test)]
#[path = "../tests/units/headless_video_bridge.rs"]
mod headless_video_bridge_tests;

/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
fn descriptors_to_display_infos(descriptors: &[DisplayDescriptor]) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 运行期采集分辨率漂移自愈同步上下文：按会话追踪已送达的拓扑代际、核对代际防过期覆盖并重试失败发送。
pub(super) struct TopologyDriftSync {
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub allow_live_enumerate: bool,
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(super) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(super) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(super) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(super) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(super) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 无头被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(super) struct AbrTaskArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: SubordinateDisplayMap,
    pub media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub runner_op_lock: Arc<tokio::sync::Mutex<()>>,
    pub drift_sync: TopologyDriftSync,
    pub cancel: CancellationToken,
}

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

/// 运行期按设备名透明恢复产生合法重编号后，在 ABR 发纠偏切屏前完成拓扑、注入器、编排器、光标路由与观看端协商对账的参数包。
pub(crate) struct RuntimeDisplayRecoveryReconcileArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
    pub(crate) sync_state: &'a mut SessionTopologySyncState,
    pub(crate) injector: &'a Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) allow_live_enumerate: bool,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) pending_recovery_negotiation: &'a mut Option<PendingRecoveryNegotiation>,
}

/// 校验显示拓扑中是否已包含与恢复事件设备名及新显示 ID 同时匹配的条目。
fn topology_matches_recovered_device(
    displays: &[DisplayDescriptor],
    recovered_display_id: u16,
    device_name: &str,
) -> bool {
    let expected = device_name.trim();
    if expected.is_empty() {
        return false;
    }
    displays
        .iter()
        .any(|d| d.id == recovered_display_id && d.name.trim().eq_ignore_ascii_case(expected))
}

/// 在短锁内按匹配代次清空待对账恢复事件，防止误删并发新到达的下一代恢复事件；
/// 返回 `true` 表示确实消费了 `expected_generation`。
fn clear_recovery_event_if_generation(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    expected_generation: u64,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().is_some_and(|runner| {
        runner.clear_runtime_display_recovery_if_generation(expected_generation)
    })
}

/// 在异步枚举、拓扑发送或副屏退订返回后复核运行器仍持有同一恢复代次与恢复目标 ID，
/// 避免迟到的旧协程误确认或误清后来推进的新恢复代次。
fn runner_matches_recovery_event(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    event: &nndesk_media::pipeline::RuntimeDisplayRecoveryEvent,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    let Some(runner) = guard.as_ref() else {
        return false;
    };
    let (live_event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
    runner.instance_id() == event.runner_instance_id
        && live_gen == event.recovery_generation
        && live_active_id == event.recovered_display_id
        && live_event
            .as_ref()
            .is_some_and(|e| e.recovery_generation == event.recovery_generation)
}

/// 在 `sync_runner_switch_state` 之前消费待对账的运行期按设备名恢复重编号事件，
/// 并在发送失败时于后续 ABR tick 自动重试 `NegotiateStream`。
///
/// 设计约束：
/// - 快速路径仅短锁 peek，无事件且无待重试协商时不争用 `runner_op_lock`；
/// - 持锁后以 `snapshot_runtime_display_recovery` 单锁一致读取 `(event, recovery_generation, active_display_id)`：
///   先判定实例一致性，再在 `live_active_display_id != event.recovered_display_id` 时用
///   `accepts_previous_display_id` 区分发布进行中（保留）与过期（清理），以兼容 `0 → 1 → 0` 回弹；
/// - 必须在 `confirm_runtime_display_recovery` 前刷新、校验并记录匹配设备身份的最新拓扑代际、
///   同步注入器并完成同槽位副屏退订；
/// - 任何 `.await` 返回后必须复核 `runner_matches_recovery_event`，并只在最后一次 `.await` 之后
///   以 `confirm_runtime_display_recovery` 与 `clear_recovery_event_if_generation` 无 await 原子收口，
///   才允许更新光标路由与发送 `NegotiateStream`；
/// - 不持有任何 `std::sync::MutexGuard` 跨越 `.await`。
pub(crate) async fn run_locked_runtime_display_recovery_reconcile(
    args: RuntimeDisplayRecoveryReconcileArgs<'_>,
    last_active_display: &mut Option<u16>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
) -> bool {
    let has_event = args
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(HostMediaRunner::peek_runtime_display_recovery)
        .is_some();
    if !has_event && args.pending_recovery_negotiation.is_none() {
        return false;
    }
    let _runner_guard = args.runner_op_lock.lock().await;
    let (event, runner_info) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_recovery_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                let runner_info = (
                    runner.instance_id(),
                    live_active_display_id,
                    runner.capture_backend_label().unwrap_or(""),
                    live_recovery_gen,
                );
                (event, Some(runner_info))
            }
            None => (None, None),
        }
    };
    let Some(event) = event else {
        if let Some(mut pending) = args.pending_recovery_negotiation.clone() {
            let Some((live_instance_id, live_active_display_id, _, live_gen)) = runner_info else {
                *args.pending_recovery_negotiation = None;
                return false;
            };
            if (live_instance_id, live_gen, live_active_display_id)
                != (
                    pending.runner_instance_id,
                    pending.recovery_generation,
                    pending.display_id,
                )
            {
                *args.pending_recovery_negotiation = None;
                return false;
            }
            match args.orchestrator.validated_runtime_recovery_negotiation(
                args.session_id,
                pending.display_id,
                &pending.device_name,
                pending.explicit_selection_revision,
                pending.validated_topology_gen,
            ) {
                nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
                    topology_generation,
                    negotiation,
                } => {
                    let msg = ControlMessage::NegotiateStream(negotiation);
                    match args
                        .webrtc_slot
                        .send_control_prefer_p2p(args.peer, &msg)
                        .await
                    {
                        Ok(()) => {
                            *args.pending_recovery_negotiation = None;
                        }
                        Err(err) => {
                            pending.validated_topology_gen = topology_generation;
                            *args.pending_recovery_negotiation = Some(pending.clone());
                            tracing::warn!(
                                session_id = %args.session_id,
                                runner_instance_id = pending.runner_instance_id,
                                display_id = pending.display_id,
                                device_name = %pending.device_name,
                                recovery_generation = pending.recovery_generation,
                                topology_generation,
                                error = %err,
                                "无头被控端重试发送运行期显示恢复协商失败，保留待重试状态"
                            );
                        }
                    }
                }
                nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
                    tracing::warn!(
                        session_id = %args.session_id,
                        runner_instance_id = pending.runner_instance_id,
                        display_id = pending.display_id,
                        device_name = %pending.device_name,
                        recovery_generation = pending.recovery_generation,
                        "无头被控端待重试恢复协商的目标显示 ID 当前绑定了其他设备身份，暂缓发送并保留待重试状态"
                    );
                }
                nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
                    *args.pending_recovery_negotiation = None;
                }
            }
        }
        return false;
    };
    let Some((runner_instance_id, live_active_display_id, backend_label, _live_recovery_gen)) =
        runner_info
    else {
        return false;
    };
    if runner_instance_id != event.runner_instance_id {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "无头被控端跳过过期的运行期显示恢复重编号事件（运行器实例已切换）"
        );
        return false;
    }
    if live_active_display_id != event.recovered_display_id {
        if event.accepts_previous_display_id(live_active_display_id) {
            debug!(
                session_id = %args.session_id,
                runner_instance_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?event.prior_display_ids,
                live_active_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "无头被控端运行期显示恢复事件发布进行中（活跃显示 ID 仍处于前驱集合），保留事件等待下一拍对账"
            );
            return false;
        }
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "无头被控端跳过过期的运行期显示恢复重编号事件"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        return false;
    };
    if baseline.has_pending_explicit_selection {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let exhausted_fallback_target = pending_display_switch.filter(|&id| {
        *display_switch_retries >= MAX_DISPLAY_SWITCH_RETRIES && id == baseline.active_display_id
    });
    if !event.accepts_previous_display_id(baseline.active_display_id)
        && exhausted_fallback_target.is_none()
    {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let mut expected_prior_ids = event.prior_display_ids.clone();
    if let Some(exhausted_id) = exhausted_fallback_target
        && !expected_prior_ids.contains(&exhausted_id)
    {
        expected_prior_ids.push(exhausted_id);
    }
    let expected_explicit_rev = baseline.explicit_selection_revision;
    if args.cancel.is_cancelled() {
        return false;
    }
    // 在 confirm_runtime_display_recovery 之前刷新、校验并记录匹配设备身份的拓扑代际，
    // 确保重新计算出的 NegotiateStream、注入器映射与原子提交引用同一拓扑快照。
    let has_enumerator =
        args.orchestrator.display_enumerator().is_some() || args.allow_live_enumerate;
    let validated_topology_gen: u64;
    if has_enumerator {
        let (base_gen, _) = args.orchestrator.displays_with_generation();
        let refreshed = if let Some(enumerate) = args.orchestrator.display_enumerator() {
            tokio::task::spawn_blocking(move || enumerate())
                .await
                .unwrap_or_default()
        } else {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        };
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
        if descriptors.is_empty()
            || !topology_matches_recovered_device(
                &descriptors,
                event.recovered_display_id,
                &event.device_name,
            )
        {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "无头被控端运行期显示恢复尚未获得匹配的刷新拓扑，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        } else if let Some(committed_gen) =
            args.sync_state
                .commit_probe(args.orchestrator, args.session_id, base_gen, descriptors)
        {
            validated_topology_gen = committed_gen;
        } else {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "无头被控端运行期显示恢复提交拓扑发生代次冲突且最新缓存仍不匹配，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        }
        if let Some(pending) = args
            .sync_state
            .pending_delivery(args.orchestrator, args.session_id)
        {
            let cur_gen = pending.generation;
            if cur_gen != validated_topology_gen {
                tracing::warn!(
                    session_id = %args.session_id,
                    pending_generation = cur_gen,
                    validated_topology_gen,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "无头被控端运行期显示恢复待投递拓扑代际与已校验代际不一致，保留事件等待下一拍重试"
                );
                return false;
            }
            let pending_displays = pending.displays;
            if pending.sync_injector {
                let mut applied_injector = false;
                {
                    let mut injector = args.injector.lock().unwrap_or_else(|p| p.into_inner());
                    if !args.cancel.is_cancelled()
                        && args
                            .orchestrator
                            .session_has_topology(args.session_id, cur_gen)
                    {
                        let infos = descriptors_to_display_infos(&pending_displays);
                        if pending.reset_injector_topology {
                            injector.reset_display_topology(infos);
                        } else {
                            injector.update_displays(infos);
                        }
                        applied_injector = true;
                    }
                }
                if !applied_injector {
                    tracing::warn!(
                        session_id = %args.session_id,
                        generation = cur_gen,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        "无头被控端运行期显示恢复同步输入注入器拓扑未完成，保留事件等待下一拍重试"
                    );
                    return false;
                }
                if !args.cancel.is_cancelled()
                    && args
                        .orchestrator
                        .session_has_topology(args.session_id, cur_gen)
                {
                    args.sync_state.mark_injector_synced(cur_gen);
                }
            }
            if !args.cancel.is_cancelled()
                && args
                    .orchestrator
                    .session_has_topology(args.session_id, cur_gen)
            {
                let topo_msg = ControlMessage::DisplayTopology(pending_displays);
                match args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &topo_msg)
                    .await
                {
                    Ok(()) => args.sync_state.mark_delivered(cur_gen),
                    Err(err) => tracing::warn!(
                        session_id = %args.session_id,
                        generation = cur_gen,
                        error = %err,
                        "无头被控端发送运行期显示恢复刷新拓扑失败，交由后续 ABR tick 重试"
                    ),
                }
            }
        }
    } else {
        let (cached_gen, cached_displays) = args.orchestrator.displays_with_generation();
        if !topology_matches_recovered_device(
            &cached_displays,
            event.recovered_display_id,
            &event.device_name,
        ) {
            tracing::warn!(
                session_id = %args.session_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "无头被控端无枚举器模式下缓存拓扑缺少与恢复事件匹配的 (id, device_name)，保留事件等待拓扑更新"
            );
            return false;
        }
        validated_topology_gen = cached_gen;
    }
    // 副屏退订包含异步关闭窗口，必须在最终原子确认前完成，避免确认后拓扑/显式切屏变化导致状态污染。
    if args
        .streams
        .contains_subordinate(event.recovered_display_id)
    {
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let Some(pre_teardown_baseline) =
            args.orchestrator.runtime_recovery_baseline(args.session_id)
        else {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            return false;
        };
        if pre_teardown_baseline.has_pending_explicit_selection
            || pre_teardown_baseline.explicit_selection_revision != expected_explicit_rev
            || !expected_prior_ids.contains(&pre_teardown_baseline.active_display_id)
        {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                explicit_selection_revision = pre_teardown_baseline.explicit_selection_revision,
                expected_explicit_rev,
                has_pending_explicit_selection = pre_teardown_baseline.has_pending_explicit_selection,
                "无头被控端运行期显示恢复在退订副屏前已被更新显式切屏取代，跳过退订"
            );
            return false;
        }
        if !args
            .orchestrator
            .session_has_topology(args.session_id, validated_topology_gen)
        {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "无头被控端运行期显示恢复在退订副屏前拓扑已变更，保留事件等待下一拍重试"
            );
            return false;
        }
        args.streams
            .unsubscribe_display(event.recovered_display_id)
            .await;
    }
    if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
        return false;
    }
    let _current_neg = match args.orchestrator.confirm_runtime_display_recovery(
        args.session_id,
        &expected_prior_ids,
        expected_explicit_rev,
        event.recovered_display_id,
        &event.device_name,
        validated_topology_gen,
    ) {
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Confirmed(neg) => neg,
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Superseded => {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                expected_explicit_rev,
                "无头被控端运行期显示恢复在提交前已被更新显式切屏取代，保留当前目标"
            );
            return false;
        }
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::StaleTopology => {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "无头被控端运行期显示恢复提交前拓扑代际或设备身份已变更，保留事件等待下一拍重试"
            );
            return false;
        }
    };
    *last_active_display = Some(event.recovered_display_id);
    if pending_display_switch
        .is_some_and(|id| id == event.recovered_display_id || expected_prior_ids.contains(&id))
    {
        *pending_display_switch = None;
        // 仅在未耗尽且非延后耗尽兜底时复位重试计数，严格保持“同运行器实例耗尽锁存”不变量。
        if exhausted_fallback_target.is_none()
            && *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
        {
            *display_switch_retries = 0;
        }
    }
    if !clear_recovery_event_if_generation(args.media_runner, event.recovery_generation) {
        return false;
    }
    let cursor_reconciled = args
        .streams
        .reconcile_primary_display_after_runtime_recovery(
            event.recovered_display_id,
            event.runner_instance_id,
            backend_label,
        );
    match args.orchestrator.validated_runtime_recovery_negotiation(
        args.session_id,
        event.recovered_display_id,
        &event.device_name,
        expected_explicit_rev,
        validated_topology_gen,
    ) {
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
            topology_generation,
            negotiation,
        } => {
            let msg = ControlMessage::NegotiateStream(negotiation);
            match args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await
            {
                Ok(()) => {
                    *args.pending_recovery_negotiation = None;
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        "无头被控端运行期按设备名透明恢复产生合法重编号，已对账拓扑、编排器、光标路由与观看端协商，避免误切回旧数字 ID"
                    );
                }
                Err(err) => {
                    *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                        runner_instance_id: event.runner_instance_id,
                        recovery_generation: event.recovery_generation,
                        display_id: event.recovered_display_id,
                        device_name: event.device_name.clone(),
                        validated_topology_gen: topology_generation,
                        explicit_selection_revision: expected_explicit_rev,
                    });
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        error = %err,
                        "无头被控端运行期显示恢复发送 NegotiateStream 失败，已登记待重试协商"
                    );
                }
            }
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
            *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                runner_instance_id: event.runner_instance_id,
                recovery_generation: event.recovery_generation,
                display_id: event.recovered_display_id,
                device_name: event.device_name.clone(),
                validated_topology_gen,
                explicit_selection_revision: expected_explicit_rev,
            });
            tracing::warn!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                cursor_reconciled,
                "无头被控端运行期显示恢复发布协商前拓扑身份不再匹配，暂缓发送并保留待重试状态"
            );
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
            *args.pending_recovery_negotiation = None;
        }
    }
    true
}

/// ABR `switch_to_confirm` 锁定执行依赖包，供主循环与回归测试复用同一套生产锁序。
pub(crate) struct AbrSwitchConfirmArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
}

/// 在持有 `runner_op_lock` 下复核目标有效性及运行期显示恢复代次围栏后执行 ABR 确认切屏。
///
/// 约束：
/// - 获取锁后若编排器目标已变更为其他屏、存在待消费恢复事件或 `runtime_recovery_generation`
///   已偏离 `observed_recovery_generation`，立即清理匹配的待办并跳过物理切屏；
/// - 调用 `confirm_primary_display_switch_with_recovery_fence` 将围栏下传到媒体线程入口，
///   阻断锁释放后、命令消费前并发发生的重编号恢复误切回旧数字 ID。
pub(crate) async fn run_locked_abr_display_switch_confirm(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    observed_recovery_generation: u64,
) {
    let _runner_guard = args.runner_op_lock.lock().await;
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "无头被控端 ABR 切屏获得 runner_op_lock 前会话已结束，跳过物理切屏"
        );
        return;
    };
    if baseline.active_display_id != target_display {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            "无头被控端 ABR 切屏获得 runner_op_lock 前已被取代，跳过物理切屏"
        );
        return;
    }
    if baseline.has_pending_explicit_selection {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            explicit_selection_revision = baseline.explicit_selection_revision,
            "无头被控端 ABR 切屏检测到排队中的显式切屏请求，让出物理运行器且不触碰 pending 围栏"
        );
        return;
    }
    let (current_runner_display, live_recovery_gen, has_pending_recovery) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                (
                    Some(live_active_display_id),
                    Some(live_gen),
                    event.is_some(),
                )
            }
            None => (None, None, false),
        }
    };
    if has_pending_recovery || live_recovery_gen != Some(observed_recovery_generation) {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_recovery_generation,
            live_recovery_gen = ?live_recovery_gen,
            has_pending_recovery,
            "无头被控端 ABR 切屏检测到运行期显示恢复事件或代次推进，跳过过期自动纠偏切屏"
        );
        return;
    }
    if current_runner_display == Some(target_display)
        && !args
            .streams
            .primary_cursor_route_needs_recovery(target_display)
    {
        settle_display_switch(
            DisplaySwitchAction::Confirmed,
            pending_display_switch,
            display_switch_retries,
        );
        if let Some(latest_neg) = args
            .orchestrator
            .confirm_abr_display_if_no_pending_explicit(
                args.session_id,
                target_display,
                target_display,
            )
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        return;
    }
    *display_switch_retries = display_switch_retries.saturating_add(1);
    match args
        .streams
        .confirm_primary_display_switch_with_recovery_fence(
            target_display,
            "",
            Some(observed_recovery_generation),
        )
        .await
    {
        Ok(actual_display_id) => {
            settle_display_switch(
                DisplaySwitchAction::Confirmed,
                pending_display_switch,
                display_switch_retries,
            );
            if let Some(latest_neg) = args
                .orchestrator
                .confirm_abr_display_if_no_pending_explicit(
                    args.session_id,
                    target_display,
                    actual_display_id,
                )
            {
                let msg = ControlMessage::NegotiateStream(latest_neg);
                let _ = args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &msg)
                    .await;
            }
        }
        Err(err) => tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            attempt = *display_switch_retries,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端确认切屏失败，保留待确认状态：{err}"
        ),
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、运行期恢复代次、无待消费恢复事件、
/// 实时采集显示 ID 与显式切屏围栏后，才发布 ABR `Confirmed` 终态结算。
///
/// 约束：获取锁后若运行器已替换、恢复事件待消费、恢复代次已推进、实时显示 ID 已偏离或编排器已出现
/// 显式切屏排队/目标切换，立即放弃结算且不触碰编排器、恢复事件或向观看端发送过期 `NegotiateStream`。
pub(crate) async fn run_locked_abr_display_switch_confirmed(
    args: AbrSwitchConfirmArgs<'_>,
    confirmed_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> bool {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "无头被控端 ABR Confirmed 终态结算获得 runner_op_lock 后运行器已缺失，跳过发布"
        );
        return false;
    };
    if live_instance_id != observed_runner_instance_id
        || has_pending_recovery
        || live_gen != observed_recovery_generation
        || live_active_id != confirmed_display
    {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Confirmed 终态结算检测到运行器实例、恢复代次或实时显示 ID 变化，跳过发布"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            "无头被控端 ABR Confirmed 终态结算获得 runner_op_lock 前会话已结束，跳过发布"
        );
        return false;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != confirmed_display {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端 ABR Confirmed 终态结算受显式切屏围栏或目标变更阻断，跳过发布"
        );
        return false;
    }
    if let Some(latest_neg) = args
        .orchestrator
        .confirm_abr_display_if_no_pending_explicit(
            args.session_id,
            confirmed_display,
            confirmed_display,
        )
    {
        let msg = ControlMessage::NegotiateStream(latest_neg);
        let _ = args
            .webrtc_slot
            .send_control_prefer_p2p(args.peer, &msg)
            .await;
        true
    } else {
        false
    }
}

/// ABR `Exhausted` 终态回退结算结果：区分已完成回退、因同运行器并发恢复需延后继续、
/// 以及因运行器替换/显式切屏/会话结束已无需继续。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AbrExhaustedSettlement {
    Settled,
    DeferredForRecovery,
    SupersededOrReplaced,
}

/// 当 `Exhausted` 终态回退因同运行器并发恢复被延后时，重新保留待收敛目标而不补充重试预算，
/// 让下一拍在恢复对账或再次 `Exhausted` 时完成逻辑收敛。
pub(crate) fn apply_abr_exhausted_settlement(
    settlement: AbrExhaustedSettlement,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
) {
    if settlement == AbrExhaustedSettlement::DeferredForRecovery && pending_display_switch.is_none()
    {
        *pending_display_switch = Some(target_display);
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、显式切屏围栏、运行期恢复代次与无待消费恢复事件后，
/// 才执行 ABR `Exhausted` 逻辑回退，避免覆盖并发推进的恢复事件。
///
/// 约束：获取锁后先核验运行器实例 ID，再先于恢复代次检查编排器基线（显式切屏排队或目标变更立即返回
/// `SupersededOrReplaced`，绝不重新武装过期回退），仅在同实例且目标仍有效而恢复推进中时返回
/// `DeferredForRecovery` 并保留恢复事件 intact。
pub(crate) async fn run_locked_abr_display_switch_exhausted(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> AbrExhaustedSettlement {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "无头被控端 ABR Exhausted 终态回退获得 runner_op_lock 后运行器已缺失，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if live_instance_id != observed_runner_instance_id {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Exhausted 终态回退检测到运行器实例已替换，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "无头被控端 ABR Exhausted 终态回退获得 runner_op_lock 前会话已结束，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != target_display {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端 ABR Exhausted 终态回退受显式切屏围栏或目标变更阻断，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    if has_pending_recovery || live_gen != observed_recovery_generation {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Exhausted 终态回退检测到同运行器并发恢复，延后至下一拍对账收敛"
        );
        return AbrExhaustedSettlement::DeferredForRecovery;
    }
    if let Some(restored_neg) = args
        .orchestrator
        .reconcile_abr_display_if_no_pending_explicit(
            args.session_id,
            target_display,
            live_active_id,
        )
    {
        if args
            .orchestrator
            .runtime_recovery_baseline(args.session_id)
            .is_some_and(|b| {
                !b.has_pending_explicit_selection && b.active_display_id == restored_neg.display_id
            })
            && let Some(latest_neg) = args
                .orchestrator
                .session_negotiated_if_active_display(args.session_id, restored_neg.display_id)
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端切屏重试耗尽仍未确认，已回退逻辑目标至实际主屏并停止重发"
        );
        AbrExhaustedSettlement::Settled
    } else {
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端切屏重试耗尽仍未确认，跳过回退（可能已被更新切屏取代）"
        );
        if target_display == live_active_id {
            AbrExhaustedSettlement::Settled
        } else {
            AbrExhaustedSettlement::SupersededOrReplaced
        }
    }
}

/// 复用 250ms ABR 循环重试拓扑探测，保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复。
///
/// 设计约束：启动、切屏及每次码率决策落地后，均通过 `rebalance_with_peer` 将编码端
/// 本轮权威分配快照同步到传输层，不再另用旧主屏约定独立调整发送槽位。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(super) fn spawn_abr_task(args: AbrTaskArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrTaskArgs {
            peer,
            webrtc_slot,
            streams,
            media_runner,
            abr,
            relay_cap_policy_provider,
            active_enc_cfg,
            runner_op_lock,
            drift_sync,
            cancel,
        } = args;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut last_abr_log_key: Option<(
            RelayCapPolicy,
            TransportPathKind,
            AbrAdjustmentReason,
            CongestionLevel,
        )> = None;
        let mut last_abr_log_at: Option<Instant> = None;
        let mut sync_state = SessionTopologySyncState::for_startup();
        let mut last_active_display = drift_sync
            .orchestrator
            .active_display_id(drift_sync.session_id);
        streams.bind_peer(&peer);
        let initial_primary_id = effective_primary_display_id(&media_runner, || {
            drift_sync
                .orchestrator
                .active_display_id(drift_sync.session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        let mut pending_recovery_negotiation: Option<PendingRecoveryNegotiation> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 先对账按设备名透明恢复产生的合法重编号事件，避免后续 ABR 同步环误将其当作漂移切回旧数字 ID。
                    let _ = run_locked_runtime_display_recovery_reconcile(
                        RuntimeDisplayRecoveryReconcileArgs {
                            runner_op_lock: &runner_op_lock,
                            orchestrator: &drift_sync.orchestrator,
                            session_id: drift_sync.session_id,
                            media_runner: &media_runner,
                            streams: &streams,
                            webrtc_slot: &webrtc_slot,
                            peer: &peer,
                            sync_state: &mut sync_state,
                            injector: &drift_sync.injector,
                            allow_live_enumerate: drift_sync.allow_live_enumerate,
                            cancel: &cancel,
                            pending_recovery_negotiation: &mut pending_recovery_negotiation,
                        },
                        &mut last_active_display,
                        &mut pending_display_switch,
                        &mut display_switch_retries,
                    )
                    .await;
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = drift_sync
                        .orchestrator
                        .active_display_id(drift_sync.session_id);
                    if current_active != last_active_display {
                        last_active_display = current_active;
                        if pending_display_switch != current_active {
                            pending_display_switch = current_active;
                        }
                    }
                    let mut switch_to_confirm = None;
                    let mut confirmed_display_to_publish = None;
                    let mut rollback_target = None;
                    let mut observed_recovery_generation = 0u64;
                    let (is_deferred_recovery, captured_dims, effective_primary_id) = {
                        let runner_guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
                        let (current_runner, has_pending_runtime_recovery) =
                            runner_guard.as_ref().map_or((None, false), |runner| {
                                let (event, recovery_gen, live_active_display_id) =
                                    runner.snapshot_runtime_display_recovery();
                                observed_recovery_generation = recovery_gen;
                                (
                                    Some((runner.instance_id(), live_active_display_id)),
                                    event.is_some(),
                                )
                            });
                        if !has_pending_runtime_recovery {
                            sync_runner_switch_state(
                                &mut last_runner_instance_id,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                                current_runner,
                                current_active,
                            );
                            let cursor_route_diverged = current_active.is_some_and(|target| {
                                streams.primary_cursor_route_needs_recovery(target)
                            });
                            if cursor_route_diverged
                                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                && pending_display_switch.is_none()
                                && let Some(target) = current_active
                            {
                                pending_display_switch = Some(target);
                            }
                            if let Some(target_display) = pending_display_switch
                                && let (Some((runner_instance_id, live_active_display_id)), Some(runner)) =
                                    (current_runner, runner_guard.as_ref())
                            {
                                let action = if cursor_route_diverged
                                    && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                {
                                    // 真实采集已到目标但光标仍绑定旧屏时必须重新确认并建立新待办，
                                    // 不能按 display_switch_action 的 Confirmed 分支只请求 IDR 后清待办。
                                    DisplaySwitchAction::Send
                                } else {
                                    display_switch_action(
                                        live_active_display_id,
                                        target_display,
                                        display_switch_retries,
                                    )
                                };
                                match action {
                                    DisplaySwitchAction::Confirmed => {
                                        runner.request_idr();
                                        confirmed_display_to_publish =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Exhausted => {
                                        rollback_target =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Send => {
                                        switch_to_confirm = Some(target_display);
                                    }
                                }
                                settle_display_switch(
                                    action,
                                    &mut pending_display_switch,
                                    &mut display_switch_retries,
                                );
                            }
                        }
                        if request_primary_idr_next_tick {
                            if let Some(runner) = runner_guard.as_ref() {
                                runner.request_idr();
                            }
                            request_primary_idr_next_tick = false;
                        }
                        let effective_primary_id = current_runner.map_or_else(
                            || current_active.unwrap_or(0),
                            |(_, live_active_display_id)| live_active_display_id,
                        );
                        let (is_deferred_recovery, captured_dims) = runner_guard
                            .as_ref()
                            .map_or((false, None), |runner| {
                                (
                                    runner.is_in_deferred_recovery(),
                                    runner.captured_display_dimensions(),
                                )
                            });
                        (is_deferred_recovery, captured_dims, effective_primary_id)
                    };
                    if let Some((confirmed_display, observed_runner_instance_id)) =
                        confirmed_display_to_publish
                    {
                        let _ = run_locked_abr_display_switch_confirmed(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
                            },
                            confirmed_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    if let Some((target_display, observed_runner_instance_id)) = rollback_target {
                        let settlement = run_locked_abr_display_switch_exhausted(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
                            },
                            target_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                        apply_abr_exhausted_settlement(
                            settlement,
                            target_display,
                            &mut pending_display_switch,
                        );
                    }
                    if let Some(target_display) = switch_to_confirm {
                        run_locked_abr_display_switch_confirm(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &drift_sync.orchestrator,
                                session_id: drift_sync.session_id,
                                media_runner: &media_runner,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer,
                            },
                            target_display,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    let resync_requested = drift_sync
                        .injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) =
                        drift_sync.orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if drift_sync.allow_live_enumerate
                        && sync_state.should_probe_drift(
                            now,
                            Duration::from_secs(1),
                            resync_requested,
                            drifted.is_some(),
                        )
                    {
                        sync_state.mark_probed(now);
                        let refreshed = tokio::task::spawn_blocking(|| {
                            CaptureFactory::enumerate_displays().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &drift_sync.orchestrator,
                                drift_sync.session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some(pending) =
                        sync_state.pending_delivery(&drift_sync.orchestrator, drift_sync.session_id)
                    {
                        let cur_gen = pending.generation;
                        let descriptors = pending.displays;
                        if pending.sync_injector {
                            let mut applied_injector = false;
                            {
                                let mut injector = drift_sync.injector.lock().unwrap_or_else(|p| p.into_inner());
                                if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) {
                                    let infos = descriptors_to_display_infos(&descriptors);
                                    if pending.reset_injector_topology {
                                        injector.reset_display_topology(infos);
                                    } else {
                                        injector.update_displays(infos);
                                    }
                                    applied_injector = true;
                                }
                            }
                            if applied_injector
                                && !cancel.is_cancelled()
                                && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen)
                            {
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel.is_cancelled() && drift_sync.orchestrator.session_has_topology(drift_sync.session_id, cur_gen) && webrtc_slot
                            .send_control_prefer_p2p(
                                &peer,
                                &ControlMessage::DisplayTopology(descriptors),
                            )
                            .await
                            .is_ok()
                        {
                            sync_state.mark_delivered(cur_gen);
                        }
                    }
                    if is_deferred_recovery {
                        // 锁屏/息屏延迟恢复期没有真实采集帧，暂停 ABR 采样避免把过渡态零吞吐误判为拥塞降码率。
                        streams.rebalance_with_peer(effective_primary_id, &peer);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer, is_keepalive);
                    let relay_cap_policy = relay_cap_policy_provider();
                    let (decision, effective_cap_kbps, smoothed_jitter_ms) = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.set_relay_cap_policy(relay_cap_policy);
                        peer.set_video_relay_cap_policy(relay_cap_policy);
                        let decision = guard.observe_with_activity(&sample, activity);
                        let effective_rtt_u32 = activity
                            .rtt_ms_f32
                            .map(|ms| {
                                if ms <= 0.0 {
                                    0
                                } else {
                                    ms.ceil().max(1.0) as u32
                                }
                            })
                            .unwrap_or(sample.stats.rtt_ms);
                        let cap_kbps = guard
                            .effective_bitrate_cap_for(sample.stats.path_kind, effective_rtt_u32);
                        (decision, cap_kbps, guard.smoothed_jitter_ms())
                    };
                    let log_key = (
                        relay_cap_policy,
                        sample.stats.path_kind,
                        decision.reason,
                        decision.congestion_level,
                    );
                    let is_relay_like = matches!(
                        sample.stats.path_kind,
                        TransportPathKind::Relay | TransportPathKind::Connecting
                    );
                    let should_log = last_abr_log_key != Some(log_key)
                        || (is_relay_like
                            && last_abr_log_at
                                .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(2)));
                    if should_log {
                        last_abr_log_key = Some(log_key);
                        last_abr_log_at = Some(Instant::now());
                        debug!(
                            session_id = %drift_sync.session_id,
                            path = ?sample.stats.path_kind,
                            relay_cap_policy = ?relay_cap_policy,
                            effective_cap_kbps,
                            target_kbps = decision.recommended_bitrate_kbps,
                            fps = decision.recommended_fps,
                            reason = ?decision.reason,
                            congestion = ?decision.congestion_level,
                            smoothed_jitter_ms,
                            dropped_frames = sample.dropped_video_frames,
                            stream_resets = activity.delta_stream_resets,
                            "ABR 调度遥测"
                        );
                    }
                    {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        // 低码率下限由 250 降至 64 kbps，小幅上调持续累积直到跨过阈值；降码率永远立即生效。
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(64, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps
                            || diff >= min_diff
                            || cfg.target_fps != decision.recommended_fps
                        {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                        }
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance_with_peer(effective_primary_id, &peer);
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        request_primary_idr_next_tick = true;
                    }
                }
            }
        }
    })
}

/// 可丢弃音频帧队列上限（8 × 10ms = 80ms，满时丢弃最旧帧保留最新音频）。
const MAX_QUEUED_HEADLESS_AUDIO_FRAMES: usize = 8;
/// 连续发送失败退避阈值与退避时长（仅短暂退避，绝不永久退出音频发送泵）。
const HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD: u32 = 10;
const HEADLESS_SEND_ERROR_BACKOFF: Duration = Duration::from_millis(100);

struct HeadlessAudioFrameQueueState {
    frames: std::collections::VecDeque<AudioFrame>,
    closed: bool,
}

/// 无头被控端音频采集线程与异步发送任务共享的有界帧队列（无额外 crate 依赖，队列满时丢弃最旧帧并显式计数）。
struct HeadlessAudioFrameQueue {
    state: Mutex<HeadlessAudioFrameQueueState>,
    notify: Notify,
    capacity: usize,
    dropped_frames: std::sync::atomic::AtomicU64,
    send_errors: std::sync::atomic::AtomicU64,
}

impl HeadlessAudioFrameQueue {
    /// 创建指定容量的可丢弃音频帧队列。
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(HeadlessAudioFrameQueueState {
                frames: std::collections::VecDeque::with_capacity(capacity + 1),
                closed: false,
            }),
            notify: Notify::new(),
            capacity: capacity.max(1),
            dropped_frames: std::sync::atomic::AtomicU64::new(0),
            send_errors: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 非阻塞推入一帧：队列已满时丢弃最旧陈旧帧并累计丢弃计数，然后唤醒异步发送任务。
    fn push_drop_oldest(&self, frame: AudioFrame) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return;
        }
        if state.frames.len() >= self.capacity {
            state.frames.pop_front();
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        state.frames.push_back(frame);
        drop(state);
        self.notify.notify_one();
    }

    /// 标记采集线程退出并唤醒异步发送任务，避免采集失败后发送任务永久空等。
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_one();
    }

    /// 在同一把锁下读取队首帧和 closed；返回 `(frame, closed)`，最终帧不可能在闭队列检查中丢失。
    fn pop_frame_or_closed(&self) -> (Option<AudioFrame>, bool) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let frame = state.frames.pop_front();
        let closed = state.closed;
        (frame, closed)
    }

    /// 记录一次瞬时/畸形音频数据报发送错误。
    fn record_send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// 返回累计因队列满丢弃的帧数。
    fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 返回累计发送错误次数。
    fn send_errors(&self) -> u64 {
        self.send_errors.load(Ordering::Relaxed)
    }
}

/// 先订阅广播再取设备快照，使快照之后的改动在本轮采集器的整个生命周期内都可观察。
fn observe_output_device<'a>(
    selected: &Mutex<Option<String>>,
    changes: &'a Notify,
) -> (Option<String>, tokio::sync::futures::Notified<'a>) {
    let changed = changes.notified();
    let device = selected.lock().unwrap_or_else(|p| p.into_inner()).clone();
    (device, changed)
}

/// 每轮采集共用同一设备变更订阅，以覆盖配置采集器及异步发送数据报期间的热切换。
pub(super) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过无头宿主音频发送泵");
            return;
        }
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let (target_dev, changed) =
                observe_output_device(&selected_output_device, &audio_notify);
            tokio::pin!(changed);
            if target_dev.is_some() {
                let _ = capturer.select_device(target_dev.as_deref());
            }
            let audio_stop = session_cancel.child_token();
            let queue = Arc::new(HeadlessAudioFrameQueue::new(
                MAX_QUEUED_HEADLESS_AUDIO_FRAMES,
            ));
            let queue_cap = Arc::clone(&queue);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => queue_cap.push_drop_oldest(frame),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                queue_cap.close();
            });

            let mut consecutive_send_errors: u32 = 0;
            loop {
                if session_cancel.is_cancelled()
                    || audio_stop.is_cancelled()
                    || !audio_enabled.load(Ordering::SeqCst)
                {
                    break;
                }
                let frame = loop {
                    // 先注册唤醒，再做取消/换代优先检查和原子 pop，避免背压下饿死控制面。
                    let notified = queue.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    tokio::select! {
                        biased;
                        _ = session_cancel.cancelled() => break None,
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = tokio::task::yield_now() => {}
                    }
                    if !audio_enabled.load(Ordering::SeqCst) {
                        break None;
                    }
                    let (frame, closed) = queue.pop_frame_or_closed();
                    if let Some(frame) = frame {
                        break Some(frame);
                    }
                    if closed {
                        break None;
                    }
                    tokio::select! {
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = &mut notified => {}
                    }
                };
                let Some(frame) = frame else {
                    break;
                };
                let pkt = DatagramPacket::OpusAudio {
                    seq: frame.seq,
                    timestamp_us: frame.timestamp_us,
                    channels: frame.channels,
                    frame_ms: frame.frame_ms,
                    payload: frame.payload,
                };
                if webrtc_slot
                    .send_datagram_prefer_p2p(&peer_audio, &pkt)
                    .await
                    .is_err()
                {
                    // 单条瞬时/畸形音频数据报错误不得永久杀死发送泵：计数跳过并在连续失败时限次退避。
                    queue.record_send_error();
                    consecutive_send_errors = consecutive_send_errors.saturating_add(1);
                    if consecutive_send_errors >= HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD {
                        consecutive_send_errors = 0;
                        tokio::select! {
                            _ = session_cancel.cancelled() => break,
                            _ = tokio::time::sleep(HEADLESS_SEND_ERROR_BACKOFF) => {}
                        }
                    }
                } else {
                    consecutive_send_errors = 0;
                }
            }
            audio_stop.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            let dropped = queue.dropped_frames();
            let errors = queue.send_errors();
            if dropped > 0 || errors > 0 {
                debug!(
                    dropped_audio_frames = dropped,
                    audio_send_errors = errors,
                    "无头被控端音频发送泵统计（队列满丢弃旧帧 / 瞬时发送错误计数）"
                );
            }
        }
    })
}

#[cfg(test)]
#[path = "../tests/suites/audio_device_change.rs"]
mod audio_device_change;
#[cfg(test)]
#[path = "../tests/suites/audio_frame_queue.rs"]
mod audio_frame_queue;
