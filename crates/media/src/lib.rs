//! NNDesk 生产级超低延迟音视频采集、SIMD 色彩转换、硬件/软件编解码、音频与键鼠输入引擎。
//!
//! @author kongweiguang

pub mod audio;
pub mod capture;
pub mod codec;
pub mod color;
pub mod frame_pool;
pub mod input;
pub mod pipeline;

#[cfg(windows)]
pub use audio::win_wasapi_notify::{
    WasapiDefaultDeviceWatcher, is_wasapi_device_invalidated_error,
};
pub use audio::{
    AudioHotRebindTracker, AudioRenderReferenceTap, CpalMicrophoneCapturer, DEFAULT_AUDIO_FRAME_MS,
    DEFAULT_AUDIO_REBIND_BACKOFF, OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS,
    STREAM_AUDIO_SAMPLE_RATE, build_pcm_audio_frame,
    capture::{AudioCapturerFactory, CpalAudioCapturer},
    decode_pcm16_le_to_f32, default_playback_reference_tap, encode_f32_to_pcm16_le,
    enumerate_audio_input_devices, enumerate_audio_output_devices, has_audio_capture_endpoint,
    has_audio_playback_endpoint, is_stream_device_invalidated, is_virtual_mic_render_endpoint_name,
    player::CpalAudioPlayer,
    probe_virtual_mic_render_device, resample_and_remix_f32, samples_per_frame,
};
#[cfg(windows)]
pub use capture::win_dxgi_gpu::{GpuCaptureOutcome, GpuCapturedFrame};
pub use capture::{
    CaptureBackendKind, CaptureFactory, HostCaptureAndInput, MS_BASIC_RENDER_DEVICE_ID,
    MS_BASIC_RENDER_VENDOR_ID, compute_display_scale_percent, is_microsoft_basic_render_adapter,
    is_virtual_display_device_string, normalize_display_scale_percent,
    normalize_monitor_model_name, should_include_dxgi_adapter_output,
};
pub use codec::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, DecoderFactory, EncoderFactory,
    build_capabilities_from_descriptors, probe_local_codecs,
};
#[cfg(windows)]
pub use codec::{
    win_d3d11_shader::{
        D3d11Yuv444ShaderConverter, create_ayuv_render_target_texture, create_ayuv_rtv,
    },
    win_d3d11_vp::{
        D3d11VideoColorConverter, create_dxgi_surface_sample, readback_texture_to_captured_frame,
        texture_belongs_to_device,
    },
    win_mf_enc::{
        MF_HARDWARE_DEFAULT_MAX_HEIGHT, MF_HARDWARE_DEFAULT_MAX_WIDTH, MfHardwareEncoder,
    },
    win_mf_tuning::{
        HardwareFormatSupport, NegotiatedInputFormat, probe_hardware_encoder_format_support,
    },
    win_nvenc_ffi::is_native_nvenc_dll_available,
    win_nvenc_native::{
        NativeNvencCapabilities, NvencNativeEncoder, probe_native_nvenc_capabilities,
    },
};
pub use color::{
    AyuvLayout, ColorSpace, I420Layout, Nv12Layout, P010Layout, Yuv444Layout, ayuv_to_bgra_into,
    bgra_to_i420_into, bgra_to_nv12_into, bgra_to_yuv444_into, i420_planes_to_bgra_into,
    i420_to_bgra_into, i420_to_nv12_into, nv12_planes_to_bgra_into, nv12_to_bgra_into,
    nv12_to_i420_into, p010_to_bgra_into, yuv444_to_bgra_into,
};
pub use frame_pool::{
    AtomicLatestFrameSlot, DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, FramePoolStats,
    FrameSurface, GpuSurfaceBackend, LatestSlotStats, PooledBuffer,
};
pub use input::{
    CursorStateTracker, DesktopRect, HardwareScancode, InputInjectorFactory, VirtualDesktopBounds,
    decode_hardware_scancode, hid_usage_to_ps2_scancode, map_normalized_to_virtual_desktop,
};
pub use nndesk_application::ports::media::{
    AudioCapturer, AudioFrame, AudioPlayer, CaptureOutcome, CapturedFrame, CursorInfo,
    DecodedFrame, DirtyRect, DisplayInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig,
    InputInjector, PixelFormat, ScreenCapturer, VideoDecoder, VideoEncoder, VirtualDisplayHandle,
    VirtualDisplayPort, VirtualDisplaySpec,
};
pub use pipeline::{
    DECODER_REBUILD_ERROR_THRESHOLD, DEFAULT_STILL_KEEPALIVE_INTERVAL, DecoderRebuilder,
    HostMediaConfig, HostMediaRunner, HostMediaStats, HostPipelineCommand,
    STILL_FRAME_REFINEMENT_COUNT, STILL_FRAME_REFINEMENT_INTERVAL,
    STILL_REFINEMENT_CONVERGED_BYTES, StillPacingTracker, UnchangedEncodeAction,
    VIEWER_IDR_STALL_RETRY_INTERVAL, ViewerIdrNeededCallback, ViewerMediaRunner, ViewerMediaStats,
};

/// 返回媒体层默认的推荐串流配置（均衡 60fps HEVC/H.264 模式），便于组合根初始化探针。
pub fn default_stream_profile() -> nndesk_domain::StreamProfile {
    nndesk_domain::StreamProfile::balanced()
}
