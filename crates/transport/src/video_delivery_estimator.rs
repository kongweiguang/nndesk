//! 发送端的路径失效、关键帧签收与交付速率估计。接收端计数和速率上下限见 video_delivery_feedback。
//! @author kongweiguang

use std::{sync::Arc, time::Instant};

use nndesk_protocol::{FEAT_VIDEO_DELIVERY_FEEDBACK, FEAT_VIDEO_KEYFRAME_RECEIPT};

use crate::video_delivery_feedback::{
    DELIVERY_FEEDBACK_MIN_BYTES, DELIVERY_FEEDBACK_MIN_ELAPSED_US, DELIVERY_FEEDBACK_STALE_TIMEOUT,
    DeliveryFeedbackSample, DeliveryPathIdentity, DeliveryRateBounds, with_delivery_margin,
};
use crate::video_delivery_timing::DeliveryTiming;
use crate::video_keyframe_receipt::KeyframeReceipt;

/// 每个屏幕只跟踪最新一张完整关键帧，旧 GoP 的回执不会解锁新流。
#[derive(Clone, Debug)]
struct PendingKeyframe {
    seq: u64,
    min_bytes: u64,
    frame_bytes: u64,
    sent: Instant,
    /// 关键帧发出后、确认前已写入的增量。只修正累计基线，绝不视作已交付。
    early_delta_bytes: u64,
    receipt: Arc<KeyframeReceipt>,
}

/// 独立使用估计器时由调用方提供有效样本。绑定实际发送槽后，必须先有本槽写入的帧。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FrameBoundary {
    #[default]
    Unbound,
    AwaitingWrite,
    From(u64),
}

/// 发送端单屏视频交付速率 `R_b` 估计器（纯内存状态机，支持确定性回归测试）。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackEstimator {
    enabled: bool,
    immediate_keyframes: bool,
    identity: Option<DeliveryPathIdentity>,
    frame_boundary: FrameBoundary,
    baseline: Option<DeliveryFeedbackSample>,
    estimated_rb_bps: Option<u64>,
    last_updated_at: Option<Instant>,
    latest: Option<DeliveryFeedbackSample>,
    /// 静置脉冲也有正常的线缆字节和回执，但跨越该序号的时间段不参与带宽估计。
    idle_through: Option<u64>,
    pending: Option<PendingKeyframe>,
    timing: DeliveryTiming,
}

impl VideoDeliveryFeedbackEstimator {
    /// 创建独立估计器，保留只传入路径和接收样本的调用方式。
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// 同屏重订可能复用路径与句柄。新发送任务必须从自己的第一帧重新建立基线。
    pub(crate) fn begin_sender(&mut self) {
        self.invalidate();
        self.identity = None;
        self.frame_boundary = FrameBoundary::AwaitingWrite;
    }

    /// 更新特征位协商状态；关闭时立即清空全部缓存样本与 `R_b` 回退至 `R_0`。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.set_delivery_features(if enabled {
            FEAT_VIDEO_DELIVERY_FEEDBACK
        } else {
            0
        });
    }

    /// 周期采样和逐关键帧回执分开协商；仅撤回逐帧能力时保留有效的速率样本。
    pub(crate) fn set_delivery_features(&mut self, common: u64) {
        let enabled = common & FEAT_VIDEO_DELIVERY_FEEDBACK != 0;
        let wait = enabled && common & FEAT_VIDEO_KEYFRAME_RECEIPT != 0;
        if self.enabled == enabled && self.immediate_keyframes == wait {
            return;
        }
        tracing::debug!(enabled, wait, "视频交付回执协商状态变化");
        self.enabled = enabled;
        self.immediate_keyframes = wait;
        if !enabled {
            self.invalidate();
        } else if let Some(pending) = &self.pending {
            pending.receipt.set_waiting(wait);
        }
    }

    /// 同步当前发送端路径身份；任意维度变化（含 native Iroh 路径身份变化）均立即失效旧 `R_b`。
    pub fn sync_identity(&mut self, identity: DeliveryPathIdentity) -> bool {
        if self.identity == Some(identity) {
            return false;
        }
        // 回执没有底层 PathId 和订阅实例号，不能用迟到的累计字节建立新路径的基线。
        if self.frame_boundary != FrameBoundary::Unbound {
            self.frame_boundary = FrameBoundary::AwaitingWrite;
        }
        self.invalidate();
        self.identity = Some(identity);
        true
    }

    /// 直连和中继都在首次实际写入前登记边界，排队中被丢弃的帧不参与。
    pub(crate) fn note_path_frame(&mut self, seq: u64) {
        if self.frame_boundary == FrameBoundary::AwaitingWrite {
            self.frame_boundary = FrameBoundary::From(seq);
        }
    }

    /// 主动失效当前 `R_b` 估值与基线样本（如显示器重启、流重建或路径切换）。
    pub fn invalidate(&mut self) {
        self.timing.reset(None);
        self.cancel_pending();
        self.latest = None;
        self.idle_through = None;
        self.baseline = None;
        self.estimated_rb_bps = None;
        self.last_updated_at = None;
    }

    /// 取消旧流的额外等待，发送端仍须按原速率估算在途字节，绝不伪造交付。
    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.receipt.set_waiting(false);
        }
    }

    /// 首图可能早于双边能力通知。写入前只记录当前路径的最新关键帧，累计字节不含代次前导。
    /// 登记本身不确认交付。只有协商完成后新收到的回执才能在 ingest 中生效，撤销或换路会清空。
    pub(crate) fn watch_keyframe(
        &mut self,
        seq: u64,
        bytes: usize,
        sent: Instant,
    ) -> Option<Arc<KeyframeReceipt>> {
        self.timing.reset(None);
        self.cancel_pending();
        if self.identity.is_none() || self.latest.is_some_and(|s| s.latest_frame_seq >= seq) {
            return None;
        }
        self.note_path_frame(seq);
        let min_bytes = self
            .latest
            .map_or(0, |s| s.received_wire_bytes)
            .checked_add(bytes as u64)?;
        let receipt = Arc::new(KeyframeReceipt::default());
        receipt.set_waiting(self.immediate_keyframes);
        self.pending = Some(PendingKeyframe {
            seq,
            min_bytes,
            frame_bytes: bytes as u64,
            sent,
            early_delta_bytes: 0,
            receipt: Arc::clone(&receipt),
        });
        Some(receipt)
    }

    /// 先行增量只累计字节。回执与发送争同一把锁，前后两种顺序的基线必须一致。
    pub(crate) fn note_delta(&mut self, seq: u64, bytes: usize, is_keepalive: bool, now: Instant) {
        self.note_path_frame(seq);
        if is_keepalive && self.enabled && self.identity.is_some() {
            self.idle_through = Some(seq);
        }
        if let Some(pending) = &mut self.pending {
            if seq > pending.seq {
                pending.early_delta_bytes = pending.early_delta_bytes.saturating_add(bytes as u64);
            }
        } else if self.enabled && self.identity.is_some() {
            self.timing.sent(seq, bytes, is_keepalive, now);
        }
    }

    /// 速率更新和关键帧签收是两件事。持有同一把锁时提取签收边沿，交由发送任务决定是否唤醒。
    pub(crate) fn ingest_and_check_receipt(
        &mut self,
        sample: DeliveryFeedbackSample,
        now: Instant,
    ) -> (bool, bool) {
        let waiting = self.pending.is_some();
        let updated = self.ingest(sample, now);
        (updated, waiting && self.pending.is_none())
    }

    /// 吸收一条接收端交付反馈样本。
    ///
    /// 返回 `true` 表示本次成功更新了有效 `R_b` 估值；首条基线样本、未启用、代际不匹配、
    /// 乱序倒退或窗口字节/时长不足时均返回 `false`。
    pub fn ingest(&mut self, sample: DeliveryFeedbackSample, now: Instant) -> bool {
        if self.latest.is_none() {
            tracing::debug!(
                enabled = self.enabled,
                seq = sample.latest_frame_seq,
                bytes = sample.received_wire_bytes,
                epoch = sample.route_epoch,
                "收到路径首份视频回执"
            );
        }
        if !self.enabled || sample.route_epoch == 0 {
            return false;
        }
        let Some(identity) = self.identity else {
            return false;
        };
        if identity.route_epoch != sample.route_epoch || identity.display_id != sample.display_id {
            return false;
        }
        match self.frame_boundary {
            FrameBoundary::AwaitingWrite => return false,
            FrameBoundary::From(first) if sample.latest_frame_seq < first => return false,
            _ => {}
        }
        // 交付确认与速率样本分开。即使不足 40ms，已经收齐的关键帧也不应继续占用排队预算。
        if self.latest.is_some_and(|last| {
            sample.latest_frame_seq < last.latest_frame_seq
                || sample.received_wire_bytes < last.received_wire_bytes
                || sample.receiver_elapsed_us <= last.receiver_elapsed_us
        }) {
            return false;
        }
        self.latest = Some(sample);
        if let Some(pending) = &self.pending
            && sample.latest_frame_seq == pending.seq
            && sample.received_wire_bytes >= pending.min_bytes
        {
            pending.receipt.confirm();
            self.timing.reset(
                sample
                    .received_wire_bytes
                    .checked_add(pending.early_delta_bytes),
            );
            self.timing
                .keyframe_delivered(pending.frame_bytes, pending.sent, now);
            tracing::debug!(
                display = sample.display_id,
                seq = pending.seq,
                "中继关键帧已完整交付"
            );
            self.pending = None;
        } else {
            self.timing.received(sample, now);
        }
        // 保活回执不刷新吞吐量。即使它们全部丢失，恢复时也要从首个活动帧另起测速窗口。
        if let Some(idle) = self.idle_through {
            self.baseline = None;
            if self.last_updated_at.is_some_and(|at| {
                now.saturating_duration_since(at) > DELIVERY_FEEDBACK_STALE_TIMEOUT
            }) {
                self.estimated_rb_bps = None;
                self.last_updated_at = None;
            }
            if sample.latest_frame_seq <= idle {
                return false;
            }
            self.idle_through = None;
        }
        let Some(baseline) = self.baseline else {
            self.baseline = Some(sample);
            return false;
        };
        // 先前已经逐个样本做过单调性检查，只有累计到足够字节和时间才移动速率窗口。
        let delta_bytes = sample.received_wire_bytes - baseline.received_wire_bytes;
        let delta_us = sample.receiver_elapsed_us - baseline.receiver_elapsed_us;
        if delta_us < DELIVERY_FEEDBACK_MIN_ELAPSED_US || delta_bytes < DELIVERY_FEEDBACK_MIN_BYTES
        {
            // 样本不足：不覆盖基线累计起点，等待后续窗口跨过最小字节与时长阈值。
            return false;
        }

        self.baseline = Some(sample);
        self.last_updated_at = Some(now);

        // 宽整数计算：delta_bytes * 1_000_000 / delta_us * 0.85，零溢出与浮点误差。
        let raw_bps = ((delta_bytes as u128) * 1_000_000u128) / (delta_us as u128);
        let safe_bps = with_delivery_margin(raw_bps);
        let measured = safe_bps.clamp(1, u64::MAX as u128) as u64;

        let smoothed = match self.estimated_rb_bps {
            None => measured,
            Some(prev) if measured < prev => {
                // 吞吐下降快收敛（0.65 新样本 + 0.35 历史），及时收缩大帧借债上限。
                ((u128::from(measured) * 65 + u128::from(prev) * 35) / 100) as u64
            }
            Some(prev) => {
                // 吞吐上升慢收敛（0.30 新样本 + 0.70 历史），防止突发微窗口虚高。
                ((u128::from(measured) * 30 + u128::from(prev) * 70) / 100) as u64
            }
        };
        self.estimated_rb_bps = Some(smoothed.max(1));
        true
    }

    /// 计算当前生效的突发服务速率 `R_b`（字节/秒）。
    ///
    /// 若反馈关闭、无估值或已超时过期，严格回退至 `R_0`；新鲜估值允许低于 `R_0`，但不低于 1 B/s，
    /// 并同时受 `policy_cap_bps`、`cwnd_cap_bps` 与 `aggregate_display_cap_bps` 约束。
    pub fn effective_rb_bps(&self, bounds: DeliveryRateBounds, now: Instant) -> u64 {
        self.bounded_rate(bounds, now, false)
    }

    /// 常规采样和大帧准入共用同一组有效期与上限。临时交付能力不写回长期估计值。
    pub(crate) fn bounded_rate(
        &self,
        bounds: DeliveryRateBounds,
        now: Instant,
        over_budget: bool,
    ) -> u64 {
        let r0 = bounds.r0_bps.max(1);
        if !self.enabled {
            return r0;
        }
        let Some(rb) = self.estimated_rb_bps else {
            return r0;
        };
        let Some(updated_at) = self.last_updated_at else {
            return r0;
        };
        if now.saturating_duration_since(updated_at) > DELIVERY_FEEDBACK_STALE_TIMEOUT {
            return r0;
        }
        let upper = bounds.effective_upper_bound_bps();
        rb.max(self.timing.rate_floor(r0, now, over_budget))
            .clamp(1, upper)
    }
}
