//! 系统电源控制、音频静音路由、防休眠与 Wake-on-LAN 能力域。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
pub mod linux_power;
#[cfg(feature = "desktop")]
pub mod mac_power;
#[cfg(feature = "desktop")]
pub mod win_audio_endpoint;
#[cfg(feature = "desktop")]
pub(crate) mod win_audio_state;
#[cfg(feature = "desktop")]
pub(crate) mod win_autostart_sleep;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_policy_config_com;
#[cfg(feature = "desktop")]
pub mod win_power;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_power_audio;
#[cfg(feature = "desktop")]
pub(crate) mod win_power_backend;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_power_win32;
pub mod wol;

#[cfg(feature = "desktop")]
pub use linux_power::{
    AlsaMuteBaseline, DualLayerInhibitStatus, LinuxAudioBackend, LinuxAudioBaseline,
    LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor, SessionInhibitProvider,
    linux_host_capabilities, parse_amixer_mute_baseline, parse_pactl_muted_output,
    parse_wpctl_inspect_id, parse_wpctl_muted_output, sanitize_linux_inhibit_reason,
};
#[cfg(feature = "desktop")]
pub use mac_power::{
    HostMuteProbe, HostMuteSupportMode, MAC_ASSERTION_TYPE_DISPLAY_SLEEP,
    MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacAudioBaseline, MacAudioTransactionStatus, MacChannelValue,
    MacPowerControl, MacSleepInhibitor, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    list_mac_installed_apps_v2, mac_host_capabilities, mac_privacy_command_revoked,
    parse_stream_configuration_channel_count, probe_default_output_mute_support,
    restore_mac_audio_baseline, restore_mac_audio_transaction, sanitize_mac_assertion_reason,
    should_reprobe_mac_default_after_set_failure,
};
#[cfg(feature = "desktop")]
pub use win_audio_endpoint::*;
#[cfg(feature = "desktop")]
pub use win_power::*;
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};
