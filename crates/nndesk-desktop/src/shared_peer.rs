//! 桌面端共享传输适配器与平台辅助薄门面，单一真值实现已收口至 `nndesk-host-runtime`。
//!
//! @author kongweiguang

pub use crate::device_hygiene::extract_local_physical_unicast_ips;
pub use nndesk_host_runtime::loopback_peer::{
    SelfLoopbackPeerTransport, build_self_loopback_target, enrich_peer_address_with_hints,
    is_access_denied_or_uac_reason,
};
pub use nndesk_host_runtime::shared_peer::{
    SharedPeerTransport, current_device_os, detect_os_hostname, display_infos_to_descriptors,
    format_media_start_failure, generate_pin_entropy, now_unix_us, resolve_effective_device_name,
};
