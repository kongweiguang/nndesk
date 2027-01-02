//! NNDesk 领域层 Wave 1 兼容门面（全量重导出自 `nndesk-proto::domain`）。
//!
//! 设计原因：Wave 1 期间兄弟分支仍大量引用 `nndesk_domain::*`，
//! 保留本薄门面以实现零导入破坏合流，待 Wave 2 全仓迁至 `nndesk-proto` 后整体下线。
//!
//! @author kongweiguang

#![deny(clippy::unwrap_used, clippy::expect_used)]

pub use nndesk_proto::domain::*;
