//! Plane 2 视频零积压调度队列：待发超限或超时即时淘汰旧帧、保护关键帧（IDR）、
//! 区分静态保活脉冲帧与常规运动帧，并追踪队列侧丢帧断链信号防止 bufferbloat 与死锁。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use nndesk_domain::TransportPathKind;



pub use crate::video_queue_types::{
    DEFAULT_MAX_PENDING_VIDEO_FRAMES, DEFAULT_VIDEO_FRAME_TIMEOUT, QueuedVideoFrame,
    SenderDequeueOutcome, SenderQueueMaintenance, VideoQueueConfig, VideoQueueMetrics,
};
pub(crate) use crate::video_queue_types::PendingVideoEntry;

/// 严格零积压的视频帧调度队列（纯内存状态机，可在单元与集成测试中确定性验证）。
#[derive(Debug)]
pub struct VideoFrameBacklog {
    pub(crate) config: VideoQueueConfig,
    pub(crate) pending: VecDeque<PendingVideoEntry>,
    pub(crate) metrics: VideoQueueMetrics,
    pub(crate) current_rtt: Duration,
    pub(crate) current_path: TransportPathKind,
    pub(crate) target_bitrate_kbps: Option<u32>,
    /// 当队列因满队或超时主动丢弃了帧时置 `true`，驱动发送循环立即请求 IDR。
    pub(crate) drop_broke_reference_chain: bool,
    /// 参考链已断裂且尚未遇到足够新的修复 IDR：后续到达的增量 P 帧仍依赖已丢失帧。
    pub(crate) reference_chain_broken: bool,
    /// 断链后修复 IDR 必须严格超过的丢失帧序号（`frame_seq > broken_after_seq`）。
    pub(crate) broken_after_seq: Option<u64>,
    /// 发送侧是否已接管首帧交付追踪（启用后不再以 `sent_frames > 0` 误判首帧已送达）。
    pub(crate) first_idr_armed: bool,
    /// 首个完整 IDR 已写入 GoP 流但该流仍在排空出网中（此时禁止新 IDR 抢占/重置首帧流）。
    pub(crate) first_idr_stream_draining: bool,
    /// 首个完整 IDR 流已完全排空（或经确认交付）。
    pub(crate) first_idr_confirmed: bool,
    /// 当前队列所属的路由代次，初始为 0，随路由切换单调递增。
    pub(crate) route_epoch: u64,
    /// 队列曾接收过的最大 `frame_seq`，确保路由切换后的修复 IDR 必须严格超过旧代次已见序号。
    pub(crate) max_seen_seq: Option<u64>,
    /// 暂停边界锁定的历史最大序号；恢复武装前不得用恢复后新到帧抬高自己。
    pub(crate) paused_watermark_seq: Option<u64>,
    /// 队列当前所属的预算代次，由 hub 或直接 sender 的清理目标单调推进。
    pub(crate) budget_generation: u64,
    /// 等待发送协程处理的恢复清理代次；只有完全匹配才能消费，防止旧代次清理新代次状态。
    pub(crate) resume_cleanup_generation: Option<u64>,
    /// 当前未偿还的序列化视频借债 `U`（字节），由发送循环实时同步，供采集/编码准入点零额外锁读取。
    pub(crate) outstanding_debt_bytes: u64,
    /// 当前是否有一条独立短命 `LOSSLESS_STILL` Uni-Stream 正在发送途中（用于即时唤醒抢占）。
    pub(crate) still_in_flight: bool,
}

impl VideoFrameBacklog {
    /// 按给定配置创建空视频待发队列，强制上限至少为 1 避免队列失效。
    /// 暂停水印与恢复清理标记初始化为未武装，避免空队列继承任何历史暂停状态。
    pub fn new(mut config: VideoQueueConfig) -> Self {
        config.max_pending_frames = config.max_pending_frames.max(1);
        config.keyframe_timeout_multiplier = config.keyframe_timeout_multiplier.max(1);
        Self {
            config,
            pending: VecDeque::with_capacity(config.max_pending_frames + 1),
            metrics: VideoQueueMetrics::default(),
            current_rtt: Duration::ZERO,
            current_path: TransportPathKind::DirectLan,
            target_bitrate_kbps: None,
            drop_broke_reference_chain: false,
            reference_chain_broken: false,
            broken_after_seq: None,
            first_idr_armed: false,
            first_idr_stream_draining: false,
            first_idr_confirmed: false,
            route_epoch: 0,
            max_seen_seq: None,
            paused_watermark_seq: None,
            budget_generation: 0,
            resume_cleanup_generation: None,
            outstanding_debt_bytes: 0,
            still_in_flight: false,
        }
    }

    /// 标记独立短命 `LOSSLESS_STILL` Uni-Stream 是否正在写入途中。
    pub fn set_still_in_flight(&mut self, in_flight: bool) {
        self.still_in_flight = in_flight;
    }

    /// 查询当前是否有独立短命 `LOSSLESS_STILL` Uni-Stream 正在写入途中。
    pub fn is_still_in_flight(&self) -> bool {
        self.still_in_flight
    }

    /// 查询队列中是否存在任何常规运动帧、保活帧或关键帧（不含 `LOSSLESS_STILL`）。
    pub fn has_pending_motion_or_keyframe(&self) -> bool {
        self.pending
            .iter()
            .any(|entry| !entry.frame.is_lossless_still())
    }

    /// 同步当前发送侧未偿还的序列化借债 `U`（字节）。
    pub fn set_outstanding_debt_bytes(&mut self, debt_bytes: u64) {
        self.outstanding_debt_bytes = debt_bytes;
    }

    /// 返回当前未偿还的序列化视频借债 `U`（字节），供采集/编码端背压准入使用。
    pub fn outstanding_debt_bytes(&self) -> u64 {
        self.outstanding_debt_bytes
    }

    /// 记录一次采集阶段因持续背压跳过的帧。
    pub fn record_capture_skipped(&mut self) {
        self.metrics.capture_skipped_frames = self.metrics.capture_skipped_frames.saturating_add(1);
    }

    /// 记录一次编码前因持续背压跳过的帧。
    pub fn record_encoder_skipped(&mut self) {
        self.metrics.encoder_skipped_frames = self.metrics.encoder_skipped_frames.saturating_add(1);
    }

    /// 返回队列当前所属的路由代次，供显示槽位入队时标记帧所属 epoch。
    pub fn route_epoch(&self) -> u64 {
        self.route_epoch
    }

    /// 刷新当前传输链路的实时微秒级 RTT 与路径类型，驱动单帧发送预算自适应伸缩。
    pub fn update_link_state(&mut self, rtt: Duration, path: TransportPathKind) {
        self.current_rtt = rtt;
        self.current_path = path;
    }

    /// 刷新当前目标编码码率（kbps），用于在大体积 4K IDR 遭遇低码率链路时按真实序列化耗时动态放宽传输预算。
    pub fn update_target_bitrate(&mut self, bitrate_kbps: u32) {
        self.target_bitrate_kbps = (bitrate_kbps > 0).then_some(bitrate_kbps);
    }

    /// 返回当前已同步的目标编码码率（kbps），供背压滞留估算折算序列化借债排空时长。
    pub(crate) fn target_bitrate_kbps(&self) -> Option<u32> {
        self.target_bitrate_kbps
    }

    /// 返回队首最旧待发帧的当前排队滞留时长（队列为空时返回 `Duration::ZERO`），供多订阅者编码背压聚合采样。
    pub fn oldest_pending_lag(&self, now: Instant) -> Duration {
        self.pending.front().map_or(Duration::ZERO, |entry| {
            now.saturating_duration_since(entry.frame.enqueued_at)
        })
    }

    /// 返回是否已成功送达至少一帧视频画面（用于首帧 IDR 慢启动保护）。
    /// 一旦发送侧接管追踪，不再仅凭 `sent_frames > 0` 推断首帧交付，
    /// 而是等待首个完整 IDR 流排空/确认后才返回 `true`。
    pub fn has_delivered_first_frame(&self) -> bool {
        if self.first_idr_armed {
            self.first_idr_confirmed
        } else {
            self.metrics.sent_frames > 0
        }
    }

    /// 标记首个完整 IDR 已写入 GoP 流并进入排空期（后续新 IDR 必须延迟/合并而不重置该流）。
    pub fn begin_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = true;
        }
    }

    /// 标记首个完整 IDR 流已完全排空，首帧交付正式确认。
    pub fn mark_first_idr_stream_drained(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_confirmed = true;
        }
        self.first_idr_stream_draining = false;
    }

    /// 首个完整 IDR 所在流在确认交付前被 reset 损坏时调用：解除排空等待但仍保持未确认态。
    pub fn abort_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = false;
        }
    }

    /// 返回首个完整 IDR 流是否仍在排空等待交付（用于延迟冗余新 IDR）。
    pub fn is_first_idr_stream_draining(&self) -> bool {
        self.first_idr_armed && !self.first_idr_confirmed && self.first_idr_stream_draining
    }

    /// 返回当前队列中是否存在待发送的 IDR 关键帧。
    pub fn has_pending_keyframe(&self) -> bool {
        self.pending.iter().any(|entry| entry.frame.is_keyframe())
    }

    /// 返回当前参考链是否仍处于断裂待修复状态。
    pub fn is_reference_chain_broken(&self) -> bool {
        self.reference_chain_broken
    }

    /// 返回断链修复 IDR 必须严格超过的丢失帧序号；未断链时返回 `None`。
    pub fn broken_after_seq(&self) -> Option<u64> {
        self.broken_after_seq
    }

    /// 判断给定关键帧是否足以修复当前断链：无断链或 `frame_seq > broken_after_seq`。
    pub fn keyframe_repairs_reference_chain(&self, frame: &QueuedVideoFrame) -> bool {
        !self.reference_chain_broken
            || self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after)
    }

    /// 当关键帧被发送侧正式出队接收时确认修复：仅在关键帧足够新时清除断链需求并返回 `true`。
    /// 旧保留/延迟 IDR 不得清除后续丢帧产生的新断链需求。
    pub fn acknowledge_reference_chain_keyframe(&mut self, frame: &QueuedVideoFrame) -> bool {
        if !self.keyframe_repairs_reference_chain(frame) {
            return false;
        }
        self.reference_chain_broken = false;
        self.broken_after_seq = None;
        self.drop_broke_reference_chain = false;
        true
    }

    /// 标记参考链因丢失指定序号帧而断裂，记录修复阈值并置即时 IDR 需求；
    /// 仅在参考链从健康转为断裂时累计一次 `gop_chain_incidents`。
    pub(crate) fn mark_reference_chain_broken(&mut self, dropped_seq: u64) {
        if !self.reference_chain_broken {
            self.metrics.gop_chain_incidents = self.metrics.gop_chain_incidents.saturating_add(1);
        }
        self.reference_chain_broken = true;
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(dropped_seq, |after| after.max(dropped_seq)),
        );
        self.drop_broke_reference_chain = true;
    }

    /// 判断队列中是否已存在足以修复当前断链的关键帧（允许其后继增量正常入队）。
    pub(crate) fn has_pending_repair_keyframe(&self) -> bool {
        self.reference_chain_broken
            && self.pending.iter().any(|entry| {
                entry.frame.is_keyframe() && self.keyframe_repairs_reference_chain(&entry.frame)
            })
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

    /// 记录一次已出队但尚未写入流的帧因超过时效预算被丢弃的事件（不误计为在途流 `RESET_STREAM`）。
    pub fn record_dropped_expired(&mut self) {
        self.metrics.dropped_expired_frames = self.metrics.dropped_expired_frames.saturating_add(1);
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
        let epoch = self.route_epoch;
        self.push_for_epoch(frame, is_keepalive, epoch, now)
    }

    /// 按指定路由代次推入视频帧并执行零积压修剪：
    /// 早于当前队列代次的迟到旧帧直接按淘汰返回，避免旧链路帧在代次切换后重新污染新链路。
    pub fn push_for_epoch(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        epoch: u64,
        now: Instant,
    ) -> Vec<u64> {
        let frame_seq = frame.header.frame_seq;
        if epoch < self.route_epoch {
            if !frame.is_lossless_still() {
                self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
            }
            return vec![frame_seq];
        }
        let mut evicted = self.prune_expired(now);

        // 非参考无损静帧：不抬高 `max_seen_seq`、不计入拥塞丢帧、不打断参考链。
        // 断链恢复中或队列已有待发运动帧/IDR 时直接让路丢弃；否则仅保留最新一条。
        if frame.is_lossless_still() {
            if self.reference_chain_broken || self.has_pending_motion_or_keyframe() {
                evicted.push(frame_seq);
                return evicted;
            }
            self.pending.retain(|entry| {
                if entry.frame.is_lossless_still() {
                    evicted.push(entry.frame.header.frame_seq);
                    false
                } else {
                    true
                }
            });
            self.pending.push_back(PendingVideoEntry {
                frame,
                is_keepalive: false,
                route_epoch: epoch,
            });
            return evicted;
        }

        // 任何新运动帧、保活帧或真 IDR 入队时立即无损淘汰待发 `LOSSLESS_STILL`，绝不标断链。
        self.pending.retain(|entry| {
            if entry.frame.is_lossless_still() {
                evicted.push(entry.frame.header.frame_seq);
                false
            } else {
                true
            }
        });

        self.max_seen_seq = Some(
            self.max_seen_seq
                .map_or(frame_seq, |seen| seen.max(frame_seq)),
        );
        self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);

        // 新 IDR 到达：旧待发关键帧同样被更新 IDR 取代，连同其后旧参考链增量一并清理，
        // 避免慢速首帧排空期间积压多个冗余 IDR 形成雪崩。
        if frame.is_keyframe() {
            if self.keyframe_repairs_reference_chain(&frame) {
                self.drop_broke_reference_chain = false;
            }
            while let Some(existing) = self.pending.pop_front() {
                evicted.push(existing.frame.header.frame_seq);
                self.metrics.superseded_by_keyframe_frames =
                    self.metrics.superseded_by_keyframe_frames.saturating_add(1);
            }
        } else if self.reference_chain_broken {
            let frame_after_break = self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after);
            if !(frame_after_break && self.has_pending_repair_keyframe()) {
                // 已丢失的参考帧不会自行恢复：除已有足够新修复 IDR 之后的增量外，其余后续 P 帧均直接丢弃。
                evicted.push(frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                self.metrics.dependent_skipped_frames =
                    self.metrics.dependent_skipped_frames.saturating_add(1);
                self.mark_reference_chain_broken(frame.header.frame_seq);
                return evicted;
            }
        }

        let effective_keepalive =
            (is_keepalive || frame.is_still_keepalive()) && !frame.is_keyframe();
        self.pending.push_back(PendingVideoEntry {
            frame,
            is_keepalive: effective_keepalive,
            route_epoch: epoch,
        });

        let mut dropped_overflow = false;
        while self.pending.len() > self.config.max_pending_frames {
            if let Some(pos) = self
                .pending
                .iter()
                .position(|item| !item.frame.is_keyframe())
            {
                if let Some(removed) = self.pending.remove(pos) {
                    let removed_seq = removed.frame.header.frame_seq;
                    evicted.push(removed_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                    dropped_overflow = true;
                    self.mark_reference_chain_broken(removed_seq);
                }
                // 被淘汰的 P 帧之后的同链 P 帧均失去参考，需一并丢弃直到下一个关键帧；
                // 绝不再因队列前部仍有 IDR 而掩盖该断链标记。
                while pos < self.pending.len() && !self.pending[pos].frame.is_keyframe() {
                    if let Some(removed) = self.pending.remove(pos) {
                        let removed_seq = removed.frame.header.frame_seq;
                        evicted.push(removed_seq);
                        self.metrics.dropped_backlog_frames =
                            self.metrics.dropped_backlog_frames.saturating_add(1);
                        self.metrics.dependent_skipped_frames =
                            self.metrics.dependent_skipped_frames.saturating_add(1);
                        self.mark_reference_chain_broken(removed_seq);
                    }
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
}
