//! 视频交付反馈的共享约束、路径身份与接收端逐屏累计。
//!
//! 设计约束（对应冻结架构第 3 节第 6 项）：
//! - 反馈缺失、过期、乱序、未协商或样本不足时，一律回退至保守常规单屏服务速率 `R_0`；
//! - `R_b` 受策略上限、拥塞窗口速率上限与多屏聚合分配上限共同钳位；
//! - 任何显示器重启、流代际/连接代际/`route_epoch` 变化，或 **native Iroh 活跃路径身份变化**
//!   （即使 sidecar `route_epoch` 未递增），均立即失效旧 `R_b` 与历史采样窗口。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use iroh::endpoint::PathId;
use nndesk_protocol::DatagramPacket;

pub(crate) use crate::video_epoch::to_wire_epoch;
use crate::video_incoming_queue::MAX_TRACKED_DISPLAYS;

/// 接收端交付反馈过期门限（600ms）：超过该时长未收到有效样本即退回保守 `R_0`。
pub const DELIVERY_FEEDBACK_STALE_TIMEOUT: Duration = Duration::from_millis(600);
/// 接收端发送交付反馈的默认节流周期（100ms），兼顾反馈实时性与 Datagram 开销。
pub const DELIVERY_FEEDBACK_EMIT_INTERVAL: Duration = Duration::from_millis(100);
/// 有效交付速率估算窗口的最短接收端历时（40ms），过滤微秒突发包导致的虚高尖峰。
pub const DELIVERY_FEEDBACK_MIN_ELAPSED_US: u64 = 40_000;
/// 有效交付速率估算窗口的最少新增线缆字节数（4 KiB），防止极小保活帧误推高 `R_b`。
pub const DELIVERY_FEEDBACK_MIN_BYTES: u64 = 4_096;
/// 接收端实测交付速率的保守安全系数（0.85），为 TCP/QUIC 重传与协议头抖动留出余量。
const SAFETY_FACTOR_NUM: u128 = 85;
const SAFETY_FACTOR_DEN: u128 = 100;

/// 为交付估算和发送计时统一预留传输余量。用宽整数保留原有的向下取整顺序。
pub(crate) fn with_delivery_margin(value: u128) -> u128 {
    value * SAFETY_FACTOR_NUM / SAFETY_FACTOR_DEN
}

/// 用于标识交付反馈有效域的完整路径身份。
///
/// 除 `route_epoch` 与 `display_id` 外，显式包含 `connection_generation`、`stream_incarnation`
/// 与 `native_path_id`（例如 Iroh `PathId` 底层数值），确保底层物理网卡切换或重连即使未递增
/// `route_epoch` 也能立即失效旧 `R_b` 与旧采样基线。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryPathIdentity {
    pub route_epoch: u16,
    pub connection_generation: u64,
    pub stream_incarnation: u64,
    pub native_path_id: Option<PathId>,
    pub display_id: u16,
}

/// 单条解码并校验后的视频接收端交付反馈样本。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryFeedbackSample {
    pub route_epoch: u16,
    pub display_id: u16,
    pub latest_frame_seq: u64,
    pub received_wire_bytes: u64,
    pub receiver_elapsed_us: u64,
}

impl DeliveryFeedbackSample {
    /// 转换为精确 29 字节大端线缆 Datagram；若 `route_epoch == 0` 则返回 `None`。
    pub fn into_datagram(self) -> Option<DatagramPacket> {
        (self.route_epoch > 0).then_some(DatagramPacket::VideoDeliveryFeedback {
            route_epoch: self.route_epoch,
            display_id: self.display_id,
            latest_frame_seq: self.latest_frame_seq,
            received_wire_bytes: self.received_wire_bytes,
            receiver_elapsed_us: self.receiver_elapsed_us,
        })
    }

    /// 从 `DatagramPacket::VideoDeliveryFeedback` 提取反馈样本并拒绝 `route_epoch == 0`。
    pub fn from_datagram(packet: &DatagramPacket) -> Option<Self> {
        match packet {
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch,
                display_id,
                latest_frame_seq,
                received_wire_bytes,
                receiver_elapsed_us,
            } if *route_epoch > 0 => Some(Self {
                route_epoch: *route_epoch,
                display_id: *display_id,
                latest_frame_seq: *latest_frame_seq,
                received_wire_bytes: *received_wire_bytes,
                receiver_elapsed_us: *receiver_elapsed_us,
            }),
            _ => None,
        }
    }
}

/// 约束单屏突发服务速率 `R_b` 的多源上限包（全部单位：字节/秒）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryRateBounds {
    /// 保守常规单屏服务速率 `R_0`。
    pub r0_bps: u64,
    /// 当前策略上限（如 Relay cap / Direct cap）。
    pub policy_cap_bps: u64,
    /// 当前拥塞窗口速率估算上限（`cwnd / srtt`）。
    pub cwnd_cap_bps: Option<u64>,
    /// 多屏聚合分配约束的单屏上限。
    pub aggregate_display_cap_bps: Option<u64>,
}

impl DeliveryRateBounds {
    /// 计算 `R_b` 允许的联合硬上限。
    pub fn effective_upper_bound_bps(&self) -> u64 {
        let mut cap = self.policy_cap_bps.max(1);
        if let Some(cwnd) = self.cwnd_cap_bps {
            cap = cap.min(cwnd.max(1));
        }
        if let Some(agg) = self.aggregate_display_cap_bps {
            cap = cap.min(agg.max(1));
        }
        cap.max(1)
    }
}

/// 接收端单屏累计接收字节与历时状态。
#[derive(Clone, Debug)]
struct DisplayRxAccumulator {
    generation: u64,
    incarnation: u64,
    latest_keyframe_stream: Option<u64>,
    last_frame_at: Option<Instant>,
    route_epoch: u16,
    latest_frame_seq: u64,
    received_wire_bytes: u64,
    started_at: Instant,
    last_emit_at: Option<Instant>,
    last_elapsed_us: Option<u64>,
    last_emitted_seq: u64,
    last_emitted_bytes: u64,
}

/// 接收端多屏交付反馈聚合器：按 `(display_id, route_epoch)` 累计实际收到的完整线缆字节数并周期发包。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackTracker {
    displays: HashMap<u16, DisplayRxAccumulator>,
    next_incarnation: u64,
    legacy_wire_mapping: bool,
}

impl VideoDeliveryFeedbackTracker {
    /// 创建空的接收端交付反馈追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 接受旧对端的首个代次 1 前导，同时保持后续回绕与内部代际单调。
    pub(crate) fn accept_prefix(&mut self, limit: &AtomicU64, wire_epoch: u16) -> Option<u64> {
        if limit.load(Ordering::Acquire) == 0 && wire_epoch == 1 {
            self.legacy_wire_mapping = true;
        }
        crate::video_epoch::advance_received_generation(limit, wire_epoch, self.legacy_wire_mapping)
    }

    /// 反馈沿用对端的线缆映射，避免新旧实现对同一路径使用不同的代次。
    pub(crate) fn wire_epoch(&self, generation: u64) -> u16 {
        if self.legacy_wire_mapping && generation > 0 {
            to_wire_epoch(generation - 1)
        } else {
            to_wire_epoch(generation)
        }
    }

    /// 为读取中的帧绑定有界显示槽和单调生命期，返回需要同步清理的旧显示槽。
    pub(crate) fn prepare_display(
        &mut self,
        generation: u64,
        display_id: u16,
        now: Instant,
    ) -> (u64, bool, Option<u16>) {
        if let Some(existing) = self.displays.get(&display_id)
            && existing.generation == generation
        {
            return (existing.incarnation, false, None);
        }
        let victim = if !self.displays.contains_key(&display_id)
            && self.displays.len() >= MAX_TRACKED_DISPLAYS
        {
            self.displays
                .iter()
                .min_by_key(|(id, acc)| (acc.last_frame_at, **id))
                .map(|(id, _)| *id)
        } else {
            None
        };
        if let Some(victim) = victim {
            self.reset_display(victim);
        }
        self.next_incarnation = self.next_incarnation.saturating_add(1);
        let incarnation = self.next_incarnation;
        let route_epoch = self.wire_epoch(generation);
        self.displays.insert(
            display_id,
            DisplayRxAccumulator {
                generation,
                incarnation,
                latest_keyframe_stream: None,
                last_frame_at: None,
                route_epoch,
                latest_frame_seq: 0,
                received_wire_bytes: 0,
                started_at: now,
                last_emit_at: None,
                last_elapsed_us: None,
                last_emitted_seq: 0,
                last_emitted_bytes: 0,
            },
        );
        (incarnation, true, victim)
    }

    /// 校验载荷读取期间显示槽和流是否仍有效，避免迟到帧污染新生命周期的反馈。
    pub(crate) fn accept_stream_frame(
        &mut self,
        display_id: u16,
        generation: u64,
        incarnation: u64,
        stream_id: u64,
        keyframe: bool,
        now: Instant,
    ) -> bool {
        let Some(acc) = self.displays.get_mut(&display_id) else {
            return false;
        };
        if acc.generation != generation || acc.incarnation != incarnation {
            return false;
        }
        if acc
            .latest_keyframe_stream
            .is_some_and(|latest| stream_id < latest)
        {
            return false;
        }
        if keyframe {
            acc.latest_keyframe_stream = Some(stream_id);
            // 发送端需要确切的关键帧序号。只让当前屏幕的这次确认绕过增量帧节流。
            acc.last_emit_at = None;
        }
        acc.last_frame_at = Some(now);
        true
    }

    /// 记录一帧已完整接收的视频帧及其线缆总字节数（帧头 + 载荷）。
    ///
    /// 若 `route_epoch` 发生变化（包括 `u16::MAX -> 1` 回绕），自动重置该屏累计器，
    /// 避免跨代次混算字节速率。
    pub fn record_received_frame(
        &mut self,
        route_epoch: u16,
        display_id: u16,
        frame_seq: u64,
        wire_bytes: usize,
        now: Instant,
    ) {
        if route_epoch == 0 {
            return;
        }
        if self
            .displays
            .get(&display_id)
            .is_none_or(|entry| entry.route_epoch != route_epoch)
        {
            let generation = if self.legacy_wire_mapping {
                u64::from(route_epoch)
            } else {
                u64::from(route_epoch - 1)
            };
            self.prepare_display(generation, display_id, now);
        }
        if let Some(entry) = self.displays.get_mut(&display_id) {
            entry.latest_frame_seq = entry.latest_frame_seq.max(frame_seq);
            entry.received_wire_bytes = entry.received_wire_bytes.saturating_add(wire_bytes as u64);
            entry.last_frame_at = Some(now);
        }
    }

    /// 清空指定屏幕（或全部屏幕）的接收累计状态。
    pub fn reset_display(&mut self, display_id: u16) {
        self.displays.remove(&display_id);
    }

    /// 在启用且满足节流周期、确有新增字节时，产出需要发送的 `DeliveryFeedbackSample` 列表。
    pub fn poll_ready_samples(
        &mut self,
        enabled: bool,
        emit_interval: Duration,
        now: Instant,
    ) -> Vec<DeliveryFeedbackSample> {
        if !enabled {
            return Vec::new();
        }
        let mut ready = Vec::new();
        for (&display_id, acc) in &mut self.displays {
            if acc.route_epoch == 0 {
                continue;
            }
            let has_new = acc.latest_frame_seq > acc.last_emitted_seq
                || acc.received_wire_bytes > acc.last_emitted_bytes;
            if !has_new {
                continue;
            }
            let due = acc
                .last_emit_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= emit_interval);
            if !due {
                continue;
            }
            let elapsed_us = now
                .saturating_duration_since(acc.started_at)
                .as_micros()
                .min(u64::MAX as u128) as u64;
            // 同一微秒内到达的相邻关键帧也必须通过发送端的时间单调性检查。
            let elapsed_us =
                elapsed_us.max(acc.last_elapsed_us.map_or(0, |prev| prev.saturating_add(1)));
            acc.last_elapsed_us = Some(elapsed_us);
            acc.last_emit_at = Some(now);
            acc.last_emitted_seq = acc.latest_frame_seq;
            acc.last_emitted_bytes = acc.received_wire_bytes;
            ready.push(DeliveryFeedbackSample {
                route_epoch: acc.route_epoch,
                display_id,
                latest_frame_seq: acc.latest_frame_seq,
                received_wire_bytes: acc.received_wire_bytes,
                receiver_elapsed_us: elapsed_us,
            });
        }
        ready
    }
}

#[cfg(test)]
#[path = "../tests/unit/video_delivery_feedback.rs"]
mod tests;
