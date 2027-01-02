//! `nndesk-transport` 统一集成测试二进制入口（P7：全部集成测试收敛为 1 个二进制）。
//! @author kongweiguang

mod support;
mod abr;
mod abr_awdl_and_draining_gop;
mod anti_tun_and_stun_topology;
mod background_idle_stall;
mod congestion_drop;
mod control_forward_compat_and_force_relay;
mod custom_relay_routing;
mod idle_deadlock_and_idr_recovery;
mod iroh_loopback;
mod link_diag_executor;
mod mdns_interface_selection;
mod multi_display_gop_isolation;
mod nat_traversal_v2;
mod nat_traversal_v3;
mod oob_punch_and_sidecar;
mod p2p_sidecar_hot_swap;
mod qos_isolation;
mod relay_pacing_shaped_link;
mod relay_policy;
mod standalone_alpn;
mod still_refinement_transport;
mod stun_resilience_and_stride;
mod telemetry_addrs;
mod udp_socket_resilience;
mod upgrade_environment;
mod upgrade_retry_budget;
mod v2_regressions;
#[cfg(feature = "webrtc-host")]
mod webrtc_host_bridge;
#[cfg(windows)]
mod windows_mta_bind;
