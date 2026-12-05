//! NNDesk 传输层适配 crate：基于 Iroh 1.5 的四平面 QUIC 复用端点、局域网 mDNS 发现与 AIMD/GCC-Lite 自适应码率控制。
//!
//! @author kongweiguang

pub mod abr;
pub mod abr_config;
pub(crate) mod abr_eval;
pub mod bulk_stream;
pub(crate) mod control_plane;
pub mod discovery;
pub mod endpoint;
pub(crate) mod endpoint_builder;
pub(crate) mod endpoint_config;
pub mod multiplexer;
pub mod proxy;
pub mod stats;
pub mod stun;
pub(crate) mod ticket_addr;
pub mod video_idr_demand;
pub mod video_plane;
pub mod video_queue;
pub mod video_receiver;
pub mod video_sender;

pub use abr::{
    AbrAdjustmentReason, AbrConfig, AbrController, AbrDecision, AbrLinkActivity, AbrSample,
    CongestionLevel, initial_bitrate_for_path,
};
pub use bulk_stream::{BULK_WRITE_SLICE_BYTES, IrohBulkStream};
pub use discovery::{
    LanDiscoveryConfig, MdnsLanDiscovery, NNDESK_MDNS_SERVICE_NAME,
    build_peer_address_from_endpoint, build_share_ticket, decode_mdns_user_data,
    encode_mdns_user_data, parse_share_ticket, peer_address_to_endpoint_addr,
    resolve_effective_dial_target,
};
pub use endpoint::{
    CustomRelayHint, EndpointConfig, IrohTransportEndpoint, RelayConnectionSnapshot,
    ValidatedRelayMode, diagnose_connect_failure, inspect_relay_connection,
    parse_relay_policy_urls, validate_relay_policy,
};
pub use multiplexer::IrohPeerTransport;
pub use nndesk_application::ports::transport::{
    BulkStream, DiscoveredLanPeer, IncomingVideoFrame, LanDiscovery, PeerAddress,
    PeerConnectionStats, PeerTransport, RelayPolicy, TransportEndpoint,
};
pub use proxy::{normalize_http_proxy_url, parse_windows_proxy_server, resolve_system_http_proxy};
pub use stats::{
    ConnectionPathSnapshot, aggregate_sliding_loss_pct, classify_ip_path_kind,
    compute_window_loss_pct, duration_to_ceil_millis_u32, duration_to_millis_f32,
    effective_path_packet_counters, inspect_connection_path,
};
pub use stun::{
    DEFAULT_DOMESTIC_STUN_SERVERS, StunNatProbeResult, build_stun_binding_request,
    parse_stun_binding_response, probe_domestic_stun_mapping, select_cone_external_addr,
};
pub use video_queue::{
    DEFAULT_MAX_PENDING_VIDEO_FRAMES, DEFAULT_VIDEO_FRAME_TIMEOUT, QueuedVideoFrame,
    VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics,
};
pub use video_receiver::{
    IncomingVideoQueue, VideoGopStreamOutcome, VideoRecvEvent, is_read_exact_stream_reset,
    read_video_gop_stream, run_video_receiver,
};
pub use video_sender::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VIDEO_RESET_ERROR_CODE, VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write,
    in_flight_budget_for_link, run_video_sender,
};

/// 返回传输层冻结的协议 ALPN 标识，供组合根与测试确认线缆契约版本。
pub fn protocol_alpn() -> &'static [u8] {
    nndesk_protocol::PROTOCOL_ALPN
}
