//! 桌面内嵌被控端 Plane 3 流式文件下载发送薄门面，单一真值实现已收口至 `nndesk-host-runtime`。
//!
//! @author kongweiguang

pub use nndesk_host_runtime::file_transfer_io::{
    send_file_for_download_request, send_file_for_download_request_with_guard, send_file_reject,
};
