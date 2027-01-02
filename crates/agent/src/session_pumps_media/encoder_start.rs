//! 无头被控端媒体运行器启动与 Stage 1/3 编码器预构造（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_core::{
    AppError, CodecCapabilities, StreamNegotiation, ports::media::EncoderConfig,
    resolve_h264_profile_hint,
};
use nndesk_media::{
    CaptureFactory, EffectiveVideoFormat, FrameBufferPool, HostMediaConfig, HostMediaRunner,
};
use nndesk_net::{AbrConfig, AbrController, IrohPeerTransport};
use nndesk_proto::{StreamProfile, TransportPathKind, VideoCodecKind};

#[cfg(any(windows, target_os = "macos"))]
use super::vram;
use crate::{
    host_net_diag::default_platform_capture_backend_label, session_pumps::SessionPumpDeps,
};

/// 构造绑定到指定显示槽位的 Wave B 静止无损补帧链路健康探测钩子。
pub fn build_still_refinement_link_probe(
    peer: Arc<IrohPeerTransport>,
    display_id: u16,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
) -> nndesk_media::StillRefinementLinkProbe {
    let bp = peer.video_send_backpressure_token(display_id);
    let weak_peer = Arc::downgrade(&peer);
    nndesk_media::StillRefinementLinkProbe::new(move || {
        use nndesk_core::ports::transport::PeerTransport;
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
    capturer_factory: crate::session_pumps::CapturerFactoryFn,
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
