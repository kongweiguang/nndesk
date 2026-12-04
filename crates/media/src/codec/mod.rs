//! 视频编解码器策略模块与工厂：优先实例化硬件低延迟编解码器，失败时透明优雅降级至 OpenH264。
//!
//! @author kongweiguang

pub mod annex_b;
#[cfg(target_os = "linux")]
pub mod linux_probe;
#[cfg(target_os = "macos")]
pub mod mac_vt_dec;
#[cfg(target_os = "macos")]
pub mod mac_vt_enc;
#[cfg(target_os = "macos")]
pub mod mac_vt_ffi;
pub mod mac_vt_policy;
pub mod probe;
pub mod sw_openh264;
#[cfg(windows)]
pub mod win_d3d11_shader;
#[cfg(windows)]
pub mod win_d3d11_vp;
#[cfg(windows)]
pub mod win_mf_common;
#[cfg(windows)]
pub mod win_mf_d3d;
#[cfg(windows)]
pub mod win_mf_dec;
#[cfg(windows)]
pub mod win_mf_enc;
#[cfg(windows)]
pub(crate) mod win_mf_enc_vram;
#[cfg(windows)]
pub mod win_mf_probe;
#[cfg(windows)]
pub mod win_mf_tuning;
#[cfg(windows)]
pub mod win_nvenc_config;
#[cfg(windows)]
pub mod win_nvenc_ffi;
#[cfg(windows)]
pub mod win_nvenc_native;
#[cfg(windows)]
mod win_nvenc_surface;

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, VideoDecoder, VideoEncoder},
};
use nndesk_domain::VideoCodecKind;
#[cfg(any(windows, target_os = "macos"))]
use tracing::{info, warn};

pub use probe::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, build_capabilities_from_descriptors,
    probe_local_codecs,
};

/// 视频编码器工厂：硬件优先（NVENC / VideoToolbox / AMF / QSV）并支持按需透明回退到 OpenH264 软编。
pub struct EncoderFactory;

impl EncoderFactory {
    /// 创建最佳可用编码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件编码器，失败则对 H.264 优雅回退软编。
    pub fn create(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        #[cfg(windows)]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match win_nvenc_native::NvencNativeEncoder::new(codec, config.clone()) {
                Ok(native) => {
                    let backend = native.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = native.friendly_name(),
                        negotiated = ?native.negotiated_format(),
                        "已启用 Windows 原生 NVENC DirectX 11 超低延迟硬件编码器"
                    );
                    return Ok((backend, Box::new(native)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "原生 NVENC 初始化未命中，自动回退 Media Foundation 硬件 MFT：{err}"
                    );
                }
            }
            match win_mf_enc::MfHardwareEncoder::new(codec, config.clone()) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频编码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(?codec, "硬件编码器初始化失败，尝试优雅降级：{err}");
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_enc::MacVtEncoder::new(codec, config.clone()) {
                Ok(vt) => {
                    info!(
                        ?codec,
                        backend = ?CodecBackendKind::VideoToolbox,
                        name = vt.friendly_name(),
                        low_latency = vt.is_low_latency_active(),
                        "已启用 macOS Apple VideoToolbox 硬件视频编码器"
                    );
                    return Ok((CodecBackendKind::VideoToolbox, Box::new(vt)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "macOS VideoToolbox 硬件编码器初始化失败，尝试优雅降级：{err}"
                    );
                }
            }
        }

        let _ = prefer_hardware;
        match codec {
            VideoCodecKind::H264 => {
                let sw = sw_openh264::OpenH264Encoder::new(config)?;
                Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
            }
            other => Err(AppError::Media(format!(
                "当前环境无可用的 {other:?} 硬件编码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}

/// 视频解码器工厂：平台原生硬件解码优先并支持透明回退到 OpenH264 软解。
pub struct DecoderFactory;

impl DecoderFactory {
    /// 创建最佳可用解码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件解码器，失败则对 H.264 回退软解。
    pub fn create(
        codec: VideoCodecKind,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoDecoder>), AppError> {
        #[cfg(windows)]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match win_mf_dec::MfHardwareDecoder::new(codec) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频解码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(?codec, "硬件解码器初始化失败，尝试优雅降级：{err}");
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_dec::MacVtDecoder::new(codec) {
                Ok(vt) => {
                    info!(
                        ?codec,
                        backend = ?CodecBackendKind::VideoToolbox,
                        name = vt.friendly_name(),
                        "已启用 macOS Apple VideoToolbox 硬件视频解码器"
                    );
                    return Ok((CodecBackendKind::VideoToolbox, Box::new(vt)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "macOS VideoToolbox 硬件解码器初始化失败，尝试优雅降级：{err}"
                    );
                }
            }
        }

        let _ = prefer_hardware;
        match codec {
            VideoCodecKind::H264 => {
                let sw = sw_openh264::OpenH264Decoder::new()?;
                Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
            }
            other => Err(AppError::Media(format!(
                "当前环境无可用的 {other:?} 硬件解码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}
