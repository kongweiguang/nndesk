//! Plane 2 按 `display_id` 独立分槽的视频发送枢纽（集成多订阅者 `VideoDisplayBackpressureHub`）。
//!
//! 每个 `display_id` 拥有独立待发队列、独立发送协程（独立 GoP Uni-Stream、`draining_gop` 与 IDR 需求状态机）、
//! 独立背压槽位句柄及按屏 `DisplayIdrNeededCallback`；退订屏幕时回收其整个槽位。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::multiplexer_sidecar::MediaRoute;
use nndesk_proto::domain::stream::DisplayBudgetAssignment;
use nndesk_session_core::ports::transport::VideoSendBackpressureToken;
use tokio::{
    runtime::Handle,
    sync::{Notify, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub use crate::video_backpressure_hub::{
    DisplaySlotBackpressureHandle, VideoDisplayBackpressureHub,
};
use crate::{
    abr_config::RelayCapPolicy,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_sender::{
        BudgetPauseState, IdrNeededCallback, SenderFeedbackHandle, encode_relay_cap_policy,
    },
};

/// 按屏幕精确索要 IDR 的回调签名（参数为断链屏幕的 `display_id`）。
pub type DisplayIdrNeededCallback = Arc<dyn Fn(u16) + Send + Sync>;

/// 单连接最多同时维持的发送槽位数；超过时回收最久未入队的槽位，防止异常 `display_id` 泄漏协程。
pub const MAX_SEND_DISPLAY_SLOTS: usize = 16;
/// 屏幕槽位持续无新帧入队超过该时长即自动退役（覆盖切屏后旧 `display_id` 遗留的催促风暴）。
pub const DISPLAY_SLOT_IDLE_RETIRE: Duration = Duration::from_secs(5);

pub(crate) struct DisplaySendSlot {
    pub(crate) backlog: Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) video_notify: Arc<Notify>,
    pub(crate) preempt_notify: Arc<Notify>,
    pub(crate) skip_flag: Arc<AtomicBool>,
    /// 是否被统一显示预算暂停；枢纽入队与空闲退役都读取该标志，发送协程无新帧可处理。
    pub(crate) budget_paused: AtomicBool,
    /// 向发送协程发布单调暂停状态，generation 使 watch 合并后的快速暂停恢复仍可被检测。
    pub(crate) budget_pause_tx: watch::Sender<BudgetPauseState>,
    pub(crate) bp_handle: Arc<DisplaySlotBackpressureHandle>,
    pub(crate) feedback_handle: SenderFeedbackHandle,
    pub(crate) cancel: CancellationToken,
    pub(crate) task: JoinHandle<()>,
    pub(crate) last_enqueue_at: Instant,
}

/// 共享的 IDR 回调注册槽：显式按屏回调优先，未注册时回退旧版无参回调（保持旧组合根行为兼容）。
#[derive(Clone, Default)]
pub(crate) struct IdrCallbackSlots {
    pub(crate) legacy: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    pub(crate) per_display: Arc<StdRwLock<Option<DisplayIdrNeededCallback>>>,
}

impl IdrCallbackSlots {
    /// 为指定屏幕派发一次 IDR 需求：优先调用按屏回调，否则回退旧版广播式回调。
    pub(crate) fn fire(&self, display_id: u16) {
        let per_display = self
            .per_display
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = per_display {
            cb(display_id);
            return;
        }
        let legacy = self
            .legacy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = legacy {
            cb();
        }
    }
}

/// 按屏幕分槽的 Plane 2 发送枢纽：惰性为新 `display_id` 创建独立队列、背压槽位与发送协程。
pub(crate) struct VideoSendHub {
    pub(crate) conn: MediaRoute,
    pub(crate) config: VideoQueueConfig,
    pub(crate) runtime: Handle,
    pub(crate) shutdown: CancellationToken,
    pub(crate) callbacks: IdrCallbackSlots,
    pub(crate) backpressure_hub: StdRwLock<Arc<VideoDisplayBackpressureHub>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
    /// 无锁共享活跃 `RelayCapPolicy`：`0 => PublicDefault`，非零为归一化自定义上限（kbps）。
    pub(crate) relay_cap_policy_kbps: Arc<AtomicU32>,
    pub(crate) delivery_feedback_enabled: Arc<AtomicBool>,
    /// 权威快照中的真实主屏；尚未接入快照时才回退为已注册槽位中的最小 ID。
    pub(crate) primary_display_id: StdMutex<Option<u16>>,
    /// 编码端本轮重配产生的权威拓扑；存在时禁止发送端另行推算主屏和暂停集合。
    pub(crate) authoritative_budget:
        StdMutex<Option<nndesk_proto::domain::stream::DisplayBudgetAssignment>>,
    pub(crate) slots: StdMutex<HashMap<u16, DisplaySendSlot>>,
    pub(crate) retired_metrics: StdMutex<VideoQueueMetrics>,
    pub(crate) retired_tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl VideoSendHub {
    /// 创建空发送枢纽；必须在 Tokio 运行时上下文内调用以捕获 `Handle`。
    /// 权威快照初始为 `None`，仅为尚未接入宿主的旧调用保留兜底；首次重配后统一切换到权威拓扑。
    pub(crate) fn new(
        conn: MediaRoute,
        config: VideoQueueConfig,
        shutdown: CancellationToken,
        callbacks: IdrCallbackSlots,
    ) -> Self {
        Self {
            conn,
            config,
            runtime: Handle::current(),
            shutdown,
            callbacks,
            backpressure_hub: StdRwLock::new(VideoDisplayBackpressureHub::new()),
            active_slot_count: Arc::new(AtomicUsize::new(0)),
            target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
            relay_cap_policy_kbps: Arc::new(AtomicU32::new(0)),
            delivery_feedback_enabled: Arc::new(AtomicBool::new(false)),
            primary_display_id: StdMutex::new(None),
            authoritative_budget: StdMutex::new(None),
            slots: StdMutex::new(HashMap::new()),
            retired_metrics: StdMutex::new(VideoQueueMetrics::default()),
            retired_tasks: StdMutex::new(Vec::new()),
        }
    }

    /// 获取屏幕槽位表互斥锁（容忍中毒恢复以保障退出清理不崩溃）。
    pub(crate) fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<u16, DisplaySendSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 返回当前绑定的多订阅者背压聚合中心句柄。
    pub(crate) fn backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.backpressure_hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 绑定跨会话共享的 `VideoDisplayBackpressureHub`，并将当前所有活跃屏幕发送槽位无缝迁移过去。
    pub(crate) fn set_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        *self
            .backpressure_hub
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&hub);
        for slot in self.lock_slots().values() {
            slot.bp_handle.rebind_hub(Arc::clone(&hub));
        }
    }

    /// 获取指定 `display_id` 的跨层编码背压令牌。
    pub(crate) fn backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.backpressure_hub().token_for_display(display_id)
    }

    /// 按双边 `FEAT_VIDEO_DELIVERY_FEEDBACK` 协商结果开关所有活跃槽位的交付反馈估计器。
    pub(crate) fn set_delivery_feedback_enabled(&self, enabled: bool) {
        self.delivery_feedback_enabled
            .store(enabled, Ordering::Release);
        for slot in self.lock_slots().values() {
            slot.feedback_handle.set_enabled(enabled);
        }
    }

    /// 无锁更新本连接活跃 `RelayCapPolicy`，即时生效于所有已建与新建显示槽的 `sample_rb_bps`。
    ///
    /// 采用原子 `AtomicU32`（`0 => PublicDefault`）共享，避免热路径 ABR tick 获取槽位互斥锁。
    pub(crate) fn set_relay_cap_policy(&self, policy: RelayCapPolicy) {
        self.relay_cap_policy_kbps
            .store(encode_relay_cap_policy(policy), Ordering::Release);
    }

    /// 将入站 `DatagramPacket::VideoDeliveryFeedback` 路由至对应 `display_id` 发送槽位。
    ///
    /// 若 `R_b` 更新或单调确认帧号前进，立即唤醒发送主循环与写前预算等待器以尽快核销借债并解除背压。
    pub(crate) fn ingest_delivery_feedback(
        &self,
        packet: &nndesk_proto::DatagramPacket,
        now: Instant,
    ) -> bool {
        let nndesk_proto::DatagramPacket::VideoDeliveryFeedback { display_id, .. } = packet else {
            return false;
        };
        let target = self.lock_slots().get(display_id).map(|slot| {
            (
                slot.feedback_handle.clone(),
                Arc::clone(&slot.video_notify),
                Arc::clone(&slot.preempt_notify),
            )
        });
        match target {
            Some((handle, video_notify, preempt_notify)) => {
                let (rb_updated, seq_advanced) = handle.ingest_datagram_with_wakeup(packet, now);
                if rb_updated || seq_advanced {
                    video_notify.notify_one();
                    preempt_notify.notify_one();
                }
                rb_updated
            }
            None => false,
        }
    }

    /// 同步更新本连接视频目标码率（kbps），并作为后续新建屏幕槽位的预算依据。
    /// 权威快照存在时槽位仍按该快照执行，避免旧兜底逻辑反向覆盖编码端拓扑。
    /// 在槽位锁内发布连接总量，避免并发增删覆盖最新分配。
    pub(crate) fn set_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        let slots = self.lock_slots();
        self.target_bitrate_kbps
            .store(bitrate_kbps, Ordering::Release);
        self.redistribute(&slots);
    }

    /// 接入编码端本轮权威分配，并在槽位锁内同步连接总量、真实主屏及全部既有槽位。
    ///
    /// 锁顺序固定为 `slots → authoritative_budget / primary_display_id`；发布守卫在进入
    /// `redistribute` 前释放，避免同一线程重复锁死，同时槽位锁阻止新槽位穿过本次快照。
    pub(crate) fn apply_display_budget(&self, assignment: &DisplayBudgetAssignment) {
        let slots = self.lock_slots();
        *self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(assignment.clone());
        self.target_bitrate_kbps
            .store(assignment.total_bitrate_kbps, Ordering::Release);
        *self
            .primary_display_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(assignment.primary_display_id);
        self.redistribute(&slots);
    }

    /// 按权威快照计算单个槽位的暂停状态与码率，只有 `active_display_ids` 成员允许发送。
    ///
    /// 设计约束：`paused_display_ids` 只是编码端的原因列表，不能作为发送放行白名单；
    /// 快照外未登记槽位必须保持暂停，直到后续权威快照显式接纳，避免绕过活动屏预算上限。
    pub(crate) fn authoritative_slot_budget(
        assignment: &DisplayBudgetAssignment,
        display_id: u16,
    ) -> (bool, u32) {
        let paused = !assignment.active_display_ids.contains(&display_id);
        let bitrate_kbps = if paused {
            0
        } else if display_id == assignment.primary_display_id {
            assignment.primary_bitrate_kbps
        } else {
            assignment.secondary_bitrate_kbps
        };
        (paused, bitrate_kbps)
    }

    /// 统一落地单槽预算，复用单调 watch 发布、paused 积压清理及背压归零，防止两条分配路径漂移。
    ///
    /// 锁序约束：暂停先清队列并锁定水印；恢复先在 backlog 锁内武装参考链，再释放 atomic 并发布
    /// watch。发送协程被唤醒后仍需该锁，因此不可能读到尚未武装的恢复队列。
    fn apply_slot_budget(slot: &DisplaySendSlot, paused: bool, bitrate_kbps: u32) {
        let was_paused = slot.budget_paused.load(Ordering::Acquire);
        // 槽位锁串行化所有发布方，先计算本次状态，确保队列归属与 watch 发布使用同一 generation。
        let current_state = *slot.budget_pause_tx.borrow();
        let next_state = current_state.transition(paused);
        let mut backlog = slot
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if paused && !was_paused {
            backlog.on_hub_budget_pause(next_state.generation);
        } else if was_paused && !paused {
            backlog.on_hub_budget_resume(next_state.generation);
        }
        backlog.update_target_bitrate(bitrate_kbps);
        if was_paused != paused {
            slot.budget_paused.store(paused, Ordering::Release);
            slot.budget_pause_tx.send_if_modified(|current| {
                if *current == next_state {
                    false
                } else {
                    *current = next_state;
                    true
                }
            });
        }
        drop(backlog);
        if paused && !was_paused {
            slot.bp_handle.report_lag(Duration::ZERO);
        }
    }

    /// 增删槽位也会改变单屏预算，无需等待下一次 ABR 决策。
    ///
    /// 设计原因：权威快照存在时严格消费编码端的 `active_display_ids` 白名单，暂停原因列表不参与放行；
    /// 只有独立测试等尚未接入宿主的旧调用才保留 `plan_display_budgets` 兜底。暂停槽位在切换瞬间
    /// 清空旧积压并拒绝后续入队，恢复后先固定历史水印，再由宿主 IDR 重建参考链。
    pub(crate) fn redistribute(&self, slots: &HashMap<u16, DisplaySendSlot>) {
        let authoritative = self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(assignment) = authoritative {
            self.active_slot_count.store(
                assignment.active_display_ids.len().max(1),
                Ordering::Release,
            );
            for (&display_id, slot) in slots {
                let (paused, bitrate_kbps) =
                    Self::authoritative_slot_budget(&assignment, display_id);
                Self::apply_slot_budget(slot, paused, bitrate_kbps);
            }
            return;
        }
        if slots.is_empty() {
            self.active_slot_count.store(0, Ordering::Release);
            return;
        }
        let mut ordered: Vec<_> = slots.iter().collect();
        let mut primary_guard = self
            .primary_display_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fallback_primary = slots.keys().min().copied().unwrap_or(0);
        let primary_display_id = (*primary_guard)
            .filter(|display_id| slots.contains_key(display_id))
            .unwrap_or(fallback_primary);
        *primary_guard = Some(primary_display_id);
        drop(primary_guard);
        ordered.sort_by_key(|(display_id, _)| (**display_id != primary_display_id, **display_id));
        let plan = nndesk_proto::domain::stream::plan_display_budgets(
            self.target_bitrate_kbps(),
            slots.len(),
            60,
        );
        self.active_slot_count
            .store(plan.active_stream_count(), Ordering::Release);
        for (index, (_, slot)) in ordered.into_iter().enumerate() {
            let paused = index > plan.active_secondary_count;
            let bitrate_kbps = if paused {
                0
            } else if index == 0 {
                plan.primary_bitrate_kbps
            } else {
                plan.secondary_bitrate_kbps
            };
            Self::apply_slot_budget(slot, paused, bitrate_kbps);
        }
    }

    /// 返回当前显式同步的目标码率（kbps，未显式设置时为 `0`，由发送协程按实时链路吞吐自动驱动）。
    pub(crate) fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps.load(Ordering::Acquire)
    }

    /// 查询指定活跃屏幕槽位针对给定待发帧计算出的实时传输预算（槽位尚未创建时返回 `None`）。
    pub(crate) fn display_frame_budget(
        &self,
        display_id: u16,
        frame: &QueuedVideoFrame,
    ) -> Option<Duration> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .frame_budget(frame)
        })
    }
}
