//! Plane 2 视频零积压队列的发送端出队决策（代次过滤、陈旧 P 帧拦截与首帧 IDR 排空协调）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use nndesk_proto::TransportPathKind;

use crate::{
    video_idr_demand::relay_delta_deadline,
    video_queue::VideoFrameBacklog,
    video_queue_types::{
        FIRST_FRAME_SLOW_LINK_MIN_BUDGET, LAN_AWDL_KEYFRAME_MARGIN, LAN_CONSERVATIVE_IDR_KBPS,
        LARGE_KEYFRAME_THRESHOLD_BYTES, MAX_DELTA_BUDGET, MAX_KEYFRAME_BUDGET, QueuedVideoFrame,
        RELAY_CONSERVATIVE_IDR_KBPS, RELAY_MIN_KEYFRAME_BUDGET, SLOW_LINK_RTT_THRESHOLD,
        SenderDequeueOutcome, SenderQueueMaintenance, WAN_CONSERVATIVE_IDR_KBPS,
    },
};

impl VideoFrameBacklog {
    /// 仅在队列代次与发送循环期望值完全一致时出队，禁止旧循环消费新代次修复帧。
    ///
    /// 设计约束：代次检查与 `dequeue_for_sender` 处于同一个 backlog 临界区，失败时不得弹出帧、
    /// 修剪过期帧或提前确认参考链恢复。
    pub fn dequeue_for_sender_if_generation(
        &mut self,
        now: Instant,
        expected_generation: u64,
    ) -> Option<SenderDequeueOutcome> {
        if self.budget_generation != expected_generation {
            return None;
        }
        Some(self.dequeue_for_sender(now))
    }

    /// 按目标 generation 执行延迟清理，拒绝 stale sender 消费更新代次的恢复标记或帧。
    ///
    /// 设计取舍：队列已推进到更新代次时直接无操作；恢复标记完全匹配时仅删除固定阈值及以前的
    /// 旧帧并保留参考链阈值，其他情况回退完整清理。直接 sender 可通过此入口推进队列代次。
    pub fn cleanup_budget_pause_for_generation(&mut self, generation: u64) {
        if self.budget_generation > generation {
            return;
        }
        self.budget_generation = self.budget_generation.max(generation);
        if self.resume_cleanup_generation == Some(generation) {
            // arm_resume_reference_chain 已把暂停水印转化为固定参考链阈值，此处使用该阈值。
            let watermark = self
                .broken_after_seq
                .or(self.paused_watermark_seq)
                .unwrap_or(0);
            self.pending
                .retain(|entry| entry.frame.header.frame_seq > watermark);
            self.abort_first_idr_stream_drain();
            self.resume_cleanup_generation = None;
        } else {
            self.clear_for_budget_pause();
        }
    }

    /// 路由代次切换时隔离队列：单调更新当前代次，精准淘汰旧 epoch 待发帧并解除旧首帧排空保护。
    /// 若保留下来的新 epoch 帧中没有关键帧，则标记参考链断裂并抬高修复阈值，确保新链路不会放行无参考链约束的旧帧；
    /// 同时保留既有 `broken_after_seq` 的严格 `frame_seq >` 判定，待新 epoch 关键帧入队/出队时恢复。
    pub fn reset_for_route_epoch(&mut self, new_epoch: u64) {
        if new_epoch <= self.route_epoch {
            return;
        }
        self.route_epoch = new_epoch;
        let old_pending = std::mem::take(&mut self.pending);
        let mut retained = VecDeque::with_capacity(old_pending.len());
        let mut evicted_max_seq: Option<u64> = None;
        for entry in old_pending {
            if entry.route_epoch >= new_epoch {
                retained.push_back(entry);
            } else if !entry.frame.is_lossless_still() {
                let seq = entry.frame.header.frame_seq;
                evicted_max_seq = Some(evicted_max_seq.map_or(seq, |seen| seen.max(seq)));
            }
        }
        self.pending = retained;
        self.abort_first_idr_stream_drain();
        let retained_has_keyframe = self.pending.iter().any(|entry| entry.frame.is_keyframe());
        if !retained_has_keyframe {
            let mut repair_threshold = self.broken_after_seq;
            for candidate in [evicted_max_seq, self.max_seen_seq].into_iter().flatten() {
                repair_threshold =
                    Some(repair_threshold.map_or(candidate, |prev| prev.max(candidate)));
            }
            self.reference_chain_broken = true;
            self.broken_after_seq = repair_threshold;
            self.drop_broke_reference_chain = true;
        }
    }

    /// 剔除所有超过发送时效预算的陈旧帧，返回被剔除帧的序号集合。
    /// 任一关键帧或 P 帧被淘汰后，其后同链 P 帧同样不可解码，需连续清理直到下一个关键帧。
    pub fn prune_expired(&mut self, now: Instant) -> Vec<u64> {
        let mut expired_seqs = Vec::new();
        let mut retained = VecDeque::with_capacity(self.pending.len());
        let mut chain_broken = false;
        let mut old = std::mem::take(&mut self.pending);
        while let Some(entry) = old.pop_front() {
            if entry.frame.is_lossless_still() {
                let budget = self.frame_budget(&entry.frame);
                if now.saturating_duration_since(entry.frame.enqueued_at) > budget {
                    // 非参考无损静帧超时过期绝不触发断链或计入拥塞丢帧。
                    expired_seqs.push(entry.frame.header.frame_seq);
                } else {
                    retained.push_back(entry);
                }
                continue;
            }
            if chain_broken && !entry.frame.is_keyframe() {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.metrics.dependent_skipped_frames =
                    self.metrics.dependent_skipped_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                continue;
            }
            let budget = self.frame_budget(&entry.frame);
            if now.saturating_duration_since(entry.frame.enqueued_at) > budget {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                chain_broken = true;
            } else {
                chain_broken = false;
                retained.push_back(entry);
            }
        }
        self.pending = retained;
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

    /// 发送循环周期维护入口：在单次临界区内完成过期修剪、断链需求消费与队列快照采集。
    pub fn maintain_for_sender(&mut self, now: Instant) -> SenderQueueMaintenance {
        let _ = self.prune_expired(now);
        SenderQueueMaintenance {
            chain_broken: self.take_drop_idr_demand(),
            is_empty: self.is_empty(),
            oldest_pending_lag: self.oldest_pending_lag(now),
            first_idr_stream_draining: self.is_first_idr_stream_draining(),
        }
    }

    /// 发送侧原子出队与恢复裁决：在**同一个队列锁**内完成过期清理、取帧与断链需求归属判定。
    ///
    /// 仅当弹出的关键帧真正满足 `frame_seq > broken_after_seq` 并修复参考链时，才抑制并清除
    /// 待触发断链需求；否则必须保留/消费 `take_drop_idr_demand()` 并在结果中报告 `chain_broken = true`，
    /// 防止出队时刚过期的尾随增量因前面恰好存在旧 IDR 而永久丢失恢复需求。
    pub fn dequeue_for_sender(&mut self, now: Instant) -> SenderDequeueOutcome {
        let frame = self.pop_next_with_kind(now);
        let popped_keyframe_repairs = frame.as_ref().is_some_and(|(popped, _)| {
            popped.is_keyframe() && self.keyframe_repairs_reference_chain(popped)
        });
        let keyframe_repairs_chain = if popped_keyframe_repairs {
            if let Some((popped, _)) = frame.as_ref() {
                self.acknowledge_reference_chain_keyframe(popped)
            } else {
                false
            }
        } else {
            false
        };
        let chain_broken = if keyframe_repairs_chain {
            false
        } else {
            self.take_drop_idr_demand()
        };
        let oldest_pending_lag = self.oldest_pending_lag(now);
        SenderDequeueOutcome {
            frame,
            chain_broken,
            keyframe_repairs_chain,
            oldest_pending_lag,
        }
    }

    /// 判断当前待发队列是否已经饱和（需要抢占并 `reset()` 正在慢速发送的旧流）。
    /// 首帧完整 IDR 流在慢速链路排空期间，任何入队增量或新 IDR 都不得抢占该首帧流。
    pub fn should_preempt_in_flight(&self, in_flight_is_keyframe: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        if !in_flight_is_keyframe {
            return self.has_pending_keyframe()
                || self.pending.len() >= self.config.max_pending_frames;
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

    /// 计算单帧允许的最大滞留与传输时长预算（按微秒级实时 RTT、路径类型、帧字节体积与首帧保护动态伸缩）。
    pub fn frame_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let base_delta = self.config.frame_timeout;
        let base_kf = self
            .config
            .frame_timeout
            .saturating_mul(self.config.keyframe_timeout_multiplier);
        let size_kf_budget = if frame.is_keyframe() {
            self.large_keyframe_size_budget(frame)
        } else {
            Duration::ZERO
        };

        if self.current_rtt.is_zero() && self.current_path == TransportPathKind::DirectLan {
            return if frame.is_keyframe() {
                base_kf.max(size_kf_budget).min(MAX_KEYFRAME_BUDGET)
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
            let mut budget = base_kf.max(rtt_budget).max(size_kf_budget);
            if is_relay_like {
                budget = budget.max(RELAY_MIN_KEYFRAME_BUDGET);
            }
            if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
                budget = budget.max(FIRST_FRAME_SLOW_LINK_MIN_BUDGET);
            }
            budget.min(MAX_KEYFRAME_BUDGET)
        } else if is_relay_like {
            // Relay / Connecting 增量帧严格采用 160ms 耦合截止时间，绝不随高 RTT 膨胀到 1~2.5 秒。
            relay_delta_deadline()
        } else {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(3)
                .saturating_add(Duration::from_millis(200));
            base_delta.max(rtt_budget).min(MAX_DELTA_BUDGET)
        }
    }

    /// 按大体积关键帧字节数与保守链路吞吐下限估算序列化 + Wi-Fi AWDL 重传宽限预算，
    /// 防止 4K / Retina 高细节 IDR（数百 KiB 至数 MiB）在首拍无线离信道期间被固定短预算腰斩；
    /// 有效码率底线与 `MIN_ENCODER_BITRATE_KBPS` 对齐，避免多屏低码率分摊时高估吞吐、低估序列化耗时。
    fn large_keyframe_size_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let frame_bytes = (frame.header.payload_len as usize).max(frame.payload.len());
        if frame_bytes < LARGE_KEYFRAME_THRESHOLD_BYTES {
            return Duration::ZERO;
        }
        let (conservative_kbps, margin) = match self.current_path {
            TransportPathKind::DirectLan => (LAN_CONSERVATIVE_IDR_KBPS, LAN_AWDL_KEYFRAME_MARGIN),
            TransportPathKind::DirectWan => (
                WAN_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(4)
                    .saturating_add(Duration::from_millis(300)),
            ),
            TransportPathKind::Relay | TransportPathKind::Connecting => (
                RELAY_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(6)
                    .saturating_add(Duration::from_millis(600)),
            ),
        };
        let effective_kbps = self
            .target_bitrate_kbps
            .map_or(conservative_kbps, |kbps| {
                u64::from(kbps).min(conservative_kbps)
            })
            .max(u64::from(
                nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS,
            ));
        let serialization_ms = ((frame_bytes as u64).saturating_mul(8)) / effective_kbps;
        Duration::from_millis(serialization_ms).saturating_add(margin)
    }

    /// 判断当前链路是否处于中继、建链中或较高跨网 RTT（`>= 40ms`）状态。
    fn is_slow_or_relay_link(&self) -> bool {
        matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) || self.current_rtt >= SLOW_LINK_RTT_THRESHOLD
    }

    /// 在暂停边界锁定历史水印，供完整清理与 hub 暂停共用，避免两处水印算法漂移。
    fn lock_pause_watermark(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .into_iter()
            .chain(self.max_seen_seq)
            .max()
            .unwrap_or(0);
        self.paused_watermark_seq = Some(watermark);
    }

    /// 完整清空预算暂停积压并解除首帧排空保护，同时使旧的延迟清理标记失效。
    ///
    /// 设计约束：在清理任何恢复帧之前锁定历史水印；空队列使用序号 0，保持首个正序号 IDR 可修复。
    pub fn clear_for_budget_pause(&mut self) {
        self.lock_pause_watermark();
        self.resume_cleanup_generation = None;
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// hub 进入暂停时推进队列代次、锁定水印并清空旧积压。
    ///
    /// 设计约束：只清理严格早于本次 generation 的恢复标记；相同或更新标记不得被旧暂停误删。
    pub fn on_hub_budget_pause(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.lock_pause_watermark();
        if self
            .resume_cleanup_generation
            .is_some_and(|pending| pending < generation)
        {
            self.resume_cleanup_generation = None;
        }
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// hub 恢复时沿用暂停边界武装参考链，并把延迟清理标记绑定到本次 generation。
    pub fn on_hub_budget_resume(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.arm_resume_reference_chain();
        self.resume_cleanup_generation = Some(generation);
    }

    /// 在暂停边界固定参考链水位并武装恢复，避免先到的恢复 IDR 把自己的修复门槛抬高。
    ///
    /// 设计约束：水印只消费一次；已有更严格的断链阈值仍取最大值，首帧排空保护必须解除。
    /// 延迟清理归属由 `on_hub_budget_resume` 显式绑定，不在通用武装中隐式修改。
    pub fn arm_resume_reference_chain(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .take()
            .or(self.max_seen_seq)
            .unwrap_or(0);
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(watermark, |prev| prev.max(watermark)),
        );
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
        self.abort_first_idr_stream_drain();
    }

    /// 记录预算打断导致的活跃流 reset，确保刚出队但未完整送出的修复 IDR 不会丢失恢复需求。
    ///
    /// 设计约束：这里只记录一次性需求，不提前改变参考链入队门禁；阈值统一在 prepare 阶段武装，
    /// 已有 hub 固定阈值必须原样保留，避免恢复后新帧抬高自己的修复门槛。
    pub(crate) fn mark_budget_pause_reset(&mut self) {
        self.drop_broke_reference_chain = true;
    }

    /// 将 reset 需求武装为参考链断链，但严格保留已有修复阈值。
    ///
    /// 与普通恢复武装的取舍不同：此路径不读取新到帧抬高已有阈值；仅当阈值完全缺失时才使用
    /// 暂停水印或当前最大序号，确保早到的待发修复 IDR 不会被二次武装误杀。
    pub(crate) fn arm_budget_reset_reference_chain(&mut self) {
        if self.broken_after_seq.is_none() {
            self.broken_after_seq =
                Some(self.paused_watermark_seq.or(self.max_seen_seq).unwrap_or(0));
        }
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
    }

    /// 返回暂停水印是否尚未被 hub 或 sender 武装消费，用于避免重复武装抬高已经固定的修复阈值。
    pub(crate) fn has_paused_watermark(&self) -> bool {
        self.paused_watermark_seq.is_some()
    }

    /// 返回恢复后是否仍缺少可修复参考链的待发 IDR，供 sender 避免重复请求。
    pub(crate) fn needs_resume_keyframe(&self) -> bool {
        self.reference_chain_broken && !self.has_pending_repair_keyframe()
    }
}
