//! 按目标窗口隔离的有界异步激活执行器（`standalone_activation` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_protocol::AppWindowPauseReason as Pause;

use super::{ActivationOutcome, ActivationRequest};

/// 激活目标的最大隔离槽数；超出时拒绝新目标，绝不让卡死窗口拖垮整条 Session。
pub(crate) const MAX_ACTIVATION_TARGETS: usize = 8;
const MAX_ACTIVATION_RESULTS: usize = 256;
/// 空闲 worker 的自动回收期限；新目标满槽提交也会提前回收空闲槽位。
const ACTIVATION_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// worker 执行前复验的取消、桌面和窗口实例条件。
pub(crate) type ActivationValidator = Arc<dyn Fn() -> bool + Send + Sync>;
/// 可注入的激活执行闭包，生产接 Win32，测试接确定性假后端。
pub(crate) type ActivationExecute = Arc<dyn Fn(ActivationTask) -> ActivationOutcome + Send + Sync>;

/// 已提交的激活任务；任何阶段都可检查取消和绝对截止时间。
#[derive(Clone)]
pub(crate) struct ActivationTask {
    pub(super) request: ActivationRequest,
    pub(super) deadline: Instant,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) validate: ActivationValidator,
}

impl ActivationTask {
    /// 返回任务完整身份，执行闭包不得只依赖裸 HWND。
    pub(crate) fn request(&self) -> ActivationRequest {
        self.request
    }

    /// 查询调用方是否已撤销此请求。
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// 查询绝对截止时间是否已经到达。
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// 执行前统一复验取消、截止时间和当前窗口/桌面事实。
    pub(super) fn valid(&self, now: Instant) -> bool {
        !self.is_cancelled() && !self.expired(now) && (self.validate)()
    }
}

#[derive(Clone, Copy)]
struct ActivationResult {
    deadline: Instant,
    outcome: ActivationOutcome,
}

pub(super) struct TargetWorker {
    id: u64,
    sender: mpsc::SyncSender<ActivationTask>,
    current_cancel: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
}

pub(super) struct ExecutorShared {
    execute: ActivationExecute,
    pub(super) workers: Mutex<HashMap<u64, TargetWorker>>,
    cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    results: Mutex<BTreeMap<u64, ActivationResult>>,
    idle_timeout: Duration,
    next_worker_id: AtomicU64,
}

/// 按目标隔离的有界异步激活执行器；提交和结果消费均不等待 worker。
pub(crate) struct ActivationExecutor {
    pub(super) shared: Arc<ExecutorShared>,
}

impl ActivationExecutor {
    /// 使用可注入执行闭包创建执行器，测试无需真实窗口或睡眠。
    pub(crate) fn new(execute: ActivationExecute) -> Self {
        Self::with_idle_timeout(execute, ACTIVATION_WORKER_IDLE_TIMEOUT)
    }

    /// 可配置空闲回收期限；生产使用默认值，回归测试可缩短以验证自动退出。
    pub(crate) fn with_idle_timeout(execute: ActivationExecute, idle_timeout: Duration) -> Self {
        Self {
            shared: Arc::new(ExecutorShared {
                execute,
                workers: Mutex::new(HashMap::new()),
                cancels: Mutex::new(HashMap::new()),
                results: Mutex::new(BTreeMap::new()),
                idle_timeout,
                next_worker_id: AtomicU64::new(1),
            }),
        }
    }

    /// 以有界 try_send 提交任务；满槽前先回收已退出/空闲 worker，避免永久占满目标槽位。
    pub(crate) fn submit(
        &self,
        request: ActivationRequest,
        deadline: Instant,
        validate: ActivationValidator,
    ) -> bool {
        if request.request_id == 0
            || request.handle == 0
            || request.window_instance.handle != request.handle
            || deadline <= Instant::now()
        {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let task = ActivationTask {
            request,
            deadline,
            cancel: cancel.clone(),
            validate,
        };
        let handle = request.handle;
        let mut workers = self
            .shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(worker) = workers.get_mut(&handle) {
            worker.pending.fetch_add(1, Ordering::AcqRel);
            if worker.sender.try_send(task).is_err() {
                worker.pending.fetch_sub(1, Ordering::AcqRel);
                let dead = !worker.alive.load(Ordering::Acquire);
                if dead {
                    workers.remove(&handle);
                }
                return false;
            }
            let previous = std::mem::replace(&mut worker.current_cancel, cancel.clone());
            previous.store(true, Ordering::Release);
        } else {
            if workers.len() >= MAX_ACTIVATION_TARGETS {
                workers.retain(|_, worker| {
                    worker.alive.load(Ordering::Acquire)
                        && worker.pending.load(Ordering::Acquire) != 0
                });
            }
            if workers.len() >= MAX_ACTIVATION_TARGETS {
                return false;
            }
            let worker_id = self.shared.next_worker_id.fetch_add(1, Ordering::Relaxed);
            let (sender, receiver) = mpsc::sync_channel(1);
            let pending = Arc::new(AtomicUsize::new(1));
            let alive = Arc::new(AtomicBool::new(true));
            let shared = Arc::clone(&self.shared);
            let worker_pending = Arc::clone(&pending);
            let worker_alive = Arc::clone(&alive);
            if thread::Builder::new()
                .name(format!("activation-{handle}"))
                .spawn(move || {
                    Self::run_worker(
                        receiver,
                        shared,
                        handle,
                        worker_id,
                        worker_pending,
                        worker_alive,
                    )
                })
                .is_err()
            {
                return false;
            }
            if sender.try_send(task).is_err() {
                return false;
            }
            workers.insert(
                handle,
                TargetWorker {
                    id: worker_id,
                    sender,
                    current_cancel: cancel.clone(),
                    pending,
                    alive,
                },
            );
        }
        drop(workers);
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(request.request_id, cancel);
        true
    }

    /// 目标 worker 串行执行本窗口任务；退出时只清理仍属于自己的槽位。
    pub(super) fn run_worker(
        receiver: mpsc::Receiver<ActivationTask>,
        shared: Arc<ExecutorShared>,
        handle: u64,
        worker_id: u64,
        pending: Arc<AtomicUsize>,
        alive: Arc<AtomicBool>,
    ) {
        Self::worker_loop(&receiver, &shared, handle, worker_id, &pending);
        alive.store(false, Ordering::Release);
        let mut workers = shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if workers
            .get(&handle)
            .is_some_and(|worker| worker.id == worker_id)
        {
            workers.remove(&handle);
        }
    }

    /// 空闲超时后加锁复核槽位归属与通道空状态，避免旧 worker 误删新槽位或丢任务。
    pub(super) fn worker_loop(
        receiver: &mpsc::Receiver<ActivationTask>,
        shared: &ExecutorShared,
        handle: u64,
        worker_id: u64,
        pending: &AtomicUsize,
    ) {
        loop {
            let task = match receiver.recv_timeout(shared.idle_timeout) {
                Ok(task) => task,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut workers = shared
                        .workers
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    if !workers
                        .get(&handle)
                        .is_some_and(|worker| worker.id == worker_id)
                    {
                        return;
                    }
                    match receiver.try_recv() {
                        Ok(task) => {
                            drop(workers);
                            Self::process_task(shared, task, pending);
                            continue;
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            workers.remove(&handle);
                            return;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            workers.remove(&handle);
                            return;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            Self::process_task(shared, task, pending);
        }
    }

    /// 执行单个任务并在结果落盘前标记 worker 空闲，允许满槽提交立即回收旧槽位。
    pub(super) fn process_task(
        shared: &ExecutorShared,
        task: ActivationTask,
        pending: &AtomicUsize,
    ) {
        let request_id = task.request.request_id;
        let deadline = task.deadline;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::execute_task(shared, &task)
        }))
        .unwrap_or_else(|_| ActivationOutcome::failed(Pause::CaptureError));
        pending.fetch_sub(1, Ordering::AcqRel);
        let mut results = shared
            .results
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if results.len() >= MAX_ACTIVATION_RESULTS
            && let Some(oldest) = results.keys().next().copied()
        {
            results.remove(&oldest);
        }
        results.insert(request_id, ActivationResult { deadline, outcome });
    }

    /// 执行前后都检查身份与截止时间，过期成功不得冒充当前请求结果。
    pub(super) fn execute_task(
        shared: &ExecutorShared,
        task: &ActivationTask,
    ) -> ActivationOutcome {
        if !task.valid(Instant::now()) {
            return ActivationOutcome::failed(Pause::FocusLost);
        }
        let outcome = (shared.execute)(task.clone());
        if task.is_cancelled() || task.expired(Instant::now()) {
            ActivationOutcome::failed(Pause::FocusLost)
        } else {
            outcome
        }
    }

    /// 非阻塞领取指定 request_id 的结果，其他会话的结果不会被误删。
    pub(crate) fn take_result(&self, request_id: u64) -> Option<ActivationOutcome> {
        let mut results = self.shared.results.try_lock().ok()?;
        let now = Instant::now();
        let expired: Vec<u64> = results
            .iter()
            .filter(|(_, result)| {
                now.saturating_duration_since(result.deadline) > Duration::from_secs(1)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            results.remove(&id);
            self.shared
                .cancels
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
        }
        let result = results.remove(&request_id).map(|result| result.outcome);
        if result.is_some() {
            self.shared
                .cancels
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&request_id);
        }
        result
    }

    /// 撤销指定请求；worker 在下一条 Win32 阶段前就会观察到该标记。
    pub(crate) fn cancel(&self, request_id: u64) {
        let flag = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&request_id);
        if let Some(flag) = flag {
            flag.store(true, Ordering::Release);
        }
    }

    /// 撤销指定目标的当前任务，不影响其他目标 worker。
    pub(crate) fn cancel_window(&self, handle: u64) {
        let worker = self
            .shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&handle)
            .map(|worker| worker.current_cancel.clone());
        if let Some(worker) = worker {
            worker.store(true, Ordering::Release);
        }
    }
}
