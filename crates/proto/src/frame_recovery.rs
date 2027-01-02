//! 跨端统一视频帧序号恢复状态机（`FrameRecoveryGate`），根治 B08 三端冻屏、花屏与误发 IDR 风暴。
//!
//! 设计原因：桌面端（`viewer_wire_seq.rs`）、移动端（`mobile#14`）与 Web 端（`web/media.js`）
//! 曾各自维护一份略有差异的序号跟踪逻辑，分别暴露出三类缺陷：
//! 1. 乱序或重复的非关键帧（P 帧）回退水位线 `last_seq`，使下一正常帧被误判为缺口并引发 IDR 风暴；
//! 2. 丢包断层后未冻结参考链继续喂给解码器，产生持续花屏（`mobile#14`）；
//! 3. WebRTC 乱序小 P 帧（如 101）反杀先发的分片大 IDR（100），以及编码泵重建回 1 后永久冻屏。
//!
//! 不变量约束：
//! - 每个 `display_id` 独立维护槽位，避免主屏与副屏帧交替到达时互相误判为缺口；
//! - `last_wire_seq` 只随“基线首帧 / 前向连续 / 前向缺口 / 真关键帧回退重锚”推进，迟到 P 帧绝不修改它；
//! - `LOSSLESS_STILL` 属于非参考补帧，绝不能解除 `awaiting_idr` 锁定，且在等待关键帧期间直接丢弃；
//! - 发生缺口或分片重组丢包后立即锁死 `awaiting_idr = true`，仅完整的真关键帧可以重新打开参考链。
//!
//! 取舍：采用 `BTreeMap<u16, DisplayRecoverySlot>` 管理多屏槽位（同时暴露无堆分配的单槽 `DisplayRecoverySlot`），
//! 既保证多屏分窗按屏隔离，又让 Web/Mobile 单屏热路径保持零堆分配。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

/// 单帧输入给恢复门禁的轻量元数据（零拷贝、栈上传递）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameGateInput {
    /// 线缆单调帧序号（每屏独立序列，允许被控端编码泵重建后回退到 1）。
    pub frame_seq: u64,
    /// 是否为完整可独立解码的真关键帧（IDR / intra-refresh 起点）。
    pub is_keyframe: bool,
    /// 是否为静止补帧（非参考 RGB24 Fast PNG）。
    pub is_lossless_still: bool,
}

impl FrameGateInput {
    /// 构造普通视频帧（H.264/HEVC/AV1 关键帧或 P 帧）输入。
    pub const fn video(frame_seq: u64, is_keyframe: bool) -> Self {
        Self {
            frame_seq,
            is_keyframe,
            is_lossless_still: false,
        }
    }

    /// 构造无损静帧补帧输入（协议禁止与 `KEY_FRAME` 同时置位）。
    pub const fn lossless_still(frame_seq: u64) -> Self {
        Self {
            frame_seq,
            is_keyframe: false,
            is_lossless_still: true,
        }
    }
}

/// 序号观测结果（与原桌面端 `WireSeqObservation` 语义保持严格一致）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireSeqObservation {
    /// 该屏首帧或流重置后的首帧，建立初始水位线。
    Baseline,
    /// 序号严格连续（`prev + 1`）。
    Contiguous,
    /// 序号向前跳跃，中间至少丢失一帧。
    Gap {
        /// 丢失帧数（`seq - prev - 1`）。
        missing: u64,
    },
    /// 真关键帧序号回退或重复（被控端编码泵重建），合法重锚水位线。
    Rewound,
    /// 非关键帧迟到乱序或重复（`seq <= prev && !is_keyframe`），保留原水位线。
    OutOfOrder,
}

impl WireSeqObservation {
    /// 是否检测到了真实的前向线缆丢帧缺口。
    pub const fn is_gap(self) -> bool {
        matches!(self, Self::Gap { .. })
    }

    /// 是否属于应丢弃且不回退基线的迟到/重复非关键帧。
    pub const fn is_out_of_order(self) -> bool {
        matches!(self, Self::OutOfOrder)
    }
}

/// 恢复门禁对单帧给出的统一裁决动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameGateAction {
    /// 放行送入解码器（若 `reanchored = true`，表示由关键帧重新锚定了新流或恢复了参考链）。
    Accept {
        observation: WireSeqObservation,
        reanchored: bool,
    },
    /// 丢弃迟到乱序、重复或缺失参考链的帧，无需重复触发 IDR 请求。
    Drop { observation: WireSeqObservation },
    /// 丢弃当前帧并锁定等待关键帧，调用方应向被控端发送一次 `RequestIdr`。
    DropAndRequestIdr { missing: u64 },
}

impl FrameGateAction {
    /// 是否允许把当前帧提交给解码器或静帧叠加器。
    pub const fn is_accepted(self) -> bool {
        matches!(self, Self::Accept { .. })
    }

    /// 是否需要调用方立即请求被控端发送关键帧（IDR）。
    pub const fn needs_idr(self) -> bool {
        matches!(self, Self::DropAndRequestIdr { .. })
    }
}

/// 单屏零堆分配恢复状态槽（供单屏 Web/Mobile 或多屏 `BTreeMap` 复用）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayRecoverySlot {
    last_wire_seq: Option<u64>,
    last_accepted_seq: Option<u64>,
    awaiting_idr: bool,
    idr_requested: bool,
    accepted_frames: u64,
    dropped_frames: u64,
    gap_events: u64,
    rewound_events: u64,
}

impl DisplayRecoverySlot {
    /// 创建处于初始等待首帧状态的空槽位。
    pub const fn new() -> Self {
        Self {
            last_wire_seq: None,
            last_accepted_seq: None,
            awaiting_idr: false,
            idr_requested: false,
            accepted_frames: 0,
            dropped_frames: 0,
            gap_events: 0,
            rewound_events: 0,
        }
    }

    /// 评估单帧并返回确定性裁决动作，严格遵循 B08 不变量。
    ///
    /// 关键顺序约束：
    /// 1. `LOSSLESS_STILL` 非参考补帧不推进视频 `last_wire_seq`，也不解除 `awaiting_idr`；
    /// 2. 真关键帧无论处于等待态、前向缺口态还是编码泵重启回退态，均可安全重锚并放行；
    /// 3. 迟到/重复 P 帧绝不回退 `last_wire_seq`，避免下一正常帧被误判缺口；
    /// 4. 前向缺口出现后立即置位 `awaiting_idr`，仅在尚未发过请求时返回 `DropAndRequestIdr`，防风暴。
    pub fn evaluate(&mut self, frame: FrameGateInput) -> FrameGateAction {
        if frame.is_lossless_still {
            if self.awaiting_idr || self.last_accepted_seq.is_none() {
                self.dropped_frames = self.dropped_frames.saturating_add(1);
                return FrameGateAction::Drop {
                    observation: WireSeqObservation::OutOfOrder,
                };
            }
            self.accepted_frames = self.accepted_frames.saturating_add(1);
            return FrameGateAction::Accept {
                observation: WireSeqObservation::Contiguous,
                reanchored: false,
            };
        }

        let observation = self.observe_wire_seq(frame.frame_seq, frame.is_keyframe);
        match observation {
            WireSeqObservation::Baseline => {
                if frame.is_keyframe {
                    self.accept_keyframe(frame.frame_seq, true);
                    FrameGateAction::Accept {
                        observation,
                        reanchored: true,
                    }
                } else {
                    self.lock_for_idr(0);
                    FrameGateAction::DropAndRequestIdr { missing: 0 }
                }
            }
            WireSeqObservation::Contiguous => {
                if frame.is_keyframe {
                    let was_waiting = self.awaiting_idr;
                    self.accept_keyframe(frame.frame_seq, false);
                    FrameGateAction::Accept {
                        observation,
                        reanchored: was_waiting,
                    }
                } else if self.awaiting_idr {
                    self.dropped_frames = self.dropped_frames.saturating_add(1);
                    FrameGateAction::Drop { observation }
                } else {
                    self.last_accepted_seq = Some(frame.frame_seq);
                    self.accepted_frames = self.accepted_frames.saturating_add(1);
                    FrameGateAction::Accept {
                        observation,
                        reanchored: false,
                    }
                }
            }
            WireSeqObservation::Gap { missing } => {
                self.gap_events = self.gap_events.saturating_add(1);
                if frame.is_keyframe {
                    self.accept_keyframe(frame.frame_seq, false);
                    FrameGateAction::Accept {
                        observation,
                        reanchored: true,
                    }
                } else {
                    let emit_request = !self.idr_requested;
                    self.lock_for_idr(missing);
                    if emit_request {
                        FrameGateAction::DropAndRequestIdr { missing }
                    } else {
                        FrameGateAction::Drop { observation }
                    }
                }
            }
            WireSeqObservation::Rewound => {
                self.rewound_events = self.rewound_events.saturating_add(1);
                self.accept_keyframe(frame.frame_seq, true);
                FrameGateAction::Accept {
                    observation,
                    reanchored: true,
                }
            }
            WireSeqObservation::OutOfOrder => {
                self.dropped_frames = self.dropped_frames.saturating_add(1);
                FrameGateAction::Drop { observation }
            }
        }
    }

    /// 仅执行序号水位线观测（兼容旧 `DisplayWireSeqTracker::observe_frame` 调用契约）。
    pub fn observe_wire_seq(&mut self, frame_seq: u64, is_keyframe: bool) -> WireSeqObservation {
        match self.last_wire_seq {
            None => {
                self.last_wire_seq = Some(frame_seq);
                WireSeqObservation::Baseline
            }
            Some(prev) if frame_seq == prev.saturating_add(1) => {
                self.last_wire_seq = Some(frame_seq);
                WireSeqObservation::Contiguous
            }
            Some(prev) if frame_seq > prev => {
                self.last_wire_seq = Some(frame_seq);
                WireSeqObservation::Gap {
                    missing: frame_seq - prev - 1,
                }
            }
            Some(_) if is_keyframe => {
                self.last_wire_seq = Some(frame_seq);
                WireSeqObservation::Rewound
            }
            Some(_) => WireSeqObservation::OutOfOrder,
        }
    }

    /// 当底层传输层报告分片重组丢包（如 WebRTC `take_dropped_for` > 0）时强制冻结参考链并请求 IDR。
    ///
    /// 返回 `true` 表示调用方应立即发出一帧 `RequestIdr`（已处于等待且已请求过时返回 `false` 防风暴）。
    pub fn on_reassembly_drop(&mut self, dropped_count: u64) -> bool {
        if dropped_count == 0 {
            return false;
        }
        self.gap_events = self.gap_events.saturating_add(1);
        let emit_request = !self.idr_requested;
        self.awaiting_idr = true;
        self.idr_requested = true;
        emit_request
    }

    /// 标记流发生重置或切换路由代次，允许下一帧重新建立基线。
    pub fn reset(&mut self) {
        self.last_wire_seq = None;
        self.last_accepted_seq = None;
        self.awaiting_idr = false;
        self.idr_requested = false;
    }

    /// 允许调用方在 IDR 请求超时后重新放开请求闸门，避免单次 `RequestIdr` 丢失导致永久冻屏。
    pub fn allow_retry_idr_request(&mut self) {
        if self.awaiting_idr {
            self.idr_requested = false;
        }
    }

    /// 当前是否锁定在等待真关键帧的状态。
    pub const fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 最近观测到的合法线缆水位线（不受迟到 P 帧影响）。
    pub const fn last_wire_seq(&self) -> Option<u64> {
        self.last_wire_seq
    }

    /// 最近真正放行送入解码器的视频帧序号。
    pub const fn last_accepted_seq(&self) -> Option<u64> {
        self.last_accepted_seq
    }

    /// 累计放行帧数。
    pub const fn accepted_frames(&self) -> u64 {
        self.accepted_frames
    }

    /// 累计丢弃帧数。
    pub const fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// 累计缺口事件数。
    pub const fn gap_events(&self) -> u64 {
        self.gap_events
    }

    /// 累计编码泵重启关键帧重锚次数。
    pub const fn rewound_events(&self) -> u64 {
        self.rewound_events
    }

    fn accept_keyframe(&mut self, frame_seq: u64, _reanchored_stream: bool) {
        self.last_wire_seq = Some(frame_seq);
        self.last_accepted_seq = Some(frame_seq);
        self.awaiting_idr = false;
        self.idr_requested = false;
        self.accepted_frames = self.accepted_frames.saturating_add(1);
    }

    fn lock_for_idr(&mut self, _missing: u64) {
        self.awaiting_idr = true;
        self.idr_requested = true;
        self.dropped_frames = self.dropped_frames.saturating_add(1);
    }
}

/// 按 `display_id` 隔离的多屏视频帧恢复门禁（Desktop / Mobile / Web 唯一真值源）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrameRecoveryGate {
    slots: BTreeMap<u16, DisplayRecoverySlot>,
}

impl FrameRecoveryGate {
    /// 创建空的多屏恢复门禁。
    pub const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
        }
    }

    /// 评估指定屏幕的一帧并返回统一裁决。
    pub fn evaluate(&mut self, display_id: u16, frame: FrameGateInput) -> FrameGateAction {
        self.slots.entry(display_id).or_default().evaluate(frame)
    }

    /// 仅更新并观测指定屏幕的线缆序号水位线（兼容旧 `DisplayWireSeqTracker` 语义）。
    pub fn observe_wire_seq(
        &mut self,
        display_id: u16,
        frame_seq: u64,
        is_keyframe: bool,
    ) -> WireSeqObservation {
        self.slots
            .entry(display_id)
            .or_default()
            .observe_wire_seq(frame_seq, is_keyframe)
    }

    /// 通知指定屏幕发生了分片重组丢包，返回是否需要发送 `RequestIdr`。
    pub fn on_reassembly_drop(&mut self, display_id: u16, dropped_count: u64) -> bool {
        self.slots
            .entry(display_id)
            .or_default()
            .on_reassembly_drop(dropped_count)
    }

    /// 某屏收到 `StreamReset` 或被退订时移除其状态槽位。
    pub fn reset_display(&mut self, display_id: u16) {
        self.slots.remove(&display_id);
    }

    /// 全局重置（会话代次切换或路由代次变更）。
    pub fn clear(&mut self) {
        self.slots.clear();
    }

    /// 获取指定屏幕的只读状态槽位（若尚未收到帧则返回 `None`）。
    pub fn slot(&self, display_id: u16) -> Option<&DisplayRecoverySlot> {
        self.slots.get(&display_id)
    }

    /// 查询指定屏幕最近观测的线缆序号。
    pub fn last_seq(&self, display_id: u16) -> Option<u64> {
        self.slots.get(&display_id).and_then(|s| s.last_wire_seq())
    }
}

/// 兼容旧桌面端命名的别名。
pub type DisplayWireSeqTracker = FrameRecoveryGate;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_order_p_frame_never_rewinds_watermark_or_triggers_idr_storm() {
        let mut gate = FrameRecoveryGate::new();
        assert!(
            gate.evaluate(0, FrameGateInput::video(100, true))
                .is_accepted()
        );
        assert!(
            gate.evaluate(0, FrameGateInput::video(101, false))
                .is_accepted()
        );
        // 迟到旧 P 帧 99 必须被丢弃且不改变 101 水位线
        let late = gate.evaluate(0, FrameGateInput::video(99, false));
        assert_eq!(
            late,
            FrameGateAction::Drop {
                observation: WireSeqObservation::OutOfOrder
            }
        );
        assert_eq!(gate.last_seq(0), Some(101));
        assert!(
            gate.evaluate(0, FrameGateInput::video(102, false))
                .is_accepted()
        );
    }

    #[test]
    fn gap_locks_until_keyframe_and_lossless_still_cannot_unlock() {
        let mut slot = DisplayRecoverySlot::new();
        assert!(slot.evaluate(FrameGateInput::video(1, true)).is_accepted());
        assert_eq!(
            slot.evaluate(FrameGateInput::video(4, false)),
            FrameGateAction::DropAndRequestIdr { missing: 2 }
        );
        // 重复缺口或后续 P 帧不会风暴重发 IDR
        assert_eq!(
            slot.evaluate(FrameGateInput::video(5, false)),
            FrameGateAction::Drop {
                observation: WireSeqObservation::Contiguous
            }
        );
        // 无损静帧补帧绝不能解除等待 IDR 锁，且不推进视频线缆水位线（仍停在 5）
        assert!(
            !slot
                .evaluate(FrameGateInput::lossless_still(6))
                .is_accepted()
        );
        assert!(slot.is_awaiting_idr());
        // 真关键帧 7 到达（相对视频水位线 5 跳过 6，故报告 Gap { missing: 1 }）并合法重锚解锁
        let recovered = slot.evaluate(FrameGateInput::video(7, true));
        assert_eq!(
            recovered,
            FrameGateAction::Accept {
                observation: WireSeqObservation::Gap { missing: 1 },
                reanchored: true
            }
        );
        assert!(!slot.is_awaiting_idr());
    }

    #[test]
    fn keyframe_rewind_reanchors_after_encoder_restart() {
        let mut slot = DisplayRecoverySlot::new();
        assert!(slot.evaluate(FrameGateInput::video(50, true)).is_accepted());
        assert!(
            slot.evaluate(FrameGateInput::video(51, false))
                .is_accepted()
        );
        let restarted = slot.evaluate(FrameGateInput::video(1, true));
        assert_eq!(
            restarted,
            FrameGateAction::Accept {
                observation: WireSeqObservation::Rewound,
                reanchored: true
            }
        );
        assert_eq!(slot.last_wire_seq(), Some(1));
        assert!(slot.evaluate(FrameGateInput::video(2, false)).is_accepted());
    }
}
