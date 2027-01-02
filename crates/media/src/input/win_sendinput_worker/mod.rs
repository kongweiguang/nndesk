//! Windows `SendInput` 专用零窗口输入线程、200ms 主动桌面跟随节流器与底层 Win32 输入结构组装模块。
//!
//! 设计原因与约束：
//! - **根治 `SetThreadDesktop` `ERROR_BUSY (170)`**：Win32 规定只要当前 OS 线程创建过任何窗口或挂接过钩子
//!   （包含 Tokio 工作线程上偶发由 COM/OLE/WASAPI/剪贴板创建的隐藏消息窗），`SetThreadDesktop` 必然失败；
//!   因此所有 `SendInput` 必须统一路由至绝不创建 `HWND`、绝不初始化 COM/GUI 的纯净专用线程 `nndesk-win-input`。
//! - **主动桌面跟随 + 失败即刻重同步**：专用线程以 200ms 节流周期主动调用
//!   `OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, 0, GENERIC_ALL)` + `SetThreadDesktop`（用完立即 `CloseDesktop`），
//!   且一旦 `SendInput` 返回 `0` 立即无视节流强制重同步一次输入桌面并重试一次。
//! - **防钩子自环回**：所有构造出的键盘与鼠标 `INPUT` 均统一写入 `dwExtraInfo = NNDESK_INJECTED_EXTRA_INFO`。
//!
//! @author kongweiguang

mod encoding;

use std::{
    mem::size_of,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

use nndesk_application::{AppError, ports::system::PlatformInputLockExecutor};
use nndesk_protocol::AppWindowPauseReason as Pause;
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};

pub use self::encoding::{
    DesktopSyncThrottle, INPUT_DESKTOP_SYNC_INTERVAL, build_keyboard_input, build_mouse_input,
    run_input_batch_with_desktop_follow, run_input_slice_with_desktop_follow,
    scancode_to_virtual_key,
};
pub(crate) use self::encoding::{
    UIPI_PERMISSION_DENIED_MSG, build_unicode_input_batch, encode_mouse_button_flags,
    map_normalized_to_screen_pixel, query_virtual_desktop_bounds,
};
pub(crate) use crate::input::win_desktop_attach::sync_current_thread_to_input_desktop_with_name;
pub use crate::input::win_desktop_attach::{
    DF_ALLOWOTHERACCOUNTHOOK_FLAG, FALLBACK_INPUT_DESKTOP_ACCESS, GENERIC_ALL_DESKTOP_ACCESS,
    sync_current_thread_to_input_desktop,
};
use crate::input::{
    win_desktop_attach::{DesktopSyncReport, ThreadDesktopAttachment},
    win_window_input::{InputBlockReason, WindowInputOutcome},
};

/// 专用零窗口输入注入 OS 线程标准名称。
pub const WIN_INPUT_WORKER_THREAD_NAME: &str = "nndesk-win-input";
/// 专用输入线程同步有界通道容量，提供确定性背压并杜绝无界内存增长。
const WORKER_CHANNEL_CAPACITY: usize = 64;

/// 专用输入线程运行时身份快照（供外置回归测试无副作用核验零窗口线程隔离与桌面附着能力）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerThreadProbe {
    pub thread_id: ThreadId,
    pub thread_name: Option<String>,
    pub desktop_sync_attempted_ok: bool,
}

enum WorkerCommand {
    Guarded {
        inputs: Vec<INPUT>,
        guard: Box<dyn FnOnce() -> Result<(), WindowInputOutcome> + Send>,
        reply_tx: SyncSender<Result<(), WindowInputOutcome>>,
    },
    Dispatch {
        inputs: Vec<INPUT>,
        reply_tx: SyncSender<Result<(), AppError>>,
    },
    Probe {
        reply_tx: SyncSender<WorkerThreadProbe>,
    },
    Execute {
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
        reply_tx: SyncSender<Result<(), AppError>>,
    },
}

struct RunningWorker {
    tx: Option<SyncSender<WorkerCommand>>,
    join_handle: Option<JoinHandle<()>>,
}

/// Windows `SendInput` 专用零窗口工作线程管理器：
/// 按需懒启动纯净 OS 线程 `nndesk-win-input`，通过同步有界通道串行执行 `SendInput` 并在 `Drop` 时优雅回收线程。
#[derive(Default)]
pub struct WinSendInputWorker {
    state: Mutex<Option<RunningWorker>>,
}

/// 进程级共享 WinSendInputWorker 单例：组合根物理输入锁执行器、桌面/单应用 SendInput 注入器
/// 统一绑定同一零窗口 OS 线程，确保 BlockInput 与 SendInput 的线程亲和契约闭合。
pub fn shared_win_sendinput_worker() -> Arc<WinSendInputWorker> {
    static SHARED: OnceLock<Arc<WinSendInputWorker>> = OnceLock::new();
    Arc::clone(SHARED.get_or_init(|| Arc::new(WinSendInputWorker::new())))
}

impl WinSendInputWorker {
    /// 窗口会话必须在最终注入线程复核权限，禁止跟随到安全桌面重试。
    pub(super) fn guarded(
        &self,
        inputs: Vec<INPUT>,
        guard: impl FnOnce() -> Result<(), WindowInputOutcome> + Send + 'static,
    ) -> Result<(), WindowInputOutcome> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sender = self
            .ensure_worker_sender()
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?;
        sender
            .send(WorkerCommand::Guarded {
                inputs,
                guard: Box::new(guard),
                reply_tx,
            })
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?;
        reply_rx
            .recv()
            .map_err(|_| WindowInputOutcome::HardPause(Pause::CaptureError))?
    }
    /// 创建尚未派生后台 OS 线程的轻量管理器（纯拓扑查询场景零线程开销）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 查询后台专用 OS 线程当前是否已懒启动。
    pub fn is_spawned(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.is_some()
    }

    /// 将一批 `INPUT` 事件通过同步有界通道投递至 `nndesk-win-input` 专用线程执行并等待结果；空批次零开销直通。
    pub fn dispatch_inputs(&self, inputs: Vec<INPUT>) -> Result<(), AppError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Dispatch { inputs, reply_tx })
            .map_err(|_| AppError::Media("Windows 专用输入注入线程通道已关闭".to_owned()))?;
        reply_rx
            .recv()
            .map_err(|_| AppError::Media("Windows 专用输入注入线程未返回执行结果".to_owned()))?
    }

    /// 将任意同步任务投递到同一零窗口输入线程执行并等待结果（供物理 `BlockInput` 与 `SendInput` 同线程契约使用）。
    pub fn execute_on_worker(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError> {
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Execute { task, reply_tx })
            .map_err(|_| AppError::Media("Windows 专用输入注入线程通道已关闭".to_owned()))?;
        reply_rx
            .recv()
            .map_err(|_| AppError::Media("Windows 专用输入注入线程未返回执行结果".to_owned()))?
    }

    /// 探测专用输入线程的真实 `ThreadId`、线程名称及一次桌面附着结果（不注入任何键鼠事件）。
    pub fn probe_worker_thread(&self) -> Result<WorkerThreadProbe, AppError> {
        let tx = self.ensure_worker_sender()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Probe { reply_tx })
            .map_err(|_| AppError::Media("Windows 专用输入注入线程通道已关闭".to_owned()))?;
        reply_rx
            .recv()
            .map_err(|_| AppError::Media("Windows 专用输入注入线程未返回探测结果".to_owned()))
    }

    /// 确保后台纯净线程已启动并返回有界请求通道发送端克隆（锁仅覆盖状态检查与句柄克隆，不跨阻塞调用持锁）。
    fn ensure_worker_sender(&self) -> Result<SyncSender<WorkerCommand>, AppError> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.as_ref().and_then(|w| w.tx.as_ref()) {
            return Ok(existing.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<WorkerCommand>(WORKER_CHANNEL_CAPACITY);
        let join_handle = thread::Builder::new()
            .name(WIN_INPUT_WORKER_THREAD_NAME.to_owned())
            .spawn(move || win_input_worker_loop(rx))
            .map_err(|err| {
                AppError::Media(format!("启动 Windows 专用零窗口输入线程失败：{err}"))
            })?;
        let cloned = tx.clone();
        *guard = Some(RunningWorker {
            tx: Some(tx),
            join_handle: Some(join_handle),
        });
        Ok(cloned)
    }
}

impl Drop for WinSendInputWorker {
    fn drop(&mut self) {
        let slot = match self.state.get_mut() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(mut running) = slot.take() {
            drop(running.tx.take());
            if let Some(handle) = running.join_handle.take() {
                let _ = handle.join();
            }
        }
    }
}

/// 专用线程 `SendInput` 拒绝告警的最小节流间隔（2s），避免高频鼠标触发日志风暴。
const SENDINPUT_WARN_INTERVAL: Duration = Duration::from_secs(2);

/// 仅桌面控制允许跟随桌面，窗口批次拒绝跨桌面或部分重放。
///
/// 诊断设计：`SendInput` 返回 `0` 时立即捕获 `GetLastError()`，防止后续 `sync_desktop` 覆盖线程错误码，
/// 并结合最近一次桌面同步报告与自身令牌权限做 2s 节流 `warn!` 输出。
fn win_input_worker_loop(rx: Receiver<WorkerCommand>) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
    }

    let mut throttle = DesktopSyncThrottle::default();
    let mut desktop_attachment = ThreadDesktopAttachment::capture_current();
    let mut last_sync_report: Option<DesktopSyncReport> = None;
    let mut last_sendinput_warn_at: Option<Instant> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCommand::Guarded {
                inputs,
                guard,
                reply_tx,
            } => {
                let result = match guard() {
                    Err(outcome) => Err(outcome),
                    Ok(())
                        if inputs.is_empty()
                            || unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) }
                                as usize
                                == inputs.len() =>
                    {
                        Ok(())
                    }
                    Ok(()) => Err(WindowInputOutcome::InputBlocked(
                        InputBlockReason::IntegrityDenied,
                    )),
                };
                let _ = reply_tx.send(result);
            }
            WorkerCommand::Dispatch { inputs, reply_tx } => {
                let now = Instant::now();
                let input_count = inputs.len();
                let mut last_send_input_err: Option<u32> = None;
                let res = run_input_slice_with_desktop_follow(
                    &mut throttle,
                    now,
                    input_count,
                    || {
                        let report =
                            desktop_attachment.sync_with_report(DF_ALLOWOTHERACCOUNTHOOK_FLAG);
                        let ok = report.attached_ok;
                        last_sync_report = Some(report);
                        ok
                    },
                    |offset| {
                        // SAFETY: `offset < inputs.len()` 由循环不变量保证，`&inputs[offset..]` 非空且 `cbSize` 严格匹配。
                        let sent =
                            unsafe { SendInput(&inputs[offset..], size_of::<INPUT>() as i32) };
                        if sent == 0 {
                            // 立即采样线程最后错误码，避免重试路径中的桌面切换调用覆写。
                            last_send_input_err = Some(unsafe { GetLastError() });
                        }
                        sent
                    },
                );
                if matches!(res, Err(AppError::PermissionDenied(_)))
                    && last_sendinput_warn_at.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= SENDINPUT_WARN_INTERVAL
                    })
                {
                    last_sendinput_warn_at = Some(now);
                    let self_priv =
                        crate::input::win_sendinput::current_process_privilege().map(|(_, p)| p);
                    tracing::warn!(
                        send_input_err = ?last_send_input_err,
                        input_count,
                        current_desktop = ?last_sync_report.as_ref().and_then(|r| r.current_desktop.as_deref()),
                        target_desktop = ?last_sync_report.as_ref().and_then(|r| r.target_desktop.as_deref()),
                        open_error = ?last_sync_report.as_ref().and_then(|r| r.open_error),
                        attach_error = ?last_sync_report.as_ref().and_then(|r| r.attach_error),
                        self_integrity_rid = ?self_priv.map(|p| p.integrity_rid),
                        self_ui_access = ?self_priv.map(|p| p.ui_access),
                        "SendInput 返回 0（输入被拒绝或受 UIPI/桌面附着阻断）"
                    );
                }
                let _ = reply_tx.send(res);
            }
            WorkerCommand::Probe { reply_tx } => {
                let cur = thread::current();
                let report = desktop_attachment.sync_with_report(DF_ALLOWOTHERACCOUNTHOOK_FLAG);
                let sync_ok = report.attached_ok;
                last_sync_report = Some(report);
                throttle.mark_synced_result(Instant::now(), sync_ok);
                let _ = reply_tx.send(WorkerThreadProbe {
                    thread_id: cur.id(),
                    thread_name: cur.name().map(str::to_owned),
                    desktop_sync_attempted_ok: sync_ok,
                });
            }
            WorkerCommand::Execute { task, reply_tx } => {
                let _ = reply_tx.send(task());
            }
        }
    }
}

impl PlatformInputLockExecutor for WinSendInputWorker {
    /// 将物理输入锁调用直接执行在本专用 OS 线程，保证与 `SendInput` 线程亲和一致。
    fn execute_on_input_thread(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError> {
        self.execute_on_worker(task)
    }
}
