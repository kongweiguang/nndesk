//! 桌面端自建服务器 HTTP 客户端重导出：统一复用 `nndesk_platform::cloud::server_client`，
//! 避免桌面端与系统服务宿主重复维护两套 API 协议实现。
//!
//! @author kongweiguang

pub use nndesk_platform::cloud::server_client::*;
