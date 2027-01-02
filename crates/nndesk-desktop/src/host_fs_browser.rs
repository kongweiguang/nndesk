//! 桌面内嵌被控端 Plane 3 远端文件浏览器薄门面，单一真值实现已收口至 `nndesk-host-runtime`。
//!
//! @author kongweiguang

pub use nndesk_host_runtime::fs_browser::{
    create_directory_blocking, handle_file_browser_stream, handle_file_browser_stream_with_guard,
    list_directory_blocking, list_roots_blocking, reject_file_browser_request,
};
