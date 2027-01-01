//! 主控端 Plane 2 按 `display_id` 独立的线缆帧序号缺口跟踪器。
//!
//! 设计原因：单连接多屏分窗（`SubscribeDisplay`）时，被控端主屏泵与每块副屏泵各自维护独立的
//! `frame_seq` 递增序列（见 `host_pumps_subordinate.rs` 的独立 `wire_seq`），并与 `@transport-net`
//! 按 `display_id` 分槽的 GoP / IDR 隔离对齐。旧实现用全局单个 `last_wire_seq` 交错比对两条独立序列，
//! 主副屏帧交替到达即被误判为「序号缺口」，把全部解码门禁打成 `awaiting_idr` 并引发 IDR 风暴。
//! 本跟踪器按屏分槽，缺口只归属到发生缺口的那块屏幕。
//!
//! @author kongweiguang

use std::collections::HashMap;

/// 单次观测结果：是否在该屏的序列内检测到真实丢帧缺口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireSeqObservation {
    /// 该屏首帧或流重置后的首帧，仅建立基线。
    Baseline,
    /// 序号严格连续（`prev + 1`）。
    Contiguous,
    /// 序号向前跳跃，中间至少丢失一帧。
    Gap {
        /// 丢失的帧数（`seq - prev - 1`）。
        missing: u64,
    },
    /// 关键帧序号回退或重复（被控端编码泵重建），合法重锚基线且不判缺口。
    Rewound,
    /// 非关键帧迟到乱序或重复（`seq <= prev && !is_keyframe`），保留原水位且不判缺口。
    OutOfOrder,
}

impl WireSeqObservation {
    /// 是否需要把对应屏幕的恢复门禁标记为线缆缺口。
    pub const fn is_gap(self) -> bool {
        matches!(self, Self::Gap { .. })
    }

    /// 是否属于应丢弃且不回退基线的迟到乱序/重复非关键帧。
    pub const fn is_out_of_order(self) -> bool {
        matches!(self, Self::OutOfOrder)
    }
}

/// 按 `display_id` 分槽的线缆帧序号跟踪器（纯内存状态，不持有任何 I/O 句柄）。
#[derive(Debug, Default, Clone)]
pub struct DisplayWireSeqTracker {
    last_seq: HashMap<u16, u64>,
}

impl DisplayWireSeqTracker {
    /// 创建空跟踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 观测指定屏幕的一帧线缆序号（保留向后兼容签名，默认按允许重锚处理）。
    ///
    /// 新调用方应优先使用 [`Self::observe_frame`] 并传入真实 `is_keyframe` 标志，
    /// 以防止迟到乱序非关键帧回写 `last_seq` 引发下一帧假缺口与 IDR 风暴。
    pub fn observe(&mut self, display_id: u16, frame_seq: u64) -> WireSeqObservation {
        self.observe_frame(display_id, frame_seq, true)
    }

    /// 观测指定屏幕的一帧线缆序号并结合关键帧标志决定是否允许重锚基线。
    ///
    /// 设计约束（M2.4 同源修复）：
    /// - 迟到乱序或重复的非关键帧（`frame_seq <= prev && !is_keyframe`）绝不覆写 `last_seq`，
    ///   防止下一正常帧 `prev + 1` 被误判为 `Gap` 并误触 IDR 请求；
    /// - 仅真关键帧回退（被控端编码泵重建回 1）才重锚 `last_seq`。
    pub fn observe_frame(
        &mut self,
        display_id: u16,
        frame_seq: u64,
        is_keyframe: bool,
    ) -> WireSeqObservation {
        match self.last_seq.get(&display_id).copied() {
            None => {
                self.last_seq.insert(display_id, frame_seq);
                WireSeqObservation::Baseline
            }
            Some(prev) if frame_seq == prev.saturating_add(1) => {
                self.last_seq.insert(display_id, frame_seq);
                WireSeqObservation::Contiguous
            }
            Some(prev) if frame_seq > prev => {
                self.last_seq.insert(display_id, frame_seq);
                WireSeqObservation::Gap {
                    missing: frame_seq - prev - 1,
                }
            }
            Some(_) if is_keyframe => {
                self.last_seq.insert(display_id, frame_seq);
                WireSeqObservation::Rewound
            }
            Some(_) => WireSeqObservation::OutOfOrder,
        }
    }

    /// 某屏收到 `StreamReset` 或被退订时清理其基线，下一帧重新建立基线而不误判缺口。
    pub fn reset_display(&mut self, display_id: u16) {
        self.last_seq.remove(&display_id);
    }

    /// 整体重置（会话代际切换 / 全局 Plane 2 重置）。
    pub fn clear(&mut self) {
        self.last_seq.clear();
    }

    /// 返回某屏最近一次观测到的序号（供诊断与测试）。
    pub fn last_seq(&self, display_id: u16) -> Option<u64> {
        self.last_seq.get(&display_id).copied()
    }
}
