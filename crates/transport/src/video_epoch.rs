//! 复用主连接时在新 GoP 前携带代次，迟到旧流仍保留原编号。
//!
//! 约束：16 位线缆 `route_epoch` 严禁编码为 `0`（`0` 保留作未协商/非法值）；
//! 超过 `u16::MAX` 时按 `u16::MAX -> 1` 回绕，与 `VideoDeliveryFeedback` 协议契约完全一致。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicU64, Ordering};

use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
pub(crate) use nndesk_protocol::frame::video_wire_epoch as to_wire_epoch;

pub(crate) const STREAM_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 以非零 16 位代次的半环顺序恢复内部单调代际，拒绝迟到旧流。
///
/// 同步 CAS 保证两条认证连接并发接收前导时不会倒退；旧对端以 1 表示首次切换。
pub(crate) fn advance_received_generation(
    limit: &AtomicU64,
    wire: u16,
    legacy_mapping: bool,
) -> Option<u64> {
    loop {
        let current = limit.load(Ordering::Acquire);
        let next =
            nndesk_protocol::frame::video_generation_from_prefix(current, wire, legacy_mapping)?;
        if next == current {
            return Some(current);
        }
        match limit.compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(next),
            Err(_) => continue,
        }
    }
}

/// 非法 codec 位置上的哨兵保证前导块与合法业务帧头互斥；仅编码非零 16 位线缆代次。
pub(crate) fn prefix(epoch: u64) -> [u8; VIDEO_FRAME_HEADER_SIZE] {
    nndesk_protocol::frame::video_epoch_prefix(
        std::num::NonZeroU16::new(to_wire_epoch(epoch)).expect("线缆代次从一开始"),
    )
}

/// 只接受对齐的完整前导块，直接使用线缆代次，不能再次映射。
pub(crate) fn decode(bytes: &[u8; VIDEO_FRAME_HEADER_SIZE]) -> Option<u64> {
    nndesk_protocol::frame::decode_video_epoch_prefix(bytes).map(u64::from)
}

#[cfg(test)]
#[path = "../tests/unit/video_epoch.rs"]
mod tests;
