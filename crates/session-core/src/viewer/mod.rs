//! 主控端（Viewer）会话编排模块导出。
//!
//! @author kongweiguang

pub mod handshake;
mod session_controls;
pub mod session_orchestrator;

pub use handshake::compute_auth_proof_digest;
pub use session_orchestrator::{
    OLD_TRANSPORT_MICRO_TIMEOUT, ViewerConnectOptions, ViewerConnectRequest,
    ViewerSessionOrchestrator, ViewerSessionSnapshot,
};
