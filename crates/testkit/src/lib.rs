//! NNDesk 确定性仿真测试与零分配基准底座（`nndesk-testkit`）。
//!
//! 设计原因：消除各包 460 个独立测试二进制中 220+ 份手抄 Mock 海洋，统一提供：
//! - `CountingAllocator`：稳态零堆分配门禁与基准计数；
//! - `VirtualClock`：可控微秒级虚拟时钟（消除脆弱 `sleep` 与真实墙钟抖动）；
//! - `SimPeerPair`：可注入延迟、抖动、丢包、乱序与 2.6Mbps 窄带中继上限的双端确定性仿真链路；
//! - `fakes`：共享 `FakeCapturer` / `FakeEncoder` / `FakeDecoder` / `FakeInputInjector` / `FakeVirtualDisplay` 构建器；
//! - `fixtures`：常用领域/协议对象构建器。
//!
//! @author kongweiguang

#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod alloc_guard;
pub mod fakes;
pub mod fixtures;
pub mod sim_peer;
pub mod virtual_clock;

pub use alloc_guard::{
    AllocMetrics, CountingAllocator, alloc_bytes_total, alloc_calls_total, dealloc_calls_total,
    measure_allocs, reset_alloc_counters,
};
pub use fakes::{FakeCapturer, FakeDecoder, FakeEncoder, FakeInputInjector, FakeVirtualDisplay};
pub use sim_peer::{SimLinkProfile, SimPacketKind, SimPeerEnd, SimPeerPair, SimStats};
pub use virtual_clock::{VirtualClock, VirtualInstant};
