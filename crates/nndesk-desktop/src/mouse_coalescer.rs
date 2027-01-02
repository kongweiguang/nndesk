//! 主控端零跳鼠标直发快路径与零积压合并器（已下沉至零 UI 依赖的 `nndesk-client-runtime`，P4）。
//!
//! @author kongweiguang

pub use nndesk_client_runtime::mouse_coalescer::{
    CoalescedMouseEvent, MouseMoveCoalescer, encode_mouse_datagram_stack,
    try_send_mouse_datagram_direct,
};
