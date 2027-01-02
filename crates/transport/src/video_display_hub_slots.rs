//! VideoSendHub 槽位创建、帧入队分发与回收逻辑。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tracing::debug;

use crate::{
    video_display_hub::{
        DISPLAY_SLOT_IDLE_RETIRE, DisplaySendSlot, MAX_SEND_DISPLAY_SLOTS, VideoSendHub,
    },
    video_idr_demand::IdrNeededCallback,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueMetrics},
    video_sender::{
        BudgetPauseState, SenderFeedbackHandle, SenderSlotHooks, VideoSenderRunConfig,
        run_video_sender_with_slot_and_feedback,
    },
};

impl VideoSendHub {
    /// 为指定屏幕创建独立队列、背压句柄与发送协程（调用方已持有槽位锁）。
    /// 新建槽位先继承已有权威快照，暂停首帧使用 generation=1，后续恢复保持代次，再由调用方统一重分配。
    fn spawn_slot(&self, display_id: u16, now: Instant) -> DisplaySendSlot {
        // 槽位锁已阻止权威快照并发替换，因此新建协程从第一帧起就继承同一份暂停状态。
        let initial_budget = self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .as_ref()
            .map(|assignment| Self::authoritative_slot_budget(assignment, display_id));
        let mut initial_backlog = VideoFrameBacklog::new(self.config);
        if let Some((_, bitrate_kbps)) = initial_budget {
            initial_backlog.update_target_bitrate(bitrate_kbps);
        }
        let backlog = Arc::new(StdMutex::new(initial_backlog));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let skip_flag = Arc::new(AtomicBool::new(false));
        let bp_handle = Arc::new(self.backpressure_hub().register_subscriber(display_id));
        let cancel = self.shutdown.child_token();
        let initially_paused = initial_budget.is_some_and(|(paused, _)| paused);
        let initial_pause_state = BudgetPauseState {
            generation: if initially_paused { 1 } else { 0 },
            paused: initially_paused,
        };
        let (budget_pause_tx, budget_pause_rx) = watch::channel(initial_pause_state);
        let callbacks = self.callbacks.clone();
        let hook: IdrNeededCallback = Arc::new(move || callbacks.fire(display_id));
        let hooks = SenderSlotHooks {
            shared_skip_flag: Arc::clone(&skip_flag),
            bp_handle: Some(Arc::clone(&bp_handle)),
            active_slot_count: Arc::clone(&self.active_slot_count),
            target_bitrate_kbps: Arc::clone(&self.target_bitrate_kbps),
            budget_pause_rx,
        };
        let feedback_handle = SenderFeedbackHandle::new(
            display_id,
            self.delivery_feedback_enabled.load(Ordering::Acquire),
        )
        .with_relay_cap_policy(Arc::clone(&self.relay_cap_policy_kbps));
        let task = self.runtime.spawn(run_video_sender_with_slot_and_feedback(
            VideoSenderRunConfig {
                route: self.conn.clone(),
                backlog: Arc::clone(&backlog),
                video_notify: Arc::clone(&video_notify),
                preempt_notify: Arc::clone(&preempt_notify),
                on_idr_needed: hook,
                hooks,
                feedback: Some(feedback_handle.clone()),
                shutdown: cancel.clone(),
            },
        ));
        debug!(display_id, "Plane 2 为新屏幕创建独立发送槽位");
        DisplaySendSlot {
            backlog,
            video_notify,
            preempt_notify,
            skip_flag,
            budget_paused: AtomicBool::new(initially_paused),
            budget_pause_tx,
            bp_handle,
            feedback_handle,
            cancel,
            task,
            last_enqueue_at: now,
        }
    }

    /// 退役一个槽位：取消其发送协程、同步递减活跃槽位计数并将指标并入退役累计。
    /// 槽数已在摘除时更新，异步回收不能重复扣减。
    fn retire_slot(&self, display_id: u16, slot: DisplaySendSlot) {
        slot.cancel.cancel();
        slot.video_notify.notify_waiters();
        slot.preempt_notify.notify_waiters();
        let metrics = slot
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics();
        self.retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accumulate(&metrics);
        let mut retired = self
            .retired_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        retired.retain(|handle| !handle.is_finished());
        retired.push(slot.task);
        debug!(display_id, "Plane 2 屏幕发送槽位已退役");
    }

    /// 路由代次切换后立即隔离全部活跃显示队列：淘汰旧 epoch 待发帧（含旧 IDR），
    /// 保留已经属于新 epoch 的帧，并解除旧首帧排空保护；在唤醒发送协程前调用，避免旧帧被送入新链路。
    pub(crate) fn reset_backlogs_for_epoch(&self, epoch: u64) {
        let slots = self.lock_slots();
        for slot in slots.values() {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .reset_for_route_epoch(epoch);
        }
    }

    /// 将一帧推入其 `display_id` 专属队列、即时刷新背压水位并唤醒对应发送协程。
    /// 预算 paused 槽位直接返回被丢弃帧序号，不入队也不唤醒发送协程；恢复后首帧由宿主强制为 IDR。
    /// 入队时读取当前路由代次并标记帧所属 epoch；与 switch 的队列重置形成双向兜底，
    /// 防止发布新路由与帧入队竞态把旧 epoch 帧留在新链路队列中。
    pub(crate) fn enqueue(&self, frame: QueuedVideoFrame, is_keepalive: bool) -> Vec<u64> {
        let display_id = frame.header.display_id;
        let now = Instant::now();
        let mut retire: Vec<(u16, DisplaySendSlot)> = Vec::new();
        let evicted = {
            let mut slots = self.lock_slots();
            let idle: Vec<u16> = slots
                .iter()
                .filter(|(id, s)| {
                    **id != display_id
                        && !s.budget_paused.load(Ordering::Acquire)
                        && now.saturating_duration_since(s.last_enqueue_at)
                            >= DISPLAY_SLOT_IDLE_RETIRE
                })
                .map(|(id, _)| *id)
                .collect();
            for id in idle {
                if let Some(slot) = slots.remove(&id) {
                    retire.push((id, slot));
                }
            }
            if !slots.contains_key(&display_id) && slots.len() >= MAX_SEND_DISPLAY_SLOTS {
                let lru = slots
                    .iter()
                    .filter(|(_, slot)| !slot.budget_paused.load(Ordering::Acquire))
                    .min_by_key(|(_, s)| s.last_enqueue_at)
                    .map(|(id, _)| *id);
                if let Some(id) = lru
                    && let Some(slot) = slots.remove(&id)
                {
                    retire.push((id, slot));
                }
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = slots.entry(display_id) {
                entry.insert(self.spawn_slot(display_id, now));
                self.redistribute(&slots);
            } else if !retire.is_empty() {
                self.redistribute(&slots);
            }
            let Some(slot) = slots.get_mut(&display_id) else {
                return Vec::new();
            };
            slot.last_enqueue_at = now;
            if slot.budget_paused.load(Ordering::Acquire) {
                debug!(
                    display_id,
                    frame_seq = frame.header.frame_seq,
                    "Plane 2 预算 paused 槽位拒绝新帧入队"
                );
                vec![frame.header.frame_seq]
            } else {
                let (evicted, should_preempt, oldest_lag) = {
                    let mut backlog = slot
                        .backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let route_epoch = self.conn.epoch();
                    let evicted = backlog.push_for_epoch(frame, is_keepalive, route_epoch, now);
                    (
                        evicted,
                        backlog.should_preempt_in_flight(false)
                            || (backlog.is_still_in_flight()
                                && backlog.has_pending_motion_or_keyframe()),
                        backlog.oldest_pending_lag(now),
                    )
                };
                slot.bp_handle.report_lag(oldest_lag);
                if should_preempt {
                    slot.preempt_notify.notify_waiters();
                }
                slot.video_notify.notify_one();
                evicted
            }
        };
        for (id, slot) in retire {
            self.retire_slot(id, slot);
        }
        evicted
    }

    /// 退订屏幕时立即回收其发送槽位（幂等）；返回是否命中已存在槽位。
    /// 先归还被退订屏幕的份额，再在锁外停止发送任务。
    pub(crate) fn release_display(&self, display_id: u16) -> bool {
        let mut slots = self.lock_slots();
        let removed = slots.remove(&display_id);
        match removed {
            Some(slot) => {
                self.redistribute(&slots);
                drop(slots);
                self.retire_slot(display_id, slot);
                true
            }
            None => false,
        }
    }

    /// 返回当前处于“跳过 P 帧等待 IDR”状态的屏幕列表。
    pub(crate) fn skipping_displays(&self) -> Vec<u16> {
        let slots = self.lock_slots();
        let mut ids: Vec<u16> = slots
            .iter()
            .filter(|(_, s)| s.skip_flag.load(Ordering::Acquire))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// 唤醒全部发送协程。
    pub(crate) fn wake_all(&self) {
        for slot in self.lock_slots().values() {
            slot.video_notify.notify_one();
        }
    }

    /// 返回当前活跃发送槽位的屏幕列表（升序）。
    pub(crate) fn active_displays(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self.lock_slots().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// 返回指定屏幕槽位的指标快照（不存在时为 `None`）。
    pub(crate) fn display_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics()
        })
    }

    /// 聚合全部活跃槽位与已退役槽位的累计指标，得到连接级单调发送指标。
    pub(crate) fn aggregate_metrics(&self) -> VideoQueueMetrics {
        let mut total = *self
            .retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for slot in self.lock_slots().values() {
            let metrics = slot
                .backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics();
            total.accumulate(&metrics);
        }
        total
    }

    /// 关闭时取出全部发送协程句柄并清零活跃计数。
    pub(crate) fn drain_tasks(&self) -> Vec<JoinHandle<()>> {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        for (_, slot) in self.lock_slots().drain() {
            slot.cancel.cancel();
            slot.video_notify.notify_waiters();
            slot.preempt_notify.notify_waiters();
            handles.push(slot.task);
        }
        self.active_slot_count.store(0, Ordering::Release);
        handles.extend(
            self.retired_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..),
        );
        handles
    }

    /// `Drop` 兜底：直接中止全部发送协程，防止上层丢弃连接对象时泄漏任务。
    pub(crate) fn abort_all(&self) {
        for handle in self.drain_tasks() {
            handle.abort();
        }
    }
}
