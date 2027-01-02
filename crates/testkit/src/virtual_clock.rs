//! 可控微秒级虚拟时钟（`VirtualClock`），消除测试中的真实 `sleep` 与时间抖动。
//!
//! 设计原因：网络重传、ABR 周期、静帧补帧与重连退避均依赖单调时间；
//! 共享 `Arc<AtomicU64>` 实现的虚拟时钟无需锁、跨线程安全、支持任意倍速快进，
//! 使原本需要数秒的超时测试在微秒级确定性完成。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// 虚拟时钟上的单调时间戳（微秒）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct VirtualInstant(pub u64);

impl VirtualInstant {
    /// 计算当前时间戳相对更早时间戳的耗时（下溢钳制为 `Duration::ZERO`）。
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }

    /// 前移指定时长（饱和防止溢出）。
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta = u64::try_from(duration.as_micros()).ok()?;
        self.0.checked_add(delta).map(Self)
    }
}

/// 线程安全、可克隆共享的确定性虚拟时钟。
#[derive(Clone, Debug)]
pub struct VirtualClock {
    now_us: Arc<AtomicU64>,
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClock {
    /// 创建起点为 `0 µs` 的虚拟时钟。
    pub fn new() -> Self {
        Self {
            now_us: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 从指定微秒起点创建虚拟时钟。
    pub fn starting_at_us(start_us: u64) -> Self {
        Self {
            now_us: Arc::new(AtomicU64::new(start_us)),
        }
    }

    /// 获取当前虚拟微秒时间戳。
    pub fn now_us(&self) -> u64 {
        self.now_us.load(Ordering::Acquire)
    }

    /// 获取当前虚拟毫秒时间戳。
    pub fn now_ms(&self) -> u64 {
        self.now_us() / 1_000
    }

    /// 获取当前 `VirtualInstant` 快照。
    pub fn now(&self) -> VirtualInstant {
        VirtualInstant(self.now_us())
    }

    /// 将虚拟时钟向前推进指定时长，并返回推进后的新时间戳。
    pub fn advance(&self, duration: Duration) -> VirtualInstant {
        let delta = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        let prev = self.now_us.fetch_add(delta, Ordering::AcqRel);
        VirtualInstant(prev.saturating_add(delta))
    }

    /// 按微秒数直接推进虚拟时钟。
    pub fn advance_us(&self, delta_us: u64) -> u64 {
        self.now_us
            .fetch_add(delta_us, Ordering::AcqRel)
            .saturating_add(delta_us)
    }

    /// 按毫秒数直接推进虚拟时钟。
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.advance_us(delta_ms.saturating_mul(1_000))
    }

    /// 计算自 `mark` 以来经过的虚拟时长。
    pub fn elapsed_since(&self, mark: VirtualInstant) -> Duration {
        self.now().saturating_duration_since(mark)
    }
}
