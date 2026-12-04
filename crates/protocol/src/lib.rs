//! NNDesk 线缆协议层（v3）：零分配视频帧头、低延迟 Datagram、可靠控制帧与大流量批量流契约。
//!
//! 严禁包含任何 I/O、异步运行时或 UI 依赖。
//!
//! @author kongweiguang

pub mod bulk;
pub mod control;
pub mod datagram;
pub mod error;
pub mod frame;
pub mod hid;
pub mod input;

pub use bulk::{
    BulkChannelKind, BulkFrame, FileBrowserFrame, FileTransferFrame, MAX_BULK_FRAME_BYTES,
    PortForwardFrame, RemoteFsEntry, RemoteFsEntryKind, RemoteTerminalFrame, decode_bulk_frame,
    encode_bulk_frame, try_decode_bulk_frame,
};
pub use control::{
    AuthMethod, AuthProof, ClipboardPayload, CodecCapabilities, ControlMessage, CursorShapeUpdate,
    DisplayDescriptor, DisplayModeDescriptor, HandshakeHello, HostPlatformCapabilities, IdrReason,
    InstalledAppDescriptor, MAX_CONTROL_FRAME_BYTES, RemotePowerAction, StreamNegotiation,
    SystemControlKind, decode_control_frame, encode_control_frame, try_decode_control_frame,
};
pub use datagram::DatagramPacket;
pub use error::ProtocolError;
pub use frame::{
    FrameFlags, MAX_DATAGRAM_BYTES, MAX_VIDEO_PAYLOAD_BYTES, PROTOCOL_ALPN, PROTOCOL_VERSION,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec, compute_frame_delay_ms,
};
pub use hid::{
    MacKeyMapping, MacKeyboardLayout, MacModifierTarget, ModifierMappingPolicy, WinScancode,
};
pub use input::{KeyState, ModifierFlags, MouseButton, NormalizedCoord, ReliableInputEvent};
pub use nndesk_domain::{
    AudioDeviceBrief, MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalSessionInfo, VirtualDisplayMode,
};
