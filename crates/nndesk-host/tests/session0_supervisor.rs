//! Session 0 交互式 Worker 监管器集成测试：使用可注入 Mock 后端验证控制台会话切换、
//! UAC/锁屏安全桌面跃迁、Worker 崩溃看门狗、指数退避恢复与停机 `restore_all` 保障。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_host::{Session0Supervisor, SupervisorConfig};
use nndesk_infrastructure::{
    DesktopKind, InfraError, ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend,
    WINDOWS_DEFAULT_DESKTOP, WINDOWS_WINLOGON_DESKTOP,
};
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟虚拟显示器端口，精确计数 `restore_all()` 调用。
#[derive(Default)]
struct CountingVirtualDisplay {
    restore_all_calls: AtomicUsize,
}

impl VirtualDisplayPort for CountingVirtualDisplay {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            slot: 0,
            mode: nndesk_domain::VirtualDisplayMode::Extend,
            token: "mock".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restore_all_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 受控模拟 Worker 句柄，允许测试随时模拟进程崩溃或断言被干净终止。
struct MockWorkerHandle {
    pid: u32,
    session_id: u32,
    desktop: String,
    alive: Arc<AtomicBool>,
    terminated: Arc<AtomicBool>,
}

impl ManagedWorkerProcess for MockWorkerHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn session_id(&self) -> u32 {
        self.session_id
    }

    fn desktop(&self) -> &str {
        &self.desktop
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn terminate(&mut self, _deadline: Duration) -> Result<(), InfraError> {
        self.alive.store(false, Ordering::SeqCst);
        self.terminated.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// 单次派生记录，用于测试断言会话 ID、目标桌面与生命周期状态。
#[derive(Clone)]
struct SpawnRecord {
    session_id: u32,
    desktop: String,
    alive: Arc<AtomicBool>,
    terminated: Arc<AtomicBool>,
}

/// 确定性 Session 0 监管后端桩，支持动态切换会话、锁屏/UAC 桌面与注入派生故障。
struct MockSessionBackend {
    snapshot: Mutex<SessionSnapshot>,
    fail_next_spawns: AtomicUsize,
    next_pid: AtomicU32,
    spawns: Mutex<Vec<SpawnRecord>>,
}

impl MockSessionBackend {
    fn new(initial: SessionSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(initial),
            fail_next_spawns: AtomicUsize::new(0),
            next_pid: AtomicU32::new(1000),
            spawns: Mutex::new(Vec::new()),
        }
    }

    fn set_snapshot(&self, next: SessionSnapshot) {
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = next;
        }
    }

    fn spawns(&self) -> Vec<SpawnRecord> {
        self.spawns
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl SessionSupervisorBackend for MockSessionBackend {
    fn query_session(&self) -> SessionSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or(SessionSnapshot {
                active_console_session_id: None,
                desktop: DesktopKind::Disconnected,
                session_locked: false,
            })
    }

    fn spawn_worker(
        &self,
        session_id: u32,
        desktop: &str,
    ) -> Result<Box<dyn ManagedWorkerProcess>, InfraError> {
        let remaining_failures = self.fail_next_spawns.load(Ordering::SeqCst);
        if remaining_failures > 0 {
            self.fail_next_spawns.fetch_sub(1, Ordering::SeqCst);
            return Err(InfraError::invalid_input("mock_spawn", "模拟瞬时派生失败"));
        }
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let alive = Arc::new(AtomicBool::new(true));
        let terminated = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.spawns.lock() {
            guard.push(SpawnRecord {
                session_id,
                desktop: desktop.to_owned(),
                alive: Arc::clone(&alive),
                terminated: Arc::clone(&terminated),
            });
        }
        Ok(Box::new(MockWorkerHandle {
            pid,
            session_id,
            desktop: desktop.to_owned(),
            alive,
            terminated,
        }))
    }
}

/// 快速测试监管配置，缩短轮询和退避周期让状态机测试毫秒级完成。
fn fast_supervisor_config() -> SupervisorConfig {
    SupervisorConfig {
        poll_interval: Duration::from_millis(15),
        worker_stop_timeout: Duration::from_millis(200),
        initial_restart_backoff: Duration::from_millis(15),
        max_restart_backoff: Duration::from_millis(60),
        shutdown_budget: Duration::from_secs(2),
    }
}

/// 等待条件在给定截止时间内成立，避免固定 `sleep` 导致测试偶发抖动。
async fn wait_until<F>(timeout: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    predicate()
}

/// 验证控制台会话切换、UAC/锁屏跃迁、Worker 崩溃看门狗重建以及停机强制 `restore_all`。
#[tokio::test]
async fn supervisor_handles_session_switch_uac_crash_and_shutdown_restore() -> TestResult {
    let backend = Arc::new(MockSessionBackend::new(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    }));
    let vdisp = Arc::new(CountingVirtualDisplay::default());
    let supervisor = Arc::new(Session0Supervisor::new(
        Arc::clone(&backend) as Arc<dyn SessionSupervisorBackend>,
        Arc::clone(&vdisp) as Arc<dyn VirtualDisplayPort>,
        fast_supervisor_config(),
    ));
    let wake = supervisor.wake_handle();
    let cancel = CancellationToken::new();

    let sup_task = {
        let sup = Arc::clone(&supervisor);
        let tok = cancel.clone();
        tokio::spawn(async move { sup.run(tok).await })
    };

    // 1. 首次启动在会话 1 与 `winsta0\default` 派生 Worker。
    assert!(wait_until(Duration::from_secs(1), || backend.spawns().len() == 1).await);
    let first = &backend.spawns()[0];
    assert_eq!(first.session_id, 1);
    assert_eq!(first.desktop, WINDOWS_DEFAULT_DESKTOP);

    // 2. 模拟切入 UAC/锁屏安全桌面，记录跃迁并主动终止旧 Worker、在会话 1 的 `winsta0\winlogon` 重建新 Worker。
    let first_terminated = Arc::clone(&backend.spawns()[0].terminated);
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::SecureWinlogon,
        session_locked: true,
    });
    wake.notify_one();
    assert!(
        wait_until(Duration::from_secs(1), || {
            supervisor.metrics().secure_desktop_transitions >= 1 && backend.spawns().len() == 2
        })
        .await
    );
    assert!(first_terminated.load(Ordering::SeqCst));
    assert_eq!(backend.spawns()[1].session_id, 1);
    assert_eq!(backend.spawns()[1].desktop, WINDOWS_WINLOGON_DESKTOP);

    // 3. 模拟安全桌面期间 Worker 意外崩溃：看门狗立即触发 `restore_all()` 并在 `winsta0\winlogon` 重建 Worker。
    let restores_before_crash = vdisp.restore_all_calls.load(Ordering::SeqCst);
    backend.spawns()[1].alive.store(false, Ordering::SeqCst);
    wake.notify_one();
    assert!(wait_until(Duration::from_secs(1), || backend.spawns().len() == 3).await);
    assert!(vdisp.restore_all_calls.load(Ordering::SeqCst) > restores_before_crash);
    assert_eq!(supervisor.metrics().crash_restarts, 1);
    assert_eq!(backend.spawns()[2].desktop, WINDOWS_WINLOGON_DESKTOP);

    // 4. 模拟同会话从安全桌面回到常规交互桌面：Worker 切回 `winsta0\default`。
    let winlogon_terminated = Arc::clone(&backend.spawns()[2].terminated);
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(1),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    });
    wake.notify_one();
    assert!(
        wait_until(Duration::from_secs(1), || {
            supervisor.metrics().secure_desktop_transitions >= 2 && backend.spawns().len() == 4
        })
        .await
    );
    assert!(winlogon_terminated.load(Ordering::SeqCst));
    assert_eq!(backend.spawns()[3].session_id, 1);
    assert_eq!(backend.spawns()[3].desktop, WINDOWS_DEFAULT_DESKTOP);

    // 5. 模拟控制台会话从 1 切换至 2：终止旧 Worker、触发 `restore_all()` 并在会话 2 重建。
    let old_terminated = Arc::clone(&backend.spawns()[3].terminated);
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: Some(2),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    });
    wake.notify_one();
    assert!(wait_until(Duration::from_secs(1), || backend.spawns().len() == 5).await);
    assert!(old_terminated.load(Ordering::SeqCst));
    assert_eq!(backend.spawns()[4].session_id, 2);
    assert_eq!(backend.spawns()[4].desktop, WINDOWS_DEFAULT_DESKTOP);
    assert_eq!(supervisor.metrics().session_switches, 1);

    // 6. 触发停机信号：活跃 Worker 被干净终止且无条件执行 `restore_all()`。
    let last_terminated = Arc::clone(&backend.spawns()[4].terminated);
    let restores_before_stop = vdisp.restore_all_calls.load(Ordering::SeqCst);
    cancel.cancel();
    sup_task.await??;
    assert!(last_terminated.load(Ordering::SeqCst));
    assert!(vdisp.restore_all_calls.load(Ordering::SeqCst) > restores_before_stop);
    Ok(())
}

/// 验证瞬时派生失败后按退避自动恢复，且控制台断开时停止旧 Worker 并恢复物理拓扑。
#[tokio::test]
async fn supervisor_recovers_from_spawn_failure_and_console_disconnect() -> TestResult {
    let backend = Arc::new(MockSessionBackend::new(SessionSnapshot {
        active_console_session_id: Some(3),
        desktop: DesktopKind::InteractiveDefault,
        session_locked: false,
    }));
    backend.fail_next_spawns.store(2, Ordering::SeqCst);

    let vdisp = Arc::new(CountingVirtualDisplay::default());
    let supervisor = Arc::new(Session0Supervisor::new(
        Arc::clone(&backend) as Arc<dyn SessionSupervisorBackend>,
        Arc::clone(&vdisp) as Arc<dyn VirtualDisplayPort>,
        fast_supervisor_config(),
    ));
    let wake = supervisor.wake_handle();
    let cancel = CancellationToken::new();

    let sup_task = {
        let sup = Arc::clone(&supervisor);
        let tok = cancel.clone();
        tokio::spawn(async move { sup.run(tok).await })
    };

    // 前两次失败后自动重试并最终成功派生。
    assert!(wait_until(Duration::from_secs(1), || backend.spawns().len() == 1).await);
    let worker_terminated = Arc::clone(&backend.spawns()[0].terminated);

    // 控制台会话断开时回收 Worker 并调用 `restore_all()`。
    backend.set_snapshot(SessionSnapshot {
        active_console_session_id: None,
        desktop: DesktopKind::Disconnected,
        session_locked: false,
    });
    wake.notify_one();
    assert!(
        wait_until(Duration::from_secs(1), || worker_terminated
            .load(Ordering::SeqCst))
        .await
    );
    assert!(vdisp.restore_all_calls.load(Ordering::SeqCst) >= 1);

    cancel.cancel();
    sup_task.await??;
    Ok(())
}
