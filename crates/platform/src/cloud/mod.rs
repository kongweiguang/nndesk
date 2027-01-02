//! 自建云端目录与账号同步 HTTP/JSON 客户端模块（供桌面端、系统服务宿主与移动端共同复用）。
//!
//! @author kongweiguang

pub mod server_client;
mod server_device_models;
mod server_errors;
mod server_health;

pub use server_client::*;
pub use server_errors::{ServerApiError, is_device_unbound_error};
