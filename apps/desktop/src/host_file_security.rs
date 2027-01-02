//! 桌面内嵌被控端文件访问安全边界守卫薄门面，单一真值实现已收口至 `nndesk-agent`。
//!
//! @author kongweiguang

pub use nndesk_agent::host_file_security::{
    build_desktop_file_access_guard, create_desktop_power_and_viewport_control,
    map_auth_to_file_trust,
};
