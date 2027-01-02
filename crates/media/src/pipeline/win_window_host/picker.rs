//! 窗口捕获编码器候选选择策略、GPU/CPU 帧类型包装与帧头生成（拆离自 `win_window_host.rs`）。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

use super::WindowMediaSpec;
use crate::{
    capture::win_wgc::WgcGpuFrame,
    codec::{
        EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFactory,
        EncoderSelectionOverride, EncoderSelectionRequest, hw_guard, plan_encoder_candidates,
        probe_admission, win_mf_enc::MfHardwareEncoder, win_mf_enc_vram::VramEncoderBackend,
        win_nvenc_native::NvencNativeEncoder,
    },
};

pub(super) enum Encoder {
    Gpu(VramEncoderBackend),
    Cpu(Box<dyn VideoEncoder>),
}

impl Encoder {
    pub(super) fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Gpu(gpu) => gpu.kind(),
            Self::Cpu(cpu) => cpu.kind(),
        }
    }

    pub(super) fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Gpu(gpu) => gpu.reconfigure(cfg),
            Self::Cpu(cpu) => cpu.reconfigure(cfg),
        }
    }
}

pub(super) enum Frame {
    Gpu(WgcGpuFrame),
    Cpu(CapturedFrame),
}

pub(super) struct BuiltWindowEncoder {
    pub(super) encoder: Encoder,
    pub(super) effective: EffectiveVideoFormat,
}

/// 窗口候选选择器：按共享策略顺序推进，显存路径失败时释放旧编码器后再申请下一候选。
pub(super) struct WindowEncoderPicker {
    candidates: Vec<EncoderCandidate>,
    pub(super) cursor: usize,
    profile_hint: H264ProfileHint,
    override_ctor: Option<EncoderSelectionOverride>,
    pub(super) allow_gpu: bool,
}

impl WindowEncoderPicker {
    pub(super) fn new(spec: &WindowMediaSpec) -> Self {
        let request = EncoderSelectionRequest::new(
            spec.codec,
            spec.config.clone(),
            spec.hardware,
            spec.peer_supported_codecs.clone(),
            spec.h264_profile_hint,
        );
        Self {
            candidates: plan_encoder_candidates(&request),
            cursor: 0,
            profile_hint: spec.h264_profile_hint,
            override_ctor: spec.encoder_override.clone(),
            allow_gpu: spec.vram,
        }
    }

    /// 返回下一可用窗口编码器；每次失败都会先释放已申请资源再尝试下一候选。
    pub(super) fn next(
        &mut self,
        config: &EncoderConfig,
        allow_gpu: bool,
    ) -> Result<BuiltWindowEncoder, AppError> {
        let mut last_error = None;
        while self.cursor < self.candidates.len() {
            let mut candidate = self.candidates[self.cursor].clone();
            self.cursor += 1;
            // 分辨率和帧率/码率来自最新热重配；色彩格式保持候选链归一化结果。
            candidate.config.width = (config.width & !1).max(2);
            candidate.config.height = (config.height & !1).max(2);
            candidate.config.target_fps = config.target_fps.max(1);
            candidate.config.bitrate_kbps = config.bitrate_kbps.max(1);

            if candidate.backend == EncoderBackendChoice::Hardware
                && allow_gpu
                && self.allow_gpu
                && self.override_ctor.is_none()
                && let Some(built) = build_gpu_encoder(&candidate, self.profile_hint)
            {
                return Ok(built);
            }

            let built = match &self.override_ctor {
                Some(ctor) => ctor(&candidate),
                None => match candidate.backend {
                    EncoderBackendChoice::Hardware => {
                        EncoderFactory::create_hardware(candidate.codec, candidate.config.clone())
                    }
                    EncoderBackendChoice::OpenH264Software => {
                        EncoderFactory::create_software_h264(candidate.config.clone())
                    }
                },
            };
            match built {
                Ok((backend, mut encoder)) => {
                    let wants_hw = candidate.backend == EncoderBackendChoice::Hardware;
                    let hw_ok = if wants_hw {
                        backend.is_hardware() && encoder.is_hardware()
                    } else {
                        !backend.is_hardware() && !encoder.is_hardware()
                    };
                    if encoder.kind() != candidate.codec || !hw_ok {
                        tracing::warn!(
                            requested = ?candidate.codec,
                            produced = ?encoder.kind(),
                            backend = ?backend,
                            is_hardware = encoder.is_hardware(),
                            "窗口候选编码器类型或硬软属性不符，释放后继续下一候选"
                        );
                        drop(encoder);
                        continue;
                    }
                    if candidate.codec == VideoCodecKind::H264 {
                        encoder.set_h264_profile_hint(self.profile_hint);
                    }
                    let mut effective =
                        EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
                    effective.hw_accelerated = backend.is_hardware() && encoder.is_hardware();
                    return Ok(BuiltWindowEncoder {
                        encoder: Encoder::Cpu(encoder),
                        effective,
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        codec = ?candidate.codec,
                        backend = ?candidate.backend,
                        "窗口编码器候选失败，尝试下一候选：{err}"
                    );
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            AppError::Media(format!(
                "窗口无可用的 {:?} 编码器，已耗尽全部互认候选",
                config.color_depth
            ))
        }))
    }
}

/// 单应用窗口 GPU 路径的统一构造顺序：原生 NVENC 仅在全局护盾、编码标准准入与 DLL 可用性均放行时才尝试，
/// 未准入或构造失败时独立回退 MF 硬件编码器，绝不因原生拒绝而丢弃 MF 路径。
pub fn try_build_window_gpu_backend<T>(
    codec: VideoCodecKind,
    native_admitter: impl FnOnce(VideoCodecKind) -> bool,
    create_native: impl FnOnce() -> Option<T>,
    create_mf: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if native_admitter(codec)
        && let Some(native) = create_native()
    {
        return Some(native);
    }
    create_mf()
}

/// 尝试构造显存零拷贝硬件后端，失败后由调用方继续同编码标准的 CPU 输入硬件候选。
fn build_gpu_encoder(
    candidate: &EncoderCandidate,
    profile_hint: H264ProfileHint,
) -> Option<BuiltWindowEncoder> {
    if !hw_guard::is_hardware_codec_allowed()
        || !matches!(candidate.codec, VideoCodecKind::H264 | VideoCodecKind::Hevc)
    {
        return None;
    }
    let mut effective = EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
    effective.hw_accelerated = true;
    try_build_window_gpu_backend(
        candidate.codec,
        probe_admission::should_try_native_nvenc,
        || {
            probe_admission::try_create_native_nvenc_if_admitted(candidate.codec, || {
                NvencNativeEncoder::new_with_profile_hint(
                    candidate.codec,
                    candidate.config.clone(),
                    profile_hint,
                )
            })
            .and_then(Result::ok)
            .map(|native| BuiltWindowEncoder {
                encoder: Encoder::Gpu(VramEncoderBackend::NativeNvenc(Box::new(native))),
                effective,
            })
        },
        || {
            MfHardwareEncoder::new_with_profile_hint(
                candidate.codec,
                candidate.config.clone(),
                profile_hint,
            )
            .ok()
            .filter(|media| media.supports_vram_input())
            .map(|media| BuiltWindowEncoder {
                encoder: Encoder::Gpu(VramEncoderBackend::Mf(Box::new(media))),
                effective,
            })
        },
    )
}

/// 构造窗口实际发送的视频帧头：codec 与实际编码器完全一致，H.264 永不输出 HDR/4:4:4 标志。
pub fn window_video_frame_header(
    sequence: u64,
    timestamp: u64,
    slot: u16,
    codec: VideoCodecKind,
    effective: &EffectiveVideoFormat,
    meta: EncodedPacketMeta,
    payload_len: u32,
) -> VideoFrameHeader {
    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if meta.is_keyframe {
        flags = flags.with(FrameFlags::KEY_FRAME);
    }
    if codec == VideoCodecKind::Hevc {
        if meta.is_hdr10 && effective.color_depth == ColorDepth::Bit10 {
            flags = flags.with(FrameFlags::HDR10);
        }
        if meta.is_chroma_444 && effective.chroma == ChromaSubsampling::Yuv444 {
            flags = flags.with(FrameFlags::CHROMA_444);
        }
    }
    VideoFrameHeader::new(
        sequence,
        timestamp,
        slot,
        WireVideoCodec::from_domain(codec),
        flags,
        payload_len,
    )
    .with_encode_time_us(meta.encode_time_us)
}

/// 仅测试用 CPU 候选选择入口：不启动 WGC，验证窗口回退链与帧头一致性的共用策略。
#[cfg(windows)]
pub fn select_window_encoder_cpu(
    spec: &WindowMediaSpec,
) -> Result<(EffectiveVideoFormat, Box<dyn VideoEncoder>), AppError> {
    let mut picker = WindowEncoderPicker::new(spec);
    picker.allow_gpu = false;
    let built = picker.next(&spec.config, false)?;
    let encoder: Box<dyn VideoEncoder> = match built.encoder {
        Encoder::Gpu(gpu) => Box::new(gpu),
        Encoder::Cpu(cpu) => cpu,
    };
    Ok((built.effective, encoder))
}
