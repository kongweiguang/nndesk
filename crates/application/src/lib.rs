//! NNDesk 应用层：全部出站端口 Trait、共享异步任务执行器、有界关闭截止时间与核心用例编排器。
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
    AssistAuthMode, DefaultHostAuthVerifier, HostAuthVerifier, HostSessionConfig,
    HostSessionOrchestrator, HostSessionRecord, negotiate_stream_parameters,
    resolve_h264_profile_hint,
};
pub use nndesk_protocol::{
    AuthMethod, AuthProof, BulkChannelKind, BulkFrame, ClipboardPayload, CodecCapabilities,
    ControlMessage, CursorShapeUpdate, DisplayDescriptor, DisplayModeDescriptor, FileBrowserFrame,
    HostPlatformCapabilities, IdrReason, InstalledAppDescriptor, KeyState, MacKeyMapping,
    MacKeyboardLayout, MacModifierTarget, ModifierFlags, ModifierMappingPolicy, MouseButton,
    NormalizedCoord, ReliableInputEvent, RemoteFsEntry, RemoteFsEntryKind, RemotePowerAction,
    StreamNegotiation, SystemControlKind, WinScancode, hid,
};
pub use ports::update::{UpdatePhase, UpdateStatusSnapshot};
pub use tools::{FileTransferService, PortForwardService, SendBytesOptions};
pub use viewer::{ViewerConnectRequest, ViewerSessionOrchestrator, ViewerSessionSnapshot};
