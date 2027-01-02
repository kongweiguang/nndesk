//! 视频路由代次前导与非零 16 位回绕门禁（`VideoEpochGate`）。
//!
//! 设计原因：多路径切流（中继 ↔ P2P 直连 / OOB Sidecar）复用同一视频接收端时，
//! 迟到旧路径上的流可能晚于新路径到达。若直接按流到达顺序提交解码器，旧帧会污染参考链甚至回退代次。
//!
//! 不变量约束：
//! - 线缆 `route_epoch` 严禁编码为 `0`（`0` 保留作未协商/非法值）；
//! - 内部从 0 开始的单调代际映射到 `1..=u16::MAX`，超过 `u16::MAX` 后严格按 `u16::MAX -> 1` 非零回绕；
//! - 采用半环距离（`<= u16::MAX / 2`）判定前向推进，杜绝迟到旧流把代次倒退；
//! - 全程无锁、无堆分配、零 `.unwrap()` / `.expect()`，可供桌面端、移动端、Web WASM 与传输层共用。
//!
//! @author kongweiguang

use std::{
    num::NonZeroU16,
    sync::atomic::{AtomicU64, Ordering},
};

pub use crate::protocol::frame::{
    VIDEO_FRAME_HEADER_SIZE, decode_video_epoch_prefix, video_epoch_prefix,
    video_generation_from_prefix, video_wire_epoch,
};

/// 内部流代际位掩码（低 48 位用于携带流编号，避免高位冲突）。
pub const STREAM_GENERATION_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 计算非零 16 位线缆 `route_epoch` 的下一个值，严格执行 `u16::MAX -> 1` 非零回绕。
///
/// 若输入为非法 `0`，返回 `1` 作为安全起点，防止未初始化状态污染线缆。
pub const fn next_wire_epoch(current: u16) -> u16 {
    if current == 0 || current == u16::MAX {
        1
    } else {
        current + 1
    }
}

/// 将任意内部代际安全封装为 `NonZeroU16` 线缆代次（零 panic）。
pub const fn to_nonzero_wire_epoch(generation: u64) -> NonZeroU16 {
    let raw = video_wire_epoch(generation);
    // 不变量：video_wire_epoch(generation) = (generation % 65535) + 1 恒在 1..=65535 之间。
    match NonZeroU16::new(raw) {
        Some(epoch) => epoch,
        None => NonZeroU16::MIN,
    }
}

/// 生成 28 字节 `NNDeskEpoch1` 路由前导块，保证永不触发 panic。
pub const fn encode_epoch_prefix(generation: u64) -> [u8; VIDEO_FRAME_HEADER_SIZE] {
    let epoch = to_nonzero_wire_epoch(generation);
    let mut bytes = [0xff; VIDEO_FRAME_HEADER_SIZE];
    let magic = b"NNDeskEpoch1";
    let mut i = 0;
    while i < 12 {
        bytes[i] = magic[i];
        i += 1;
    }
    let be = epoch.get().to_be_bytes();
    bytes[12] = be[0];
    bytes[13] = be[1];
    bytes
}

/// 通过 CAS 原子推进接收端单调代际，供多线程并发接收多条认证路径前导时复用。
pub fn advance_atomic_generation(limit: &AtomicU64, wire: u16) -> Option<u64> {
    loop {
        let current = limit.load(Ordering::Acquire);
        let next = video_generation_from_prefix(current, wire)?;
        if next == current {
            return Some(current);
        }
        if limit
            .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(next);
        }
    }
}

/// 单次代次推进裁决结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EpochAdvanceResult {
    /// 与当前活跃代次相同（同一条路由上的并发新流/新 GoP）。
    AcceptedCurrent { generation: u64, wire_epoch: u16 },
    /// 合法前向推进至新代次，调用方应重置旧流积压与参考链门禁。
    Advanced {
        previous_generation: u64,
        new_generation: u64,
        wire_epoch: u16,
    },
    /// 迟到旧代次或超出半环安全窗口，必须静默丢弃。
    RejectedStale {
        current_wire_epoch: u16,
        wire_epoch: u16,
    },
    /// 收到非法保留值 `0`。
    InvalidZero,
}

impl EpochAdvanceResult {
    /// 当前前导对应的流是否允许继续处理。
    pub const fn is_accepted(self) -> bool {
        matches!(self, Self::AcceptedCurrent { .. } | Self::Advanced { .. })
    }

    /// 是否发生了路由代次切换。
    pub const fn did_advance(self) -> bool {
        matches!(self, Self::Advanced { .. })
    }
}

/// 纯内存视频路由代次门禁（单线程/单会话状态机，适合 Web WASM 与原生接收环）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoEpochGate {
    current_generation: u64,
    accepted_advances: u64,
    rejected_stale: u64,
}

impl VideoEpochGate {
    /// 创建初始代际为 `0`（对应线缆 `route_epoch = 1`）的门禁。
    pub const fn new() -> Self {
        Self {
            current_generation: 0,
            accepted_advances: 0,
            rejected_stale: 0,
        }
    }

    /// 从已知内部代际初始化门禁（例如断线重连恢复时沿用）。
    pub const fn from_generation(current_generation: u64) -> Self {
        Self {
            current_generation,
            accepted_advances: 0,
            rejected_stale: 0,
        }
    }

    /// 尝试消费一个线缆 16 位非零 `route_epoch` 并裁决是否放行。
    pub fn observe_wire_epoch(&mut self, wire_epoch: u16) -> EpochAdvanceResult {
        if wire_epoch == 0 {
            self.rejected_stale = self.rejected_stale.saturating_add(1);
            return EpochAdvanceResult::InvalidZero;
        }
        let Some(next) = video_generation_from_prefix(self.current_generation, wire_epoch) else {
            self.rejected_stale = self.rejected_stale.saturating_add(1);
            return EpochAdvanceResult::RejectedStale {
                current_wire_epoch: self.current_wire_epoch(),
                wire_epoch,
            };
        };
        if next == self.current_generation {
            return EpochAdvanceResult::AcceptedCurrent {
                generation: next,
                wire_epoch,
            };
        }
        let previous = self.current_generation;
        self.current_generation = next;
        self.accepted_advances = self.accepted_advances.saturating_add(1);
        EpochAdvanceResult::Advanced {
            previous_generation: previous,
            new_generation: next,
            wire_epoch,
        }
    }

    /// 若 28 字节头部是合法的 `NNDeskEpoch1` 前导块，执行代次判定并返回 `Some(result)`；
    /// 否则返回 `None`，调用方应按普通 28 字节 `VideoFrameHeader` 继续解析。
    pub fn try_consume_prefix(
        &mut self,
        header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
    ) -> Option<EpochAdvanceResult> {
        let wire_epoch = decode_video_epoch_prefix(header_bytes)?;
        Some(self.observe_wire_epoch(wire_epoch))
    }

    /// 当前内部单调代际。
    pub const fn current_generation(&self) -> u64 {
        self.current_generation
    }

    /// 当前对应的非零 16 位线缆 `route_epoch`。
    pub const fn current_wire_epoch(&self) -> u16 {
        video_wire_epoch(self.current_generation)
    }

    /// 累计合法推进次数。
    pub const fn accepted_advances(&self) -> u64 {
        self.accepted_advances
    }

    /// 累计拒绝的迟到旧代次与非法 `0` 次数。
    pub const fn rejected_stale(&self) -> u64 {
        self.rejected_stale
    }

    /// 重置门禁到初始代际 `0`。
    pub fn reset(&mut self) {
        self.current_generation = 0;
        self.accepted_advances = 0;
        self.rejected_stale = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraparound_never_emits_zero_and_rejects_stale_epochs() {
        assert_eq!(next_wire_epoch(0), 1);
        assert_eq!(next_wire_epoch(1), 2);
        assert_eq!(next_wire_epoch(u16::MAX), 1);

        let mut gate = VideoEpochGate::from_generation(u64::from(u16::MAX) - 1);
        assert_eq!(gate.current_wire_epoch(), u16::MAX);
        assert_eq!(gate.observe_wire_epoch(0), EpochAdvanceResult::InvalidZero);
        assert!(gate.observe_wire_epoch(1).did_advance());
        assert_eq!(gate.current_wire_epoch(), 1);
        assert!(matches!(
            gate.observe_wire_epoch(u16::MAX),
            EpochAdvanceResult::RejectedStale { .. }
        ));
    }

    #[test]
    fn atomic_generation_advances_monotonically() {
        let limit = AtomicU64::new(0);
        assert_eq!(advance_atomic_generation(&limit, 0), None);
        assert_eq!(advance_atomic_generation(&limit, 1), Some(0));
        assert_eq!(advance_atomic_generation(&limit, 2), Some(1));
        assert_eq!(advance_atomic_generation(&limit, 1), None);
        assert_eq!(limit.load(Ordering::Acquire), 1);
    }
}
