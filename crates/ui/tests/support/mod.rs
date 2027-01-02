//! 集成测试共享夹具与内存桥接实现（自 `src/bridge_memory*.rs` 迁出，避免测试桩混入生产库）。
//!
//! @author kongweiguang

pub mod fixtures;
pub mod lan_fault_bridge;
pub mod memory_bridge;

pub use memory_bridge::InMemoryUiBridge;
