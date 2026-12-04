//! NNDesk 应用层：全部出站端口 Trait、共享异步任务执行器、有界关闭截止时间、纯 Rust 终端网格与核心用例编排器。
//!
//! 本层严禁依赖具体网络/媒体/存储/UI 适配器，供 `nndesk-ui`、`nndesk-desktop` 与 `nndesk-host` 面向契约协作。
//!
//! @author kongweiguang

pub mod directory;
pub mod error;
pub mod executor;
pub mod host;
pub mod ports;
pub mod tools;
pub mod viewer;

pub use directory::{DeviceDirectoryService, ShareTicket};
pub use error::AppError;
pub use executor::{ApplicationTaskExecutor, ShutdownDeadline, TaskHandle, TokioTaskExecutor};
pub use host::{
    AUTO_VIRTUAL_DISPLAY_SLOT, AssistAuthMode, ColorFormatArbitration, DefaultHostAuthVerifier,
    HostAuthVerifier, HostSessionConfig, HostSessionOrchestrator, HostSessionRecord,
    SessionVirtualDisplaySlots, apply_software_codec_clamp, negotiate_stream_for_display,
    negotiate_stream_parameters, resolve_color_and_hdr_exclusivity, resolve_h264_profile_hint,
};
pub use nndesk_domain::{
    AudioDeviceBrief, MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_PERSISTENT_TERMINAL_SESSIONS,
    MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS, TerminalSessionInfo, VirtualDisplayMode,
};
pub use nndesk_protocol::{
    AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload, CodecCapabilities,
    ControlMessage, CursorShapeUpdate, DisplayDescriptor, DisplayModeDescriptor, FileBrowserFrame,
    HostPlatformCapabilities, IdrReason, InstalledAppDescriptor, KeyState, MacKeyMapping,
    MacKeyboardLayout, MacModifierTarget, ModifierFlags, ModifierMappingPolicy, MouseButton,
    NormalizedCoord, PROTOCOL_VERSION, ReliableInputEvent, RemoteFsEntry, RemoteFsEntryKind,
    RemotePowerAction, RemoteTerminalFrame, StreamNegotiation, SystemControlKind, WinScancode,
    compute_frame_delay_ms, hid,
};
pub use ports::{
    audio::AudioEndpointPort,
    terminal::{PersistentTerminalPort, TerminalOutputChunk},
    update::{UpdatePhase, UpdateStatusSnapshot},
};
pub use tools::{
    DEFAULT_SCROLLBACK_LINES, FileTransferService, PortForwardService, SendBytesOptions,
    TerminalCell, TerminalCellFlags, TerminalColor, TerminalCursor, TerminalScreenGrid,
};
pub use viewer::{ViewerConnectRequest, ViewerSessionOrchestrator, ViewerSessionSnapshot};
