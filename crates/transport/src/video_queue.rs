//! Plane 2 视频零积压调度队列：待发超限或超时即时淘汰旧帧、保护关键帧（IDR）、
//! 区分静态保活脉冲帧与常规运动帧，并追踪队列侧丢帧断链信号防止 bufferbloat 与死锁。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader};

/// 默认视频待发队列上限：最多保留 4 帧（容忍 30fps 下约 130ms 瞬时抖动，避免误丢 P 帧破坏参考链）。
pub const DEFAULT_MAX_PENDING_VIDEO_FRAMES: usize = 4;
/// 默认单帧视频发送超时预算（毫秒），超时触发流 `reset()` 防止陈旧帧阻塞新帧。
pub const DEFAULT_VIDEO_FRAME_TIMEOUT: Duration = Duration::from_millis(120);

const RELAY_MIN_DELTA_BUDGET: Duration = Duration::from_millis(1_000);
const MAX_DELTA_BUDGET: Duration = Duration::from_millis(2_500);
const RELAY_MIN_KEYFRAME_BUDGET: Duration = Duration::from_millis(2_500);
const FIRST_FRAME_SLOW_LINK_MIN_BUDGET: Duration = Duration::from_millis(6_000);
const MAX_KEYFRAME_BUDGET: Duration = Duration::from_secs(8);
const SLOW_LINK_RTT_THRESHOLD: Duration = Duration::from_millis(40);

/// Plane 2 视频零积压队列配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoQueueConfig {
    pub max_pending_frames: usize,
    pub frame_timeout: Duration,
    pub keyframe_timeout_multiplier: u32,
}

impl Default for VideoQueueConfig {
    /// 返回面向低延迟桌面串流的默认配置（深度 4 帧、120ms 超时、关键帧 2 倍保护预算）。
    fn default() -> Self {
        Self {
            max_pending_frames: DEFAULT_MAX_PENDING_VIDEO_FRAMES,
            frame_timeout: DEFAULT_VIDEO_FRAME_TIMEOUT,
            keyframe_timeout_multiplier: 2,
        }
    }
}

/// Plane 2 视频队列运行期可观测指标，供 ABR 反馈与拥塞测试精确断言。
///
/// 严格区分真实拥塞丢帧（积压溢出、超时过期、慢流中止）、新 IDR 主动替换旧参考链的正常清理
/// （`superseded_by_keyframe_frames`）与 1~2fps 静态保活脉冲帧（`sent_keepalive_frames`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoQueueMetrics {
    pub enqueued_frames: u64,
    pub sent_frames: u64,
    pub sent_keepalive_frames: u64,
    pub dropped_backlog_frames: u64,
    pub dropped_expired_frames: u64,
    pub reset_in_flight_streams: u64,
    pub superseded_by_keyframe_frames: u64,
    pub received_reset_streams: u64,
}

impl VideoQueueMetrics {
    /// 返回发送侧因真实拥塞（队列溢出、超时过期或慢流中断）丢弃的视频帧总数，供 ABR 感知拥塞背压；
    /// 刻意不包含新 IDR 主动淘汰旧 P 帧的正常参考链刷新计数。
    pub fn total_send_drops(&self) -> u64 {
        self.dropped_backlog_frames
            .saturating_add(self.dropped_expired_frames)
            .saturating_add(self.reset_in_flight_streams)
    }

    /// 返回累计发送成功的常规运动视频帧数（总已发帧扣除静态保活脉冲帧）。
    pub fn regular_sent_frames(&self) -> u64 {
        self.sent_frames.saturating_sub(self.sent_keepalive_frames)
    }
}

/// 队列中等待发送的单帧编码视频数据。
#[derive(Clone, Debug)]
pub struct QueuedVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub enqueued_at: Instant,
}

impl QueuedVideoFrame {
    /// 判断该待发帧是否为需要优先保护的 IDR 关键帧。
    pub fn is_keyframe(&self) -> bool {
        (self.header.flags & FrameFlags::KEY_FRAME) != 0
    }

    /// 判断该待发帧是否携带协议层 `FrameFlags::STILL_KEEPALIVE` 静态保活重复 P 帧标志。
    pub fn is_still_keepalive(&self) -> bool {
        (self.header.flags & FrameFlags::STILL_KEEPALIVE) != 0
    }
}

#[derive(Clone, Debug)]
struct PendingVideoEntry {
    frame: QueuedVideoFrame,
    is_keepalive: bool,
}

/// 严格零积压的视频帧调度队列（纯内存状态机，可在单元与集成测试中确定性验证）。
#[derive(Debug)]
pub struct VideoFrameBacklog {
    config: VideoQueueConfig,
    pending: VecDeque<PendingVideoEntry>,
    metrics: VideoQueueMetrics,
    current_rtt: Duration,
    current_path: TransportPathKind,
    /// 当队列因满队或超时主动丢弃了帧（且尚无新关键帧补位）时置 `true`，驱动发送循环立即请求 IDR。
    drop_broke_reference_chain: bool,
}

impl VideoFrameBacklog {
    /// 按给定配置创建空视频待发队列，强制上限至少为 1 避免队列失效。
    pub fn new(mut config: VideoQueueConfig) -> Self {
        config.max_pending_frames = config.max_pending_frames.max(1);
        config.keyframe_timeout_multiplier = config.keyframe_timeout_multiplier.max(1);
        Self {
            config,
            pending: VecDeque::with_capacity(config.max_pending_frames + 1),
            metrics: VideoQueueMetrics::default(),
            current_rtt: Duration::ZERO,
            current_path: TransportPathKind::DirectLan,
            drop_broke_reference_chain: false,
        }
    }

    /// 刷新当前传输链路的实时微秒级 RTT 与路径类型，驱动单帧发送预算自适应伸缩。
    pub fn update_link_state(&mut self, rtt: Duration, path: TransportPathKind) {
        self.current_rtt = rtt;
        self.current_path = path;
    }

    /// 返回是否已成功送达至少一帧视频画面（用于首帧 IDR 慢启动保护）。
    pub fn has_delivered_first_frame(&self) -> bool {
        self.metrics.sent_frames > 0
    }

    /// 返回当前队列中是否存在待发送的 IDR 关键帧。
    pub fn has_pending_keyframe(&self) -> bool {
        self.pending.iter().any(|entry| entry.frame.is_keyframe())
    }

    /// 原子消费一次因队列溢出或超时丢帧导致的参考链断裂标记。
    pub fn take_drop_idr_demand(&mut self) -> bool {
        std::mem::replace(&mut self.drop_broke_reference_chain, false)
    }

    /// 返回当前队列配置快照。
    pub fn config(&self) -> VideoQueueConfig {
        self.config
    }

    /// 返回当前待发帧数量。
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// 判断当前是否无待发帧。
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// 返回累计调度与丢弃指标快照。
    pub fn metrics(&self) -> VideoQueueMetrics {
        self.metrics
    }

    /// 记录一次成功通过 QUIC Uni-Stream 发送完成的常规视频帧。
    pub fn record_sent(&mut self) {
        self.record_sent_with_kind(false);
    }

    /// 记录一次成功通过 QUIC Uni-Stream 发送完成的视频帧（区分是否为静态保活脉冲帧）。
    pub fn record_sent_with_kind(&mut self, is_keepalive: bool) {
        self.metrics.sent_frames = self.metrics.sent_frames.saturating_add(1);
        if is_keepalive {
            self.metrics.sent_keepalive_frames =
                self.metrics.sent_keepalive_frames.saturating_add(1);
        }
    }

    /// 记录一次在途慢流因拥塞超时被 `reset()` 强行中止的事件（计入 ABR 拥塞反馈）。
    pub fn record_in_flight_reset(&mut self) {
        self.metrics.reset_in_flight_streams =
            self.metrics.reset_in_flight_streams.saturating_add(1);
    }

    /// 记录一次新 IDR 到达主动结束旧 GoP 流/旧增量帧的正常替换（不计入 ABR 拥塞丢帧）。
    pub fn record_superseded_by_keyframe(&mut self) {
        self.metrics.superseded_by_keyframe_frames =
            self.metrics.superseded_by_keyframe_frames.saturating_add(1);
    }

    /// 记录一次接收端观察到对端 `reset()` 丢弃旧视频流的事件。
    pub fn record_received_reset(&mut self) {
        self.metrics.received_reset_streams = self.metrics.received_reset_streams.saturating_add(1);
    }

    /// 推入常规视频帧并立即执行零积压修剪，返回本次入队被淘汰的旧帧序号列表。
    pub fn push(&mut self, frame: QueuedVideoFrame, now: Instant) -> Vec<u64> {
        self.push_with_kind(frame, false, now)
    }

    /// 推入视频帧（可显式标记是否为静态保活重复脉冲 P 帧）并执行零积压修剪。
    pub fn push_with_kind(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        now: Instant,
    ) -> Vec<u64> {
        let mut evicted = self.prune_expired(now);
        self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);

        if frame.is_keyframe() {
            self.drop_broke_reference_chain = false;
            let mut retained = VecDeque::with_capacity(self.pending.len() + 1);
            while let Some(existing) = self.pending.pop_front() {
                if existing.frame.is_keyframe() {
                    retained.push_back(existing);
                } else {
                    evicted.push(existing.frame.header.frame_seq);
                    self.metrics.superseded_by_keyframe_frames =
                        self.metrics.superseded_by_keyframe_frames.saturating_add(1);
                }
            }
            self.pending = retained;
        }

        let effective_keepalive =
            (is_keepalive || frame.is_still_keepalive()) && !frame.is_keyframe();
        self.pending.push_back(PendingVideoEntry {
            frame,
            is_keepalive: effective_keepalive,
        });

        let mut dropped_overflow = false;
        while self.pending.len() > self.config.max_pending_frames {
            if let Some(pos) = self
                .pending
                .iter()
                .position(|item| !item.frame.is_keyframe())
            {
                if let Some(removed) = self.pending.remove(pos) {
                    evicted.push(removed.frame.header.frame_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                    dropped_overflow = true;
                }
            } else if let Some(removed) = self.pending.pop_front() {
                evicted.push(removed.frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                dropped_overflow = true;
            }
        }
        if dropped_overflow && !self.has_pending_keyframe() {
            self.drop_broke_reference_chain = true;
        }

        evicted
    }

    /// 剔除所有超过发送时效预算的陈旧帧，返回被剔除帧的序号集合。
    pub fn prune_expired(&mut self, now: Instant) -> Vec<u64> {
        let mut expired_seqs = Vec::new();
        let mut retained = VecDeque::with_capacity(self.pending.len());
        while let Some(entry) = self.pending.pop_front() {
            let budget = self.frame_budget(&entry.frame);
            if now.saturating_duration_since(entry.frame.enqueued_at) > budget {
                expired_seqs.push(entry.frame.header.frame_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
            } else {
                retained.push_back(entry);
            }
        }
        self.pending = retained;
        if !expired_seqs.is_empty() && !self.has_pending_keyframe() {
            self.drop_broke_reference_chain = true;
        }
        expired_seqs
    }

    /// 弹出下一帧应当发送的有效视频帧（弹出前自动清理过期帧）。
    pub fn pop_next(&mut self, now: Instant) -> Option<QueuedVideoFrame> {
        self.pop_next_with_kind(now).map(|(frame, _)| frame)
    }

    /// 弹出下一帧有效视频帧及其 `is_keepalive` 标记。
    pub fn pop_next_with_kind(&mut self, now: Instant) -> Option<(QueuedVideoFrame, bool)> {
        let _ = self.prune_expired(now);
        self.pending
            .pop_front()
            .map(|entry| (entry.frame, entry.is_keepalive))
    }

    /// 判断当前待发队列是否已经饱和（需要抢占并 `reset()` 正在慢速发送的旧流）。
    pub fn should_preempt_in_flight(&self, in_flight_is_keyframe: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if !in_flight_is_keyframe {
            return self.has_pending_keyframe()
                || self.pending.len() >= self.config.max_pending_frames;
        }
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        self.has_pending_keyframe()
    }

    /// 判断在等待发送窗口或 ACK 阶段是否出现更新的 IDR 关键帧可合法接替当前流。
    pub fn should_preempt_awaiting_ack(&self) -> bool {
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        self.has_pending_keyframe()
    }

    /// 计算单帧允许的最大滞留与传输时长预算（按微秒级实时 RTT、路径类型与首帧保护动态伸缩）。
    pub fn frame_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let base_delta = self.config.frame_timeout;
        let base_kf = self
            .config
            .frame_timeout
            .saturating_mul(self.config.keyframe_timeout_multiplier);

        if self.current_rtt.is_zero() && self.current_path == TransportPathKind::DirectLan {
            return if frame.is_keyframe() {
                base_kf
            } else {
                base_delta
            };
        }

        let is_relay_like = matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        );

        if frame.is_keyframe() {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(6)
                .saturating_add(Duration::from_millis(600));
            let mut budget = base_kf.max(rtt_budget);
            if is_relay_like {
                budget = budget.max(RELAY_MIN_KEYFRAME_BUDGET);
            }
            if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
                budget = budget.max(FIRST_FRAME_SLOW_LINK_MIN_BUDGET);
            }
            budget.min(MAX_KEYFRAME_BUDGET)
        } else {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(3)
                .saturating_add(Duration::from_millis(200));
            let mut budget = base_delta.max(rtt_budget);
            if is_relay_like {
                budget = budget.max(RELAY_MIN_DELTA_BUDGET);
            }
            budget.min(MAX_DELTA_BUDGET)
        }
    }

    /// 判断当前链路是否处于中继、建链中或较高跨网 RTT（`>= 40ms`）状态。
    fn is_slow_or_relay_link(&self) -> bool {
        matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) || self.current_rtt >= SLOW_LINK_RTT_THRESHOLD
    }
}
