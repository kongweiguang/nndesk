//! NNDesk 纯协议与跨端核心状态机底座（Layer 0）。
//!
//! 约束：
//! - 零 I/O、零异步运行时、零 C 依赖，同时支持 Desktop、Mobile、Web WASM 与 Server；
//! - 严格禁用生产路径 `.unwrap()` / `.expect()`；
//! - 保持 `nndesk/1` ALPN、28B `VideoFrameHeader`、28B `NNDeskEpoch1`、`DatagramPacket`
//!   及 `ControlMessage` 的 `postcard` 变体序号 100% 向后兼容。
//!
//! @author kongweiguang

#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod digest;
pub mod domain;
pub mod frame_recovery;
pub mod protocol;
pub mod ticket;
pub mod video_epoch;

pub use digest::{StreamingBlake3, blake3_hash};
pub use domain::*;
pub use frame_recovery::{
    DisplayRecoverySlot, DisplayWireSeqTracker, FrameGateAction, FrameGateInput, FrameRecoveryGate,
    WireSeqObservation,
};
pub use protocol::hid as hid_keymap;
pub use protocol::{
    APP_PROTOCOL_ALPN, AppCatalogEntryV2, AppIconPayload, AppLaunchStatus, AppWindowInputEvent,
    AppWindowPauseReason, AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload,
    CodecCapabilities, ControlMessage, CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate,
    CursorStateUpdate, CursorStreamScope, DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES, DatagramPacket,
    DisplayDescriptor, DisplayModeDescriptor, FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2,
    FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_CURSOR_PRESENTATION, FEAT_DIAG_PROBE,
    FEAT_HOST_HDR10_ENCODE, FEAT_HOST_HEVC_ENCODE, FEAT_HOST_VIDEO_CAPS, FEAT_HOST_YUV444_ENCODE,
    FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE, FEAT_REMOTE_FILE_OFFER,
    FEAT_SAME_ACCOUNT_TAKEOVER, FEAT_STANDALONE_APP, FEAT_STANDALONE_APP_CATALOG,
    FEAT_STANDALONE_INPUT_EPOCH, FEAT_STANDALONE_LIVE_PREVIEW, FEAT_STILL_REFINEMENT,
    FEAT_SYSTEM_CONTROL_TRACKED_ACK, FEAT_TRANSFER_RESOLVED_PATH, FEAT_TRAVERSAL_V2,
    FEAT_TRAVERSAL_V3, FEAT_VIDEO_DELIVERY_FEEDBACK, FEAT_WEBRTC_SIGNAL, FileBrowserFrame,
    FileTransferFrame, FrameFlags, HandshakeHello, HostPlatformCapabilities, HostVideoCapabilities,
    IdrReason, InstalledAppDescriptor, KNOWN_FEATURE_BITS, KeyState,
    LOSSLESS_STILL_SUBFORMAT_RGB24_PNG, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES,
    MAX_BULK_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES, MAX_CONTROL_MESSAGE_DISCRIMINANT,
    MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES, MAX_DATAGRAM_BYTES, MAX_DIAG_PROBE_PAYLOAD_BYTES,
    MAX_LOSSLESS_STILL_BYTES, MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES,
    MAX_TAKEOVER_NAME_BYTES, MAX_TAKEOVER_REASON_BYTES, MAX_VIDEO_PAYLOAD_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MacKeyMapping, MacKeyboardLayout, MacModifierTarget,
    MobileViewportFitParams, ModifierFlags, ModifierMappingPolicy, MouseButton, NormalizedCoord,
    OfferedRemoteFile, P2pUpgradeMessage, PROTOCOL_ALPN, PROTOCOL_VERSION, PeerCapabilitiesExtInfo,
    PortForwardFrame, ProtocolError, PunchMode, ReliableInputEvent, RemoteAppWindowCommand,
    RemoteAppWindowDescriptor, RemoteAppWindowKind, RemoteAppWindowState, RemoteFsEntry,
    RemoteFsEntryKind, RemotePowerAction, RemoteTerminalFrame, SessionTakeoverConflict,
    StreamNegotiation, SystemControlKind, VIDEO_DELIVERY_FEEDBACK_WIRE_LEN,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, VirtualClipboardTopItem, VirtualClipboardTreeEntry,
    WEBRTC_BULK_MUX_PREFIX_SIZE, WEBRTC_CHUNK_HEADER_SIZE, WEBRTC_DC_BULK, WEBRTC_DC_CTRL,
    WEBRTC_DC_MEDIA, WEBRTC_MAX_CHUNK_BYTES, WEBRTC_MAX_CHUNK_PAYLOAD,
    WEBRTC_MAX_CHUNKS_PER_MESSAGE, WEBRTC_MAX_MESSAGE_BYTES, WebRtcChannelKind, WebRtcChunkHeader,
    WebRtcReassembler, WebRtcSignalKind, WinScancode, WireVideoCodec, compute_auth_proof_digest,
    compute_frame_delay_ms, decode_bulk_frame, decode_control_frame, decode_webrtc_bulk_mux,
    encode_bulk_frame, encode_control_frame, encode_host_video_capability_bits,
    encode_webrtc_bulk_mux, fill_xorshift64_payload, negotiate_virtual_files_offer_for_peer,
    split_webrtc_message, truncate_utf8_bytes, try_decode_bulk_frame, try_decode_control_frame,
    try_decode_control_frame_tolerant, validate_wire_virtual_relative_path, xorshift64_payload,
};
pub use ticket::{
    ConnectTarget, MAX_TICKET_DIRECT_ADDRS, MAX_TICKET_ENCODED_BYTES, NNDESK_URI_SCHEME,
    SHARE_TICKET_PREFIX, ShareTicket, TicketError, TicketPeerAddress, format_connect_uri,
    parse_connect_uri,
};
pub use video_epoch::{
    EpochAdvanceResult, STREAM_GENERATION_MASK, VideoEpochGate, advance_atomic_generation,
    decode_video_epoch_prefix, encode_epoch_prefix, next_wire_epoch, to_nonzero_wire_epoch,
    video_epoch_prefix, video_generation_from_prefix, video_wire_epoch,
};
