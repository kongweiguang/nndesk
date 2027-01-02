//! 共享异步任务执行器与有界关闭截止时间（`ShutdownDeadline`），彻底隔离 UI 与具体运行时，并防止僵尸任务残留。
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::task::JoinHandle;

use crate::error::AppError;

/// 全局共享的绝对关闭截止时间，所有子系统（采集、编码、解码、Iroh 连接、虚拟屏还原）共享同一预算。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShutdownDeadline {
    deadline: Instant,
}

impl ShutdownDeadline {
    /// 从当前时刻加上给定预算构造绝对截止时间。
    pub fn from_timeout(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
        }
    }

    /// 从已有绝对时刻构造截止时间，适用于跨子系统透传同一预算。
    pub fn at(deadline: Instant) -> Self {
        Self { deadline }
    }

    /// 返回底层绝对 `Instant`，供端口方法签名的 `deadline` 参数直接传入。
    pub fn as_instant(&self) -> Instant {
        self.deadline
    }

    /// 返回距离截止时刻的剩余时间，已过期时饱和归零。
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// 判断当前是否已到达或超过截止时刻。
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// 返回当前截止时间与另一截止时间中更早的一个，避免下游擅自拉长关闭上限。
    pub fn earlier(self, other: Self) -> Self {
        Self {
            deadline: self.deadline.min(other.deadline),
        }
    }
}

/// 装箱后的异步任务 Future 类型，供 `ApplicationTaskExecutor` 保持对象安全。
pub type BoxedTaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// 已派发后台任务的轻量控制句柄，支持即时取消与状态查询。
#[derive(Clone)]
pub struct TaskHandle {
    id: u64,
    name: Arc<str>,
    abort_fn: Arc<dyn Fn() + Send + Sync>,
    is_finished_fn: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl TaskHandle {
    /// 返回任务唯一编号。
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 返回任务诊断名称，用于超时关闭时精准定位滞留任务。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 主动取消该任务。
    pub fn abort(&self) {
        (self.abort_fn)();
    }

    /// 判断该任务是否已结束。
    pub fn is_finished(&self) -> bool {
        (self.is_finished_fn)()
    }
}

/// 应用层共享任务执行器抽象：UI 层仅依赖此 Trait 派发后台用例，严禁直接依赖 `tokio`。
#[async_trait::async_trait]
pub trait ApplicationTaskExecutor: Send + Sync {
    /// 在共享后台运行时派发具名异步任务并返回可取消句柄。
    fn spawn_boxed(&self, name: &'static str, future: BoxedTaskFuture) -> TaskHandle;

    /// 在阻塞线程池运行 CPU 密集或同步平台操作，避免饿死异步 I/O 线程。
    fn spawn_blocking_boxed(
        &self,
        name: &'static str,
        work: Box<dyn FnOnce() + Send + 'static>,
    ) -> TaskHandle;

    /// 返回当前尚未结束的受管任务数量，用于诊断与测试断言无任务泄漏。
    fn active_task_count(&self) -> usize;

    /// 按统一绝对截止时间优雅等待并强制取消超时滞留任务，保证退出零僵尸线程。
    async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError>;
}

struct TrackedTask {
    id: u64,
    name: &'static str,
    handle: JoinHandle<()>,
}

/// 基于 `tokio::runtime::Handle` 的生产级共享执行器，追踪全部受管任务并强制有界关闭。
pub struct TokioTaskExecutor {
    runtime: tokio::runtime::Handle,
    next_id: AtomicU64,
    tasks: Mutex<Vec<TrackedTask>>,
}

impl TokioTaskExecutor {
    /// 绑定调用方传入的 Tokio 运行时句柄（由 `nndesk-desktop` / `nndesk-host` 组合根统一拥有）。
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            next_id: AtomicU64::new(1),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// 清理已完成的历史任务句柄，防止长跑进程中追踪列表随时间线性增长。
    fn prune_finished(tasks: &mut Vec<TrackedTask>) {
        tasks.retain(|entry| !entry.handle.is_finished());
    }

    /// 将 `JoinHandle` 注册到受管表并构造可取消 `TaskHandle`。
    fn register(&self, name: &'static str, handle: JoinHandle<()>) -> TaskHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let abort_handle = handle.abort_handle();
        let abort_for_fn = abort_handle.clone();
        let finished_for_fn = abort_handle;

        let mut guard = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_finished(&mut guard);
        guard.push(TrackedTask { id, name, handle });

        TaskHandle {
            id,
            name: Arc::from(name),
            abort_fn: Arc::new(move || abort_for_fn.abort()),
            is_finished_fn: Arc::new(move || finished_for_fn.is_finished()),
        }
    }
}

#[async_trait::async_trait]
impl ApplicationTaskExecutor for TokioTaskExecutor {
    fn spawn_boxed(&self, name: &'static str, future: BoxedTaskFuture) -> TaskHandle {
        let handle = self.runtime.spawn(future);
        self.register(name, handle)
    }

    fn spawn_blocking_boxed(
        &self,
        name: &'static str,
        work: Box<dyn FnOnce() + Send + 'static>,
    ) -> TaskHandle {
        let handle = self.runtime.spawn_blocking(work);
        self.register(name, handle)
    }

    fn active_task_count(&self) -> usize {
        let mut guard = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_finished(&mut guard);
        guard.len()
    }

    async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let pending = {
            let mut guard = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
            Self::prune_finished(&mut guard);
            std::mem::take(&mut *guard)
        };
        if pending.is_empty() {
            return Ok(());
        }

        // 先为所有在途任务发出协作取消信号，再在共享截止时间内等待全部退出。
        for task in &pending {
            task.handle.abort();
        }

        let mut timed_out = Vec::new();
        for task in pending {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                if !task.handle.is_finished() {
                    timed_out.push(format!("{}#{}", task.name, task.id));
                }
                continue;
            }
            match tokio::time::timeout(remaining, task.handle).await {
                Ok(_) => {}
                Err(_) => timed_out.push(format!("{}#{}", task.name, task.id)),
            }
        }

        if timed_out.is_empty() {
            Ok(())
        } else {
            Err(AppError::Timeout(format!(
                "以下受管任务未在关闭截止时间内退出：{}",
                timed_out.join(", ")
            )))
        }
    }
}
