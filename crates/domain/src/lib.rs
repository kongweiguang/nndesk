//! NNDesk 领域层：纯领域模型、显式状态机、不变量与安全规则，零运行态/I/O/平台依赖。
//!
//! @author kongweiguang

pub mod device;
pub mod error;
pub mod security;
pub mod session;
pub mod stream;
pub mod terminal;
pub mod transfer;

pub use device::{
    Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus, EndpointIdentity,
    MAX_QUICK_LAUNCH_APPS, MAX_QUICK_LAUNCH_PRESETS, MacAddress, QuickLaunchApp, QuickLaunchPreset,
    WakeOnLanConfig,
};
pub use error::{DomainError, DomainErrorCode};
pub use security::{
    AccessDecision, AccessPolicy, BruteForceGuard, BruteForceRecord, PinRotationPolicy,
    TemporaryPin, TrustRecord,
};
pub use session::{RemoteSession, SessionGeneration, SessionId, SessionPhase, SessionTransition};
pub use stream::{
    AccessMode, AudioDeviceBrief, ChromaSubsampling, ColorDepth, CursorMode,
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS,
    MIN_STREAM_BITRATE_KBPS, PrivacyScreenMode, QualityPreset, StreamProfile, TelemetrySnapshot,
    TransportPathKind, VideoCodecKind, VirtualDisplayMode,
};
pub use terminal::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS, MIN_TERMINAL_COLS,
    MIN_TERMINAL_ROWS, TerminalSessionInfo, validate_terminal_dimensions,
};
pub use transfer::{
    DEFAULT_TRANSFER_CHUNK_SIZE, MAX_TRANSFER_CHUNK_SIZE, PortForwardDirection, PortMappingRule,
    PortProtocol, TransferDirection, TransferId, TransferState, TransferTask, TransferTaskSpec,
};
