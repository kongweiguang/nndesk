//! `nndesk-proto` 统一集成测试入口（单二进制：领域不变量 + 线缆契约 + 黄金字节向量 + 状态机回归）。
//!
//! 设计原因：将原 `nndesk-domain/tests`（12 套件）与 `nndesk-protocol/tests`（10 独特套件，
//! 剔除已由黄金向量覆盖的 `video_epoch.rs`）全部收口至 `nndesk-proto/tests/it.rs`，
//! 消除重复编译链接与门面测试二进制（`domain`/`protocol` `it_bins` 归零）。
//!
//! @author kongweiguang

mod domain_suite;
mod protocol_suite;
mod suite;
