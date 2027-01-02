//! NNDesk 线缆协议层 Wave 1 兼容门面（全量重导出自 `nndesk-proto::protocol`）。
//!
//! 设计原因：Wave 1 期间兄弟分支仍大量引用 `nndesk_protocol::*`，
//! 保留本薄门面以实现零导入破坏合流，待 Wave 2 全仓迁至 `nndesk-proto` 后整体下线。
//!
//! @author kongweiguang

#![deny(clippy::unwrap_used, clippy::expect_used)]

pub use nndesk_proto::domain::{
    AudioDeviceBrief, CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation,
    LinkDiagReport, MAX_PERSISTENT_TERMINAL_SESSIONS, NatTopologyKind, PeerNetEnvSnapshot,
    TerminalSessionInfo, VirtualDisplayMode,
};
pub use nndesk_proto::protocol::*;
