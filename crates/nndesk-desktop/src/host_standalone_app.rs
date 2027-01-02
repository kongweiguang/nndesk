//! 两个组合根共用 `nndesk-host-runtime` 的同一单应用窗口泵，彻底消除跨包 `#[path]` 后门。
//!
//! @author kongweiguang

pub(crate) use nndesk_host_runtime::session_pumps::app::*;
