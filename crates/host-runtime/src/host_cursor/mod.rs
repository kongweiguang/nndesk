//! 共用宿主光标状态、有界发布器与运行器身份；线缆发布和命令协调由 include 部分实现。
//!
//! @author kongweiguang

mod stream;

pub use stream::{
    CursorRegistryState, CursorRunnerSnapshot, CursorStreamState, InFlightCommand,
    MAX_PENDING_PRESENTATIONS, PendingDisplaySwitch, PendingPresentation, PendingPublication,
    PrimaryCursorConfig,
};

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use nndesk_media::{CursorCaptureBoundary, HostCursorCommandHandle, HostMediaRunner};
use nndesk_session_core::{
    AppError, ControlMessage, CursorCaptureMode, CursorMode, CursorObservation, CursorStreamScope,
    FEAT_CURSOR_PRESENTATION,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 光标模式控制端口同时暴露平台已应用状态，呈现边界不得与此混同。
pub trait CursorModeController {
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError>;
    fn applied_state(&self) -> (u64, CursorCaptureMode);
}

/// 判定对端扩展能力位，现代呈现与旧版形状不得同时发布。
pub fn peer_supports_cursor_presentation(feature_bits: u64) -> bool {
    feature_bits & FEAT_CURSOR_PRESENTATION != 0
}

/// 单个会话唯一的异步控制传输；返回值表示传输是否仍可继续服务后续消息。
pub type CursorTransport = Arc<
    dyn Fn(ControlMessage) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
>;

/// 会话级有界 FIFO 发布器句柄；生产者只在成功预留队列槽位后提交协调器回执。
#[derive(Clone)]
pub struct CursorPublisher {
    tx: mpsc::Sender<ControlMessage>,
    capacity_changed: Arc<Notify>,
    capacity_generation: Arc<(Mutex<u64>, Condvar)>,
    recovery_state: Arc<Mutex<Option<Weak<Mutex<CursorRegistryState>>>>>,
}

impl CursorPublisher {
    /// 构造队列两端，契约测试可直接控制接收侧以确定性模拟饱和和乱序。
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<ControlMessage>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                tx,
                capacity_changed: Arc::new(Notify::new()),
                capacity_generation: Arc::new((Mutex::new(0), Condvar::new())),
                recovery_state: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    /// 启动唯一串行消费者，取消会话或传输关闭时退出，不再派生独立补发任务。
    pub fn spawn(
        transport: CursorTransport,
        capacity: usize,
        cancel: CancellationToken,
    ) -> (Self, JoinHandle<()>) {
        let (publisher, mut rx) = Self::channel(capacity);
        let capacity_publisher = publisher.clone();
        let task = tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = cancel.cancelled() => break,
                    message = rx.recv() => match message {
                        Some(message) => message,
                        None => break,
                    },
                };
                capacity_publisher.notify_capacity();
                if !transport(message).await {
                    break;
                }
            }
        });
        (publisher, task)
    }

    /// 等待唯一消费者释放槽位，避免饱和时忙等或丢弃尚未交付的形状与可见性。
    pub async fn wait_for_capacity(&self) {
        let notified = self.capacity_changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.tx.capacity() > 0 {
            return;
        }
        notified.await;
    }
}

include!("../session_cursor_capacity.rs");

/// 主屏及所有副屏共享的光标协商、耐久发布和运行器代次注册表。
#[derive(Clone)]
pub struct HostCursorRegistry {
    pub state: Arc<Mutex<CursorRegistryState>>,
    pub changed: Arc<Notify>,
    pub reconcile_notify: Arc<Notify>,
}

impl Default for HostCursorRegistry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(CursorRegistryState::default())),
            changed: Arc::new(Notify::new()),
            reconcile_notify: Arc::new(Notify::new()),
        }
    }
}

impl HostCursorRegistry {
    /// 恢复互斥锁中毒状态，媒体热路径不因调用方 panic 永久拒绝服务。
    pub fn lock(&self) -> MutexGuard<'_, CursorRegistryState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 在状态锁内定位主屏或指定副屏，避免重复的显示器分支逻辑。
    pub fn stream_mut(
        state: &mut CursorRegistryState,
        display_id: u16,
    ) -> Option<&mut CursorStreamState> {
        if state.primary_display_id == Some(display_id) {
            state.primary.as_mut()
        } else {
            state.displays.get_mut(&display_id)
        }
    }

    /// 只读定位当前流，供代次检查和快照读取复用。
    pub fn stream_ref(state: &CursorRegistryState, display_id: u16) -> Option<&CursorStreamState> {
        if state.primary_display_id == Some(display_id) {
            state.primary.as_ref()
        } else {
            state.displays.get(&display_id)
        }
    }

    /// 配置主屏协商状态并返回应写入首帧采集配置的计划形态。
    pub fn configure_primary(&self, config: PrimaryCursorConfig<'_>) -> CursorCaptureMode {
        let PrimaryCursorConfig {
            display_id,
            binding_generation,
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        } = config;
        let mut state = self.lock();
        state.peer_supported = peer_supported;
        state.privacy_active = privacy_active;
        state.view_only = view_only;
        state.primary_display_id = Some(display_id);
        state.next_binding_generation = state
            .next_binding_generation
            .max(binding_generation.saturating_add(1));
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation,
            },
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        );
        let planned = stream.applied_mode;
        state.primary = Some(stream);
        state.pending_display_switch = None;
        state.pending_capture_reconcile = false;
        planned
    }

    /// 为副屏分配稳定绑定代次；重建复用代次，退订后重新订阅才分配新代次。
    pub fn prepare_display(
        &self,
        display_id: u16,
        requested_mode: CursorMode,
        backend_label: &str,
    ) -> (CursorCaptureMode, bool) {
        let mut state = self.lock();
        let privacy_active = state.privacy_active;
        let view_only = state.view_only;
        let peer_supported = state.peer_supported;
        if let Some(stream) = Self::stream_mut(&mut state, display_id) {
            let changed = stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
            let planned = stream
                .coordinator
                .plan_capture_mode(requested_mode, privacy_active)
                .capture_mode;
            if changed && stream.mailbox.is_none() {
                stream.applied_mode = planned;
            }
            if changed {
                state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
                state.pending_capture_reconcile = true;
                self.reconcile_notify.notify_one();
            }
            return (planned, changed);
        }
        state.next_binding_generation = state.next_binding_generation.saturating_add(1).max(1);
        let binding_generation = state.next_binding_generation;
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation,
            },
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        );
        let planned = stream.applied_mode;
        state.displays.insert(display_id, stream);
        if state.desired_policy_revision > 0 {
            state.pending_capture_reconcile = true;
            self.reconcile_notify.notify_one();
        }
        (planned, true)
    }

    /// 返回主屏显示器 ID，供主屏邮箱泵和重建路径定位同一流。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.lock().primary_display_id
    }

    /// 返回当前 runner 代次，视频桥和泵必须携带该值，过期回调一律拒绝。
    pub fn runner_generation(&self, display_id: u16) -> Option<u64> {
        let state = self.lock();
        Self::stream_ref(&state, display_id).map(|stream| stream.runner_generation)
    }

    /// 将全局 Profile 的光标模式传播到主屏和全部副屏，返回是否确有变化。
    pub fn set_requested_mode(&self, requested_mode: CursorMode) -> bool {
        let mut state = self.lock();
        let mut changed = false;
        if let Some(stream) = state.primary.as_mut() {
            changed |= stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
        }
        for stream in state.displays.values_mut() {
            changed |= stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
        }
        state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
        state.pending_capture_reconcile = true;
        drop(state);
        self.changed.notify_one();
        self.reconcile_notify.notify_one();
        changed
    }

    /// 更新物理隐私状态；只有实际变化才触发主副屏重新规划。
    pub fn set_privacy_active(&self, active: bool) -> bool {
        let mut state = self.lock();
        if state.privacy_active == active {
            return false;
        }
        state.privacy_active = active;
        state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
        state.pending_capture_reconcile = true;
        drop(state);
        self.changed.notify_one();
        self.reconcile_notify.notify_one();
        true
    }

    /// 绑定会话唯一发布器并唤醒耐久待发表的泵。
    pub fn attach_publisher(&self, publisher: CursorPublisher) {
        publisher.attach_recovery(Arc::downgrade(&self.state));
        self.lock().publisher = Some(publisher);
        self.changed.notify_one();
    }
}

include!("../session_cursor_reconciliation.rs");
include!("../session_cursor_publication.rs");
include!("../session_cursor_wire.rs");
include!("../session_cursor.rs");
include!("../session_cursor_primary_attach.rs");
