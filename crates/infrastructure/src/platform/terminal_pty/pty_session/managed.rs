//! 命名持久化 PTY 会话实体定义、安全启动与防御性析构。
//!
//! 拆分自 `pty_session.rs`，将单会话 OS 句柄所有权与线程回收集中管理，确保
//! 异常退出或覆盖路径仍遵守「置退出位 -> 关输入流 -> 杀进程并释放 PTY -> join 线程」顺序。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use nndesk_application::AppError;
use nndesk_domain::TerminalSessionInfo;
use portable_pty::{ChildKiller, MasterPty, PtySize, native_pty_system};

use crate::platform::{
    pty_buffer::{ResolvedShellSpec, build_pty_command},
    pty_reader::{
        SharedPtyWriter, SharedSessionOutput, run_pty_reader_loop, spawn_child_exit_watcher,
    },
};

/// 单个受管的命名持久化 PTY 会话及其后台线程句柄。
pub(super) struct ManagedPtySession {
    pub(super) info: TerminalSessionInfo,
    pub(super) master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    pub(super) stdin_writer: SharedPtyWriter,
    pub(super) killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    pub(super) shared_output: Arc<SharedSessionOutput>,
    pub(super) closing: Arc<AtomicBool>,
    pub(super) cancel_pair: Arc<(Mutex<bool>, Condvar)>,
    pub(super) resize_epoch: Arc<AtomicU64>,
    pub(super) wait_join: Option<JoinHandle<()>>,
    pub(super) reader_join: Option<JoinHandle<()>>,
    pub(super) redraw_joins: Vec<JoinHandle<()>>,
}

impl Drop for ManagedPtySession {
    /// 防御性兜底：即使在未走 `teardown_session_entry` 的异常/覆盖路径上，也确保子进程被终止、
    /// `MasterPty` 管道关闭且线程句柄不发生悬空泄漏。
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        self.shared_output.notify.notify_all();
        let (lock, cvar) = &*self.cancel_pair;
        let mut cancelled = lock.lock().unwrap_or_else(|p| p.into_inner());
        *cancelled = true;
        cvar.notify_all();
        drop(cancelled);
        drop(
            self.stdin_writer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(),
        );
        if let Some(mut killer) = self.killer.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = killer.kill();
        }
        drop(self.master.lock().unwrap_or_else(|p| p.into_inner()).take());
        for handle in self.redraw_joins.drain(..) {
            let _ = handle.join();
        }
        if let Some(wait_h) = self.wait_join.take() {
            let _ = wait_h.join();
        }
        if let Some(reader) = self.reader_join.take() {
            let _ = reader.join();
        }
    }
}

/// 打开伪终端、拉起 Shell 子进程、建立输出读取与退出监听线程，并等待 ConPTY 就绪。
///
/// 约束：在调用方持有 `sessions` 互斥锁之外执行，避免慢速进程创建阻塞其它会话操作。
pub(super) fn spawn_managed_pty_session(
    info: TerminalSessionInfo,
    resolved_shell: &ResolvedShellSpec,
    rows: u16,
    cols: u16,
    replay_capacity_bytes: usize,
) -> Result<ManagedPtySession, AppError> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| AppError::Internal(format!("创建伪终端 PTY 失败：{err}")))?;

    let cmd = build_pty_command(resolved_shell);

    let child = pair.slave.spawn_command(cmd).map_err(|err| {
        AppError::Internal(format!(
            "启动终端 Shell `{}` 失败：{err}",
            resolved_shell.program
        ))
    })?;
    drop(pair.slave);
    let killer = child.clone_killer();

    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| AppError::Internal(format!("克隆 PTY 输出流失败：{err}")))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|err| AppError::Internal(format!("获取 PTY 输入流失败：{err}")))?;

    let master_arc = Arc::new(Mutex::new(Some(pair.master)));
    let stdin_writer: SharedPtyWriter = Arc::new(Mutex::new(Some(writer)));
    let shared_output = SharedSessionOutput::new(replay_capacity_bytes);
    let closing = Arc::new(AtomicBool::new(false));
    let cancel_pair = Arc::new((Mutex::new(false), Condvar::new()));

    let wait_join = spawn_child_exit_watcher(
        &info.session_id,
        child,
        Arc::clone(&master_arc),
        Arc::clone(&stdin_writer),
        Arc::clone(&shared_output),
        Arc::clone(&cancel_pair),
        Arc::clone(&closing),
    );

    let reader_output = Arc::clone(&shared_output);
    let reader_writer = Arc::clone(&stdin_writer);
    let reader_closing = Arc::clone(&closing);
    let sid_for_reader = info.session_id.clone();

    let reader_join = thread::Builder::new()
        .name(format!("nndesk-pty-read-{}", info.session_id))
        .spawn(move || {
            run_pty_reader_loop(
                sid_for_reader,
                reader,
                reader_writer,
                reader_output,
                reader_closing,
            );
        })
        .map_err(|err| AppError::Internal(format!("启动 PTY 读取线程失败：{err}")))?;

    shared_output.wait_conhost_ready(Duration::from_millis(500));

    Ok(ManagedPtySession {
        info,
        master: master_arc,
        stdin_writer,
        killer: Mutex::new(Some(killer)),
        shared_output,
        closing,
        cancel_pair,
        resize_epoch: Arc::new(AtomicU64::new(0)),
        wait_join,
        reader_join: Some(reader_join),
        redraw_joins: Vec::new(),
    })
}
