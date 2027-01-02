//! Plane 2 接收端多屏交付反馈聚合器（VideoDeliveryFeedbackTracker）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::atomic::AtomicU64,
    time::{Duration, Instant},
};

use crate::{
    video_delivery_feedback::{
        DeliveryFeedbackSample, to_wire_epoch,
    },
    video_incoming_queue::MAX_TRACKED_DISPLAYS,
};

/// 接收端单屏累计接收字节与历时状态。
#[derive(Clone, Debug)]
pub(crate) struct DisplayRxAccumulator {
    pub(crate) generation: u64,
    pub(crate) incarnation: u64,
    pub(crate) latest_keyframe_stream: Option<u64>,
    pub(crate) last_frame_at: Option<Instant>,
    pub(crate) route_epoch: u16,
    pub(crate) latest_frame_seq: u64,
    pub(crate) received_wire_bytes: u64,
    pub(crate) started_at: Instant,
    pub(crate) last_emit_at: Option<Instant>,
    pub(crate) last_emitted_seq: u64,
    pub(crate) last_emitted_bytes: u64,
}

/// 接收端多屏交付反馈聚合器：按 `(display_id, route_epoch)` 累计实际收到的完整线缆字节数并周期发包。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackTracker {
    pub(crate) displays: HashMap<u16, DisplayRxAccumulator>,
    next_incarnation: u64,
}

impl VideoDeliveryFeedbackTracker {
    /// 创建空的接收端交付反馈追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按规范非零线缆代次半环顺序推进接收代际，拒绝迟到旧流。
    pub(crate) fn accept_prefix(&mut self, limit: &AtomicU64, wire_epoch: u16) -> Option<u64> {
        crate::video_epoch::advance_received_generation(limit, wire_epoch)
    }

    /// 返回当前内部代际对应的规范非零线缆代次（初始路径为 `1`，首次切换从 `2` 开始）。
    pub(crate) fn wire_epoch(&self, generation: u64) -> u16 {
        to_wire_epoch(generation)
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
            let generation = u64::from(route_epoch - 1);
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

