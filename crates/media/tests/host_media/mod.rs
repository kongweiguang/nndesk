//! 采集/音频/输入/宿主管线集成测试子模块集合。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
mod audio_adaptive_pipeline;
#[cfg(feature = "desktop")]
mod audio_aec_resampler_and_devices;
#[cfg(feature = "desktop")]
mod audio_opus_and_jitter;
#[cfg(feature = "desktop")]
mod audio_wave2_surround_and_hotswap;
#[cfg(feature = "desktop")]
mod capture_lease_timeout;
#[cfg(feature = "desktop")]
mod cursor_capture_policy;
#[cfg(feature = "desktop")]
mod cursor_mailbox;
#[cfg(feature = "desktop")]
mod display_and_mic_routing;
#[cfg(feature = "desktop")]
mod dxgi_rotation;
#[cfg(feature = "desktop")]
mod input_mapping;
#[cfg(feature = "desktop")]
mod issue24_host_idr_and_dxgi_recovery;
#[cfg(feature = "desktop")]
mod mac_cgevent_state;
#[cfg(feature = "desktop")]
mod mac_display_identity;
#[cfg(feature = "desktop")]
mod mac_input_and_audio_policy;
mod still_refinement;
#[cfg(feature = "desktop")]
mod virtual_display_capture_classify;
#[cfg(feature = "desktop")]
mod virtual_display_resolution_sync;
#[cfg(feature = "desktop")]
mod win_capture_fallback;
#[cfg(feature = "desktop")]
mod win_desktop_wake_and_recovery;
#[cfg(feature = "desktop")]
mod win_dxgi_hdr_tonemap;
#[cfg(all(feature = "desktop", windows))]
mod win_dxgi_output_identity;
#[cfg(all(feature = "desktop", windows))]
mod win_sendinput_handle_leak;
#[cfg(feature = "desktop")]
mod win_sendinput_hardening;
#[cfg(feature = "desktop")]
mod win_wgc;
#[cfg(all(feature = "desktop", windows))]
mod win_window_fallback;
#[cfg(all(feature = "desktop", windows))]
mod window_input;
#[cfg(feature = "desktop")]
mod v2_regressions;
