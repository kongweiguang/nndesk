//! `nndesk-session-core` 缁熶竴闆嗘垚娴嬭瘯鍏ュ彛锛圥7锛?4 涓嫭绔嬫祴璇曚簩杩涘埗鏀舵暃涓?1 涓級銆?//!
//! @author kongweiguang

#[path = "../support/reconnect_harness.rs"]
mod reconnect_harness;
#[path = "../support/mod.rs"]
mod support;

mod cursor_negotiation;
mod file_transfer_edges;
mod generation_guard;
mod host_auth;
mod host_reconnect_and_slots;
mod media_failure_formatting;
mod more_projection;
mod multi_display_and_terminal;
mod peer_handshake_mutex_and_ext;
mod portrait_negotiation;
mod reconnect_micro_timeout;
mod same_account_takeover;
mod security_command_lifecycle;
mod standalone_host;
mod terminal_and_codec_clamp;
mod topology_reset_generation;
mod uipi_tracker;
mod update_status_contract;
mod viewer_lifecycle;
mod virtual_display_in_place_resize_rollback;
mod virtual_display_nonblocking_state;
mod virtual_file_tree_and_stream;
mod virtual_stream_seek_and_drop;
mod wave0_contracts;
