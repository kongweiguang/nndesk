//! Windows 物理键鼠锁定专用 OS 线程服务、owner 隔离账本与自动恢复重试。
//!
//! 设计原因：Win32 `BlockInput(TRUE/FALSE)` 要求由锁定同一 OS 线程解除，且 `SendInput` 在
//! `BlockInput(TRUE)` 期间也必须调用同一线程才能正确更新输入状态。服务优先把 OS 调用注入到
//! `WinSendInputWorker` 线程；未注入时才退回自建专用线程。账本严格区分正常持有 owner 与
//! 已撤销但解除失败待重试 owner，避免一个会话的恢复重试误解另一个有效会话的锁。
//!
//! @author kongweiguang

mod worker;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
};

use nndesk_session_core::ports::system::PlatformInputLockExecutor;

use self::worker::{WorkerContext, run_lock_worker};
use crate::error::InfraError;

/// 物理输入锁账本快照：用于诊断、回归测试与恢复责任审计。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalInputLockLedger {
    /// 当前 OS 层面是否仍实际锁定（只有确认解除成功才清零）。
    pub held: bool,
    /// 当前仍有效的正常锁定 owner 集合。
    pub owners: BTreeSet<String>,
    /// 已撤销但解除失败、仍需恢复的 owner 集合（与有效 owner 隔离）。
    pub recovery_owners: BTreeSet<String>,
    /// 最近一次解除失败的可读原因。
    pub last_release_error: Option<String>,
    /// 最近一次调用 OS 的线程名称标识（仅用于可观测性与测试断言）。
    pub owning_thread: Option<String>,
}

impl PhysicalInputLockLedger {
    /// 当前物理输入锁是否实际持有。
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// 是否存在已撤销但尚未确认解除的恢复异常；正常锁定时为 false。
    pub fn recovery_pending(&self) -> bool {
        !self.recovery_owners.is_empty()
    }

    /// 指定 owner 是否仍有解除失败待恢复责任（供按会话 ACK 精确上报）。
    pub fn recovery_pending_for_owner(&self, owner: &str) -> bool {
        self.recovery_owners.contains(owner)
    }

    /// 当前是否正常持有有效会话锁（正常锁定即 true，不代表异常）。
    pub fn has_active_lock(&self) -> bool {
        self.held && !self.owners.is_empty()
    }

    /// 指定 owner 当前是否仍正常持有物理输入锁。
    pub fn has_active_lock_for_owner(&self, owner: &str) -> bool {
        self.held && self.owners.contains(owner)
    }

    /// 宿主/会话退出时是否需要清理（正常持有或异常恢复责任任一存在）。
    pub fn needs_cleanup_on_exit(&self) -> bool {
        self.held || !self.owners.is_empty() || !self.recovery_owners.is_empty()
    }
}

/// 注入式 OS 原语接口：生产为 Win32 `BlockInput`，测试为记录线程 ID 的可控桩。
pub trait PhysicalInputOs: Send + Sync + 'static {
    /// 在当前执行线程上调用 OS 锁定/解锁并返回实际结果。
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError>;
}

/// 生产环境 Win32 `BlockInput` 原语。
#[derive(Default)]
pub struct SystemBlockInputOs;

impl PhysicalInputOs for SystemBlockInputOs {
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_power_win32::call_block_input_on_current_thread(locked)
        }
        #[cfg(not(windows))]
        {
            let _ = locked;
            Err(InfraError::Unsupported {
                feature: "lock_remote_input",
                reason: "当前非 Windows 平台不支持 Win32 BlockInput 物理键鼠锁定".to_owned(),
            })
        }
    }
}

/// 专用线程命令集合。
enum InputLockCommand {
    Lock {
        owner: String,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    UnlockOwner {
        owner: String,
        ticket: Option<nndesk_session_core::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    UnlockAll {
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    RetryRelease {
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

/// 进程唯一物理输入锁服务（可注入测试 OS 桩独立实例化）。
pub struct PhysicalInputLockService {
    tx: mpsc::Sender<InputLockCommand>,
    published: Arc<Mutex<PhysicalInputLockLedger>>,
    join: Mutex<Option<JoinHandle<()>>>,
    thread_id: thread::ThreadId,
}

impl PhysicalInputLockService {
    /// 以给定 OS 原语启动专用线程；线程名称固定便于诊断与测试断言。
    pub fn with_os<O: PhysicalInputOs>(os: O) -> Arc<Self> {
        Self::with_os_and_executor(os, None)
    }

    /// 以给定 OS 原语与可选注入输入线程执行器启动服务；注入后所有 OS 调用都在该输入线程执行。
    pub fn with_os_and_executor<O: PhysicalInputOs>(
        os: O,
        executor: Option<Arc<dyn PlatformInputLockExecutor>>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<InputLockCommand>();
        let ledger = Arc::new(Mutex::new(PhysicalInputLockLedger::default()));
        let published = Arc::new(Mutex::new(PhysicalInputLockLedger::default()));
        let (ready_tx, ready_rx) = mpsc::channel::<thread::ThreadId>();
        let context = WorkerContext {
            os: Arc::new(os),
            executor,
            ledger,
            published: Arc::clone(&published),
        };
        let spawn_result = thread::Builder::new()
            .name("nndesk-physical-input-lock".to_owned())
            .spawn(move || {
                let tid = thread::current().id();
                let _ = ready_tx.send(tid);
                run_lock_worker(rx, context);
            });
        let (join, thread_id) = match spawn_result {
            Ok(handle) => {
                let tid = ready_rx.recv().unwrap_or_else(|_| {
                    tracing::error!("物理输入锁专用线程未能回报 ThreadId，退化为当前线程标识");
                    thread::current().id()
                });
                (Some(handle), tid)
            }
            Err(err) => {
                tracing::error!(%err, "启动物理输入锁专用线程失败，退化为无后台工作线程状态");
                (None, thread::current().id())
            }
        };
        Arc::new(Self {
            tx,
            published,
            join: Mutex::new(join),
            thread_id,
        })
    }

    /// 返回服务专用线程标识（注入输入线程时用于对比 OS 实际执行线程）。
    pub fn worker_thread_id(&self) -> thread::ThreadId {
        self.thread_id
    }

    /// 直接读取已发布账本快照，绝不同步等待输入锁线程响应。
    pub fn ledger(&self) -> PhysicalInputLockLedger {
        self.published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 读取发布快照的兼容入口（无需同步线程；命令返回前已发布）。
    pub fn snapshot_synchronized(&self) -> PhysicalInputLockLedger {
        self.ledger()
    }

    /// 以指定会话标识申请锁定物理键鼠；重复申请按会话幂等合并。
    pub fn lock(&self, owner: &str) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::Lock {
            owner: owner.to_owned(),
            ticket: None,
            reply,
        })
    }

    /// 带显式安全命令票据申请物理键鼠锁定，票据随命令队列传递并在 OS 调用前复核。
    pub fn lock_with_ticket(
        &self,
        owner: &str,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::Lock {
            owner: owner.to_owned(),
            ticket: Some(ticket.clone()),
            reply,
        })
    }

    /// 释放指定会话的锁定责任；仅当无其他有效会话持有且确认 OS 解除后才清账本。
    pub fn unlock_owner(&self, owner: &str) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockOwner {
            owner: owner.to_owned(),
            ticket: None,
            reply,
        })
    }

    /// 带显式安全命令票据释放指定会话锁定，票据随命令队列传递并在 OS 调用前复核。
    pub fn unlock_owner_with_ticket(
        &self,
        owner: &str,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockOwner {
            owner: owner.to_owned(),
            ticket: Some(ticket.clone()),
            reply,
        })
    }

    /// 无条件请求解除全部物理输入锁（紧急退出、进程兜底恢复使用）。
    pub fn unlock_all(&self) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockAll { reply })
    }

    /// 显式重试此前解除失败的恢复责任。
    pub fn retry_release(&self) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::RetryRelease { reply })
    }

    /// 将命令投递到专用线程并等待结果，确保所有账本变更串行。
    fn send_checked(
        &self,
        build: impl FnOnce(mpsc::Sender<Result<(), InfraError>>) -> InputLockCommand,
    ) -> Result<(), InfraError> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .send(build(reply))
            .map_err(|_| InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "物理输入锁专用线程已退出".to_owned(),
            })?;
        rx.recv().map_err(|_| InfraError::SystemControl {
            action: "lock_remote_input",
            reason: "物理输入锁专用线程未返回结果".to_owned(),
        })?
    }
}

impl Drop for PhysicalInputLockService {
    fn drop(&mut self) {
        let _ = self.tx.send(InputLockCommand::Shutdown);
        if let Ok(mut guard) = self.join.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

static GLOBAL_INPUT_LOCK: OnceLock<Arc<PhysicalInputLockService>> = OnceLock::new();
static GLOBAL_INPUT_EXECUTOR: OnceLock<Mutex<Option<Arc<dyn PlatformInputLockExecutor>>>> =
    OnceLock::new();

/// 组合根在首次使用物理输入锁前注入 `WinSendInputWorker` 等专用输入线程执行器。
/// 重复注入同一执行器幂等成功；服务已初始化或已安装不同执行器时显式冲突报错。
pub fn install_global_physical_input_executor(
    executor: Arc<dyn PlatformInputLockExecutor>,
) -> Result<(), InfraError> {
    let slot = GLOBAL_INPUT_EXECUTOR.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.as_ref() {
        // 同一组合根/共享执行器在多次运行时启动间重复注入必须幂等，即使全局服务已由
        // 首次使用初始化也不能误报冲突；只有尝试替换为不同执行器才拒绝。
        if Arc::ptr_eq(existing, &executor) {
            return Ok(());
        }
        return Err(InfraError::Conflict {
            reason: "已安装不同的物理输入锁执行器，拒绝覆盖既有线程契约".to_owned(),
        });
    }
    if GLOBAL_INPUT_LOCK.get().is_some() {
        return Err(InfraError::Conflict {
            reason: "物理输入锁全局服务已初始化，无法再替换线程执行器".to_owned(),
        });
    }
    *guard = Some(executor);
    Ok(())
}

/// 获取进程唯一物理输入锁服务。
pub fn global_physical_input_lock() -> &'static Arc<PhysicalInputLockService> {
    GLOBAL_INPUT_LOCK.get_or_init(|| {
        let executor = GLOBAL_INPUT_EXECUTOR
            .get()
            .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone());
        PhysicalInputLockService::with_os_and_executor(SystemBlockInputOs, executor)
    })
}

/// 生产入口：按默认宿主会话标识切换物理键鼠锁定。
#[cfg(windows)]
pub(crate) fn set_locked(locked: bool) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock("host")
    } else {
        global_physical_input_lock().unlock_owner("host")
    }
}

/// 生产入口：按指定会话标识申请/释放物理键鼠锁定。
#[cfg(windows)]
pub(crate) fn set_locked_for_owner(locked: bool, owner: &str) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock(owner)
    } else {
        global_physical_input_lock().unlock_owner(owner)
    }
}

/// 带显式代次票据的生产入口：票据贯穿专用线程命令队列并在 OS 副作用前复核。
#[cfg(windows)]
pub(crate) fn set_locked_for_owner_with_ticket(
    locked: bool,
    owner: &str,
    ticket: &nndesk_session_core::SecurityCommandTicket,
) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock_with_ticket(owner, ticket)
    } else {
        global_physical_input_lock().unlock_owner_with_ticket(owner, ticket)
    }
}

/// 紧急退出入口：强制解除全部物理输入锁责任。
#[cfg(windows)]
pub(crate) fn force_unlock_all() -> Result<(), InfraError> {
    global_physical_input_lock().unlock_all()
}

/// 读取全局输入锁已发布账本快照（供异步 ACK/恢复判断直接读取，绝不阻塞等待输入线程）。
pub fn global_physical_input_lock_ledger() -> PhysicalInputLockLedger {
    global_physical_input_lock().ledger()
}

/// 兜底重试全局输入锁解除；仍有有效持有者或失败时保留恢复责任并返回错误。
pub fn retry_global_physical_input_unlock() -> Result<(), InfraError> {
    global_physical_input_lock().retry_release()
}
