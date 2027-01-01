//! 被控端屏幕采集与硬/软编码运行器两阶段准备与拉起辅助函数（`host_service` 子模块）。
//!
//! 设计原因：热重建前必须先完成 Stage 1 编码器构造（`PreparedHostEncoder`），确认候选编码器
//! 可用后再暂停旧运行器采集租约并进入 Stage 3 打开新采集句柄，杜绝编码器构造失败时白白中断旧画面。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{
    AppError, CodecCapabilities,
    ports::media::{EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CaptureFactory, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostMediaConfig, HostMediaRunner, SelectedEncoder,
};
#[cfg(any(windows, target_os = "macos"))]
use tracing::info;
#[cfg(windows)]
use tracing::warn;

use super::HostRuntimeDeps;
use crate::host_net_diag::{capture_backend_short_label, default_platform_capture_backend_label};

/// 构造绑定到指定显示槽位的 Wave B 静止无损补帧链路健康探测钩子。
pub(crate) fn build_still_refinement_link_probe(
    peer: Arc<nndesk_transport::IrohPeerTransport>,
    display_id: u16,
    active_enc_cfg: Arc<std::sync::Mutex<EncoderConfig>>,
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
                nndesk_domain::TransportPathKind::DirectLan
                    | nndesk_domain::TransportPathKind::DirectWan
            ),
            rtt_ms: stats.rtt_ms,
            packet_loss_pct: stats.packet_loss_pct,
            backpressured: bp.is_backpressured(),
            target_bitrate_kbps,
        }
    })
}

/// 被控端媒体运行器启动结果：同时携带权威生效编码格式、归一化配置、启动边界最终硬编准入值与采集后端标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub paired_injector: Option<Box<dyn InputInjector>>,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
    pub hw_encode: bool,
    /// 启动边界最终采样并采用的硬编准入值；用于结构化裁决重测恢复资格，杜绝依赖文案判定。
    pub effective_hw_allowed: bool,
    pub capture_backend: &'static str,
}

/// Stage 1 预构造的候选编码器：在暂停旧运行器采集租约或打开 DXGI 输出复制之前完成初始化。
pub(crate) struct PreparedHostEncoder {
    kind: PreparedHostEncoderKind,
    #[cfg(any(windows, target_os = "macos"))]
    codec: VideoCodecKind,
    #[cfg(any(windows, target_os = "macos"))]
    requested_cfg: EncoderConfig,
    effective_hw_allowed: bool,
    has_encoder_override: bool,
    #[cfg(windows)]
    fallback_request: EncoderSelectionRequest,
    #[cfg(windows)]
    encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
    #[cfg(windows)]
    require_hardware_admission: bool,
}

enum PreparedHostEncoderKind {
    #[cfg(windows)]
    NativeNvenc(Box<nndesk_media::NvencNativeEncoder>),
    #[cfg(windows)]
    MfVram(Box<nndesk_media::MfHardwareEncoder>),
    #[cfg(target_os = "macos")]
    MacZeroCopy {
        h264_profile_hint: nndesk_application::ports::media::H264ProfileHint,
    },
    Standard(Box<SelectedEncoder>),
}

/// 由零拷贝硬件编码器实际 `negotiated_config()` 推导生效格式（缺省时回退请求配置），并保留硬件加速标识。
#[cfg(any(windows, target_os = "macos"))]
fn vram_effective_format(
    codec: VideoCodecKind,
    requested_cfg: &EncoderConfig,
    negotiated_cfg: Option<&EncoderConfig>,
) -> EffectiveVideoFormat {
    let actual_cfg = negotiated_cfg.unwrap_or(requested_cfg);
    let mut effective = EffectiveVideoFormat::baseline_for(codec, actual_cfg);
    effective.hw_accelerated = true;
    effective
}

/// 启动普通采集路径，保留运行器跨屏复用的协商上限。
fn spawn_standard_runner(
    selected: SelectedEncoder,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    capturer_builder: super::CapturerBuilder,
    use_paired: bool,
    use_default_capture_factory: bool,
    effective_hw_allowed: bool,
) -> Result<StartedHostMedia, AppError> {
    let effective = selected.effective;
    let encoder_config = selected.config;
    let hw_encode = effective.hw_accelerated;
    let encoder = selected.encoder;
    if use_paired && !cfg!(windows) {
        let paired = CaptureFactory::create_host_capture_and_input_with_cursor_mode(
            Some(media_config.initial_display_id),
            pool.clone(),
            media_config.cursor_capture_mode,
        )?;
        let capture_backend = capture_backend_short_label(paired.backend);
        let runner =
            HostMediaRunner::spawn_validated(paired.capturer, encoder, media_config, Some(pool))?;
        Ok(StartedHostMedia {
            runner,
            paired_injector: Some(paired.injector),
            effective,
            encoder_config,
            hw_encode,
            effective_hw_allowed,
            capture_backend,
        })
    } else {
        let display_id = media_config.initial_display_id;
        let requested_cursor_mode = media_config.cursor_capture_mode;
        let runner = if use_default_capture_factory {
            let (_, capturer) = CaptureFactory::create_with_cursor_mode(
                Some(display_id),
                pool.clone(),
                requested_cursor_mode,
            )?;
            HostMediaRunner::spawn_validated(capturer, encoder, media_config, Some(pool))?
        } else {
            let pool_for_cap = pool.clone();
            HostMediaRunner::spawn_validated_with_capturer_builder(
                move || {
                    let mut capturer = (capturer_builder)(display_id, pool_for_cap)?;
                    capturer.set_cursor_capture_mode(requested_cursor_mode)?;
                    Ok(capturer)
                },
                encoder,
                media_config,
                Some(pool),
            )?
        };
        let capture_backend = runner
            .capture_backend_label()
            .unwrap_or_else(default_platform_capture_backend_label);
        Ok(StartedHostMedia {
            runner,
            paired_injector: None,
            effective,
            encoder_config,
            hw_encode,
            effective_hw_allowed,
            capture_backend,
        })
    }
}

/// Stage 1：在阻塞线程内预构造候选编码器，绝不打开 DXGI 输出复制或接触旧运行器租约。
pub(crate) async fn prepare_host_media_encoder(
    deps: &HostRuntimeDeps,
    mut request: EncoderSelectionRequest,
    require_hardware_admission: bool,
) -> Result<PreparedHostEncoder, AppError> {
    let has_encoder_override = deps.encoder_override.is_some();
    // 统一在编码器构造边界采样实时能力准入，并阻断合成 override 误入真实 VRAM 硬件零拷贝路径。
    let prefer_hw = super::resolve_runtime_hardware_encoder_preference(
        request.prefer_hardware,
        has_encoder_override,
    );
    request.prefer_hardware = prefer_hw;
    let prefer_vram = deps.prefer_vram_zero_copy
        && prefer_hw
        && !has_encoder_override
        && request.resume_after.is_none();
    let encoder_override = deps.encoder_override.clone();
    #[cfg(not(windows))]
    let _ = require_hardware_admission;
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = prefer_vram;

    tokio::task::spawn_blocking(move || -> Result<PreparedHostEncoder, AppError> {
        let codec = request.codec;
        let requested_cfg = request.config.clone();
        let h264_profile_hint = request.h264_profile_hint;
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = (codec, &requested_cfg, h264_profile_hint);

        #[cfg(windows)]
        if prefer_vram
            && prefer_hw
            && nndesk_media::is_hardware_codec_allowed()
            && !nndesk_media::is_windows_remote_session()
        {
            if let Some(created) = nndesk_media::try_native_nvenc_if_admitted(
                codec,
                nndesk_media::is_native_nvenc_dll_available,
                || {
                    nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                        codec,
                        requested_cfg.clone(),
                        h264_profile_hint,
                    )
                },
            ) {
                match created {
                    Ok(native_encoder) => {
                        return Ok(PreparedHostEncoder {
                            kind: PreparedHostEncoderKind::NativeNvenc(Box::new(native_encoder)),
                            codec,
                            requested_cfg,
                            effective_hw_allowed: prefer_hw,
                            has_encoder_override,
                            fallback_request: request,
                            encoder_override,
                            require_hardware_admission,
                        });
                    }
                    Err(err) => {
                        warn!(
                            "原生 NVENC 编码器初始化失败，透明回退 MF 硬件 MFT 零拷贝路径：{err}"
                        );
                    }
                }
            }

            match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                codec,
                requested_cfg.clone(),
                h264_profile_hint,
            ) {
                Ok(hw_encoder) => {
                    return Ok(PreparedHostEncoder {
                        kind: PreparedHostEncoderKind::MfVram(Box::new(hw_encoder)),
                        codec,
                        requested_cfg,
                        effective_hw_allowed: prefer_hw,
                        has_encoder_override,
                        fallback_request: request,
                        encoder_override,
                        require_hardware_admission,
                    });
                }
                Err(err) => {
                    warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂路径：{err}");
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_vram && prefer_hw && nndesk_media::is_hardware_codec_allowed() {
            return Ok(PreparedHostEncoder {
                kind: PreparedHostEncoderKind::MacZeroCopy { h264_profile_hint },
                codec,
                requested_cfg,
                effective_hw_allowed: prefer_hw,
                has_encoder_override,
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
            has_encoder_override,
            #[cfg(windows)]
            fallback_request: request,
            #[cfg(windows)]
            encoder_override,
            #[cfg(windows)]
            require_hardware_admission,
        })
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台预构造被控端编码器任务异常终止：{err}")))?
}

/// Stage 3：消费 Stage 1 预构造的精确候选编码器，打开采集句柄并启动 `HostMediaRunner`。
/// 若 Windows VRAM 因确定性 `is_dxgi_capture_unsupported_error` 失败，仅在非强制硬编准入下允许回退标准路径。
pub(crate) async fn spawn_prepared_host_media_runner(
    deps: &HostRuntimeDeps,
    prepared: PreparedHostEncoder,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let use_paired = pair_injector && deps.use_paired_capture_and_input;
    let use_default_capture_factory = deps.use_paired_capture_and_input;
    let capturer_builder = Arc::clone(&deps.capturer_builder);
    let has_encoder_override = prepared.has_encoder_override;

    let mut started = tokio::task::spawn_blocking(move || -> Result<StartedHostMedia, AppError> {
        let PreparedHostEncoder {
            kind,
            #[cfg(any(windows, target_os = "macos"))]
            codec,
            #[cfg(any(windows, target_os = "macos"))]
            requested_cfg,
            effective_hw_allowed,
            has_encoder_override: _,
            #[cfg(windows)]
            fallback_request,
            #[cfg(windows)]
            encoder_override,
            #[cfg(windows)]
            require_hardware_admission,
        } = prepared;

        match kind {
            #[cfg(windows)]
            PreparedHostEncoderKind::NativeNvenc(native_encoder) => {
                let negotiated_cfg = nndesk_application::ports::media::VideoEncoder::negotiated_config(
                    native_encoder.as_ref(),
                );
                let actual_cfg = negotiated_cfg
                    .clone()
                    .unwrap_or_else(|| requested_cfg.clone());
                match HostMediaRunner::spawn_native_nvenc_zero_copy(
                    *native_encoder,
                    media_config.clone(),
                    pool.clone(),
                ) {
                    Ok(runner) => {
                        info!(
                            ?codec,
                            width = actual_cfg.width,
                            height = actual_cfg.height,
                            fps = actual_cfg.target_fps,
                            chroma = ?actual_cfg.chroma,
                            depth = ?actual_cfg.color_depth,
                            "被控端已启用原生 NVIDIA NVENC 显存零拷贝采集硬编管线"
                        );
                        Ok(StartedHostMedia {
                            runner,
                            paired_injector: None,
                            effective: vram_effective_format(
                                codec,
                                &requested_cfg,
                                negotiated_cfg.as_ref(),
                            ),
                            encoder_config: actual_cfg,
                            hw_encode: true,
                            effective_hw_allowed,
                            capture_backend: "DXGI",
                        })
                    }
                    Err(err)
                        if nndesk_media::is_dxgi_capture_unsupported_error(&err)
                            && !require_hardware_admission =>
                    {
                        warn!(
                            "原生 NVENC 显存零拷贝因 DXGI 采集不支持失败，回退标准采集编码路径：{err}"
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
                            capturer_builder,
                            use_paired,
                            use_default_capture_factory,
                            effective_hw_allowed,
                        )
                    }
                    Err(err) => Err(err),
                }
            }
            #[cfg(windows)]
            PreparedHostEncoderKind::MfVram(hw_encoder) => {
                let negotiated_cfg = nndesk_application::ports::media::VideoEncoder::negotiated_config(
                    hw_encoder.as_ref(),
                );
                let actual_cfg = negotiated_cfg
                    .clone()
                    .unwrap_or_else(|| requested_cfg.clone());
                match HostMediaRunner::spawn_vram_zero_copy(
                    *hw_encoder,
                    media_config.clone(),
                    pool.clone(),
                ) {
                    Ok(runner) => {
                        info!(
                            ?codec,
                            width = actual_cfg.width,
                            height = actual_cfg.height,
                            fps = actual_cfg.target_fps,
                            chroma = ?actual_cfg.chroma,
                            depth = ?actual_cfg.color_depth,
                            "被控端已启用 Windows MF 硬件 MFT 显存零拷贝采集硬编管线"
                        );
                        Ok(StartedHostMedia {
                            runner,
                            paired_injector: None,
                            effective: vram_effective_format(
                                codec,
                                &requested_cfg,
                                negotiated_cfg.as_ref(),
                            ),
                            encoder_config: actual_cfg,
                            hw_encode: true,
                            effective_hw_allowed,
                            capture_backend: "DXGI",
                        })
                    }
                    Err(err)
                        if nndesk_media::is_dxgi_capture_unsupported_error(&err)
                            && !require_hardware_admission =>
                    {
                        warn!(
                            "MF 硬件 MFT 零拷贝管线因 DXGI 采集不支持失败，回退标准采集编码路径：{err}"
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
                            capturer_builder,
                            use_paired,
                            use_default_capture_factory,
                            effective_hw_allowed,
                        )
                    }
                    Err(err) => Err(err),
                }
            }
            #[cfg(target_os = "macos")]
            PreparedHostEncoderKind::MacZeroCopy { h264_profile_hint } => {
                let bp_probe: Option<nndesk_media::MacEncodeBackpressureProbe> =
                    media_config.backpressure_hook.clone().map(|hook| {
                        Arc::new(move || hook.is_backpressured())
                            as nndesk_media::MacEncodeBackpressureProbe
                    });
                let runner = HostMediaRunner::spawn_mac_zero_copy_with_backpressure(
                    codec,
                    requested_cfg.clone(),
                    h264_profile_hint,
                    media_config.clone(),
                    pool.clone(),
                    bp_probe,
                )?;
                info!(
                    ?codec,
                    width = requested_cfg.width,
                    height = requested_cfg.height,
                    fps = requested_cfg.target_fps,
                    "被控端已启用 macOS ScreenCaptureKit + VideoToolbox IOSurface 零拷贝硬编管线"
                );
                Ok(StartedHostMedia {
                    runner,
                    paired_injector: None,
                    effective: vram_effective_format(codec, &requested_cfg, None),
                    encoder_config: requested_cfg,
                    hw_encode: true,
                    effective_hw_allowed,
                    capture_backend: "SCK",
                })
            }
            PreparedHostEncoderKind::Standard(selected) => spawn_standard_runner(
                *selected,
                media_config,
                pool,
                capturer_builder,
                use_paired,
                use_default_capture_factory,
                effective_hw_allowed,
            ),
        }
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动被控端媒体管线任务异常终止：{err}")))??;

    // 阻塞线程内完成运行器启动后再采样最终准入，避免首次检查通过后本机关闭硬编却仍登记为已准入。
    started.effective_hw_allowed = super::resolve_runtime_hardware_encoder_preference(
        started.effective_hw_allowed,
        has_encoder_override,
    );
    Ok(started)
}

/// 在后台阻塞线程拉起被控端采集与编码运行器，并返回权威生效格式与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    peer_capabilities: &CodecCapabilities,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let request = EncoderSelectionRequest::new(
        codec,
        enc_cfg,
        deps.prefer_hardware_encoder,
        peer_capabilities.supported_codecs.clone(),
        resolve_h264_profile_hint(peer_capabilities),
    );
    #[cfg(target_os = "macos")]
    let media_config = media_config
        .with_mac_capture_capabilities(&deps.orchestrator.host_capabilities(), peer_capabilities);
    start_host_media_runner_with_request(deps, request, media_config, pool, pair_injector).await
}

/// 按完整候选请求（含运行期 `resume_after` 恢复）依次执行 Stage 1 编码器构造与 Stage 3 管线启动。
pub(crate) async fn start_host_media_runner_with_request(
    deps: &HostRuntimeDeps,
    request: EncoderSelectionRequest,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let prepared = prepare_host_media_encoder(deps, request, false).await?;
    spawn_prepared_host_media_runner(deps, prepared, media_config, pool, pair_injector).await
}
