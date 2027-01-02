//! 本机编解码能力探测描述符与报告模型（拆离自 `probe.rs`，并消除编/解码侧重复的软件兜底能力构建逻辑）。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;
use nndesk_protocol::CodecCapabilities;
use serde::{Deserialize, Serialize};

use super::{best_h264_decoder_requires_constrained_baseline, build_role_capabilities};
use crate::codec::hw_guard::{is_hardware_codec_allowed, platform_supports_hardware_codecs};

/// 编解码实现后端标识，供工厂择优选择并在 HUD 中如实展示硬件加速来源。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CodecBackendKind {
    NvencNative,
    VideoToolbox,
    MfNvenc,
    LinuxNvencNative,
    D3d11vaNative,
    LinuxVaapi,
    MfAmf,
    MfQsv,
    MfGenericHardware,
    OpenH264Software,
}

impl CodecBackendKind {
    /// 判断该后端是否属于 GPU 硬件加速路径。
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::OpenH264Software)
    }

    /// 返回固定优先级分值（原生 NVENC > VideoToolbox > MF/Linux NVENC > 原生 D3D11VA > VA-API/AMF > QSV > 通用 MFT > 软编解）。
    pub const fn priority_score(self) -> u16 {
        match self {
            Self::NvencNative => 1100,
            Self::VideoToolbox => 1050,
            Self::MfNvenc | Self::LinuxNvencNative => 1000,
            Self::D3d11vaNative => 950,
            Self::LinuxVaapi | Self::MfAmf => 900,
            Self::MfQsv => 850,
            Self::MfGenericHardware => 700,
            Self::OpenH264Software => 200,
        }
    }
}

/// 单个被探测到的编解码器条目。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecDescriptor {
    pub codec: VideoCodecKind,
    pub backend: CodecBackendKind,
    pub friendly_name: String,
    pub is_hardware: bool,
    pub score: u16,
}

/// 隔离探针已预实测的高保真格式能力缓存。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreprobedFormatSupport {
    pub host_hdr10: bool,
    pub host_yuv444: bool,
    pub viewer_hdr10: bool,
    pub viewer_yuv444: bool,
}

/// 本机编解码能力探测报告，同时覆盖编码器与解码器清单以及协商能力摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecProbeReport {
    pub encoders: Vec<CodecDescriptor>,
    pub decoders: Vec<CodecDescriptor>,
    pub capabilities: CodecCapabilities,
    #[serde(default)]
    pub preprobed_format_support: Option<PreprobedFormatSupport>,
}

/// 统一填充本机音频能力与设备清单，消除 host/viewer 两条构建路径重复代码。
fn attach_local_audio_capabilities(caps: &mut CodecCapabilities, has_endpoint: bool) {
    caps.supports_opus_audio = has_endpoint;
    caps.supports_true_opus = has_endpoint;
    caps.audio_output_devices = crate::audio::enumerate_audio_output_devices();
    caps.audio_input_devices = crate::audio::enumerate_audio_input_devices();
}

impl CodecProbeReport {
    /// 返回指定视频标准下得分最高的编码器候选。
    pub fn best_encoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.encoders.iter().find(|entry| entry.codec == codec)
    }

    /// 返回指定视频标准下得分最高的解码器候选。
    pub fn best_decoder(&self, codec: VideoCodecKind) -> Option<&CodecDescriptor> {
        self.decoders.iter().find(|entry| entry.codec == codec)
    }

    /// 判断本机是否具备任意硬件视频编码器。
    pub fn has_hardware_encoder(&self) -> bool {
        self.encoders.iter().any(|entry| entry.is_hardware)
    }

    /// 判断本机是否具备任意硬件视频解码器。
    pub fn has_hardware_decoder(&self) -> bool {
        self.decoders.iter().any(|entry| entry.is_hardware)
    }

    /// 返回作为被控端（编码侧）对外声明的协议能力清单。
    pub fn host_capabilities(&self) -> CodecCapabilities {
        self.host_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// 供合成报告测试显式模拟目标平台；公开生产入口始终使用当前编译目标能力。
    #[doc(hidden)]
    pub fn host_capabilities_for_platform(&self, platform_supported: bool) -> CodecCapabilities {
        self.build_role_capabilities_for_platform(false, platform_supported)
    }

    /// 返回作为主控端（解码侧）对外声明的协议能力清单。
    pub fn viewer_capabilities(&self) -> CodecCapabilities {
        self.viewer_capabilities_for_platform(platform_supports_hardware_codecs())
    }

    /// 解码侧与编码侧使用相同的显式平台注入约束，避免测试替身绕过真实公开入口。
    #[doc(hidden)]
    pub fn viewer_capabilities_for_platform(&self, platform_supported: bool) -> CodecCapabilities {
        self.build_role_capabilities_for_platform(true, platform_supported)
    }

    /// 统一的编/解码能力清单构建入口，消除 `host_capabilities` 与 `viewer_capabilities` 重复分支。
    fn build_role_capabilities_for_platform(
        &self,
        is_viewer: bool,
        platform_supported: bool,
    ) -> CodecCapabilities {
        let descriptors = if is_viewer {
            &self.decoders
        } else {
            &self.encoders
        };
        let has_audio = if is_viewer {
            crate::audio::has_audio_playback_endpoint()
        } else {
            crate::audio::has_audio_capture_endpoint()
        };
        if !is_hardware_codec_allowed() || !platform_supported {
            let software: Vec<CodecDescriptor> = descriptors
                .iter()
                .filter(|e| !e.is_hardware)
                .cloned()
                .collect();
            let mut sw_caps = build_role_capabilities(&software);
            if is_viewer {
                sw_caps.prefers_constrained_baseline =
                    best_h264_decoder_requires_constrained_baseline(&software);
            }
            attach_local_audio_capabilities(&mut sw_caps, has_audio);
            sw_caps.yuv444_hdr_mutually_exclusive = true;
            return sw_caps;
        }
        let mut caps = build_role_capabilities(descriptors);
        if is_viewer {
            caps.prefers_constrained_baseline =
                best_h264_decoder_requires_constrained_baseline(descriptors);
        }
        attach_local_audio_capabilities(&mut caps, has_audio);
        let hevc_hw = descriptors
            .iter()
            .any(|e| e.codec == VideoCodecKind::Hevc && e.is_hardware);
        if let Some(pre) = self.preprobed_format_support {
            let (hdr, yuv444) = if is_viewer {
                (pre.viewer_hdr10, pre.viewer_yuv444)
            } else {
                (pre.host_hdr10, pre.host_yuv444)
            };
            caps.supports_hdr10 |= hdr && hevc_hw;
            caps.supports_yuv444 |= yuv444 && hevc_hw;
        } else if hevc_hw {
            #[cfg(windows)]
            self.apply_windows_live_format_support(is_viewer, &mut caps);
            #[cfg(target_os = "macos")]
            {
                let vt = crate::codec::mac_vt_ffi::probe_macos_vt_codecs();
                caps.supports_yuv444 |= if is_viewer {
                    vt.hevc_444_decoder
                } else {
                    vt.hevc_444_encoder
                };
            }
        }
        #[cfg(target_os = "macos")]
        if descriptors
            .iter()
            .any(|e| e.backend == CodecBackendKind::VideoToolbox)
        {
            caps.max_width = caps.max_width.max(5120);
            caps.max_height = caps.max_height.max(2880);
        }
        caps.yuv444_hdr_mutually_exclusive = true;
        caps
    }

    #[cfg(windows)]
    fn apply_windows_live_format_support(&self, is_viewer: bool, caps: &mut CodecCapabilities) {
        if is_viewer {
            let hevc_dec = crate::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                VideoCodecKind::Hevc,
            );
            caps.supports_hdr10 |= hevc_dec.supports_p010;
            caps.supports_yuv444 |= hevc_dec.supports_ayuv;
            return;
        }
        let has_nvenc = self
            .encoders
            .iter()
            .any(|e| e.backend == CodecBackendKind::NvencNative);
        if has_nvenc
            && let Some(nv) = crate::codec::win_nvenc_native::probe_native_nvenc_capabilities()
        {
            caps.supports_yuv444 |= nv.hevc_yuv444;
            caps.supports_hdr10 |= nv.hevc_10bit;
        }
        let best_hevc = self.best_encoder(VideoCodecKind::Hevc);
        if best_hevc.is_some_and(|b| b.is_hardware && b.backend != CodecBackendKind::NvencNative) {
            let mf_hevc =
                crate::codec::win_mf_probe::probe_hardware_encoder_format_support_for_backend(
                    VideoCodecKind::Hevc,
                    best_hevc.map(|b| b.backend),
                );
            caps.supports_hdr10 |= mf_hevc.supports_p010;
            caps.supports_yuv444 |= mf_hevc.supports_ayuv;
        }
    }
}
