//! 隔离硬件编解码探针子进程执行、Job Object 树杀与有界管道排空辅助模块（拆离自 `probe_isolated.rs`）。
//!
//! @author kongweiguang

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use super::{CODEC_PROBE_CHILD_ENV_VAR, parse_last_probe_stage};
use crate::codec::{hw_guard::describe_probe_exit_code, probe::CodecProbeReport};

pub(super) struct SubprocessProbeFailure {
    pub(super) exit_code: Option<i32>,
    pub(super) stage: String,
    pub(super) reason: String,
}

/// 探针子进程退出或被强杀后等待 stdout/stderr 管道排空的最长宽限。
const PROBE_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// 启动后台管道读取线程并通过通道回传结果，避免子进程后代继承写端导致父进程无限阻塞。
fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// 在统一截止时间前收取管道内容；超时或断连时安全返回空缓冲。
fn recv_pipe_until(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Vec<u8> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Vec::new();
    }
    rx.recv_timeout(remaining).unwrap_or_default()
}

#[cfg(windows)]
mod probe_child_job {
    use std::{mem::size_of, os::windows::io::AsRawHandle, process::Child};

    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
        },
        core::PCWSTR,
    };

    /// 将隔离探针子进程绑定到随句柄关闭自动终止全树的 Job Object。
    pub(super) struct ProbeChildJob {
        handle: Option<HANDLE>,
    }

    impl ProbeChildJob {
        /// 尝试创建 Job Object 并绑定子进程；任一步失败时安全降级为仅终止直接子进程。
        pub(super) fn attach(child: &Child) -> Self {
            // SAFETY: 传入空安全属性与空名称创建匿名 Job Object；返回句柄由本守卫独占。
            let Ok(raw) = (unsafe { CreateJobObjectW(None, PCWSTR::null()) }) else {
                return Self { handle: None };
            };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: 类型化结构体与确切大小由 windows crate 提供，同步调用期间有效。
            let configured = unsafe {
                SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            let assigned = configured.is_ok()
                && unsafe { AssignProcessToJobObject(raw, HANDLE(child.as_raw_handle())) }.is_ok();
            if !assigned {
                // SAFETY: 绑定未成功，关闭尚未接管的句柄防泄漏。
                unsafe {
                    let _ = CloseHandle(raw);
                }
                return Self { handle: None };
            }
            Self { handle: Some(raw) }
        }

        /// 在超时路径立即终止 Job Object 内的全部进程树。
        pub(super) fn terminate(&self) {
            if let Some(handle) = self.handle {
                // SAFETY: 句柄由本实例独占且仍未关闭。
                unsafe {
                    let _ = TerminateJobObject(handle, 1);
                }
            }
        }
    }

    impl Drop for ProbeChildJob {
        /// 关闭 Job Object 句柄并兜底清除残留后代进程。
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: `take` 确保句柄仅关闭一次。
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }
    }
}

#[cfg(windows)]
use probe_child_job::ProbeChildJob;

#[cfg(not(windows))]
struct ProbeChildJob;

#[cfg(not(windows))]
impl ProbeChildJob {
    fn attach(_child: &std::process::Child) -> Self {
        Self
    }
    fn terminate(&self) {}
}

/// 启动隔离探针子进程，并行排空 stdout/stderr 管道防死锁，超时后终止进程树并有界回收管道。
pub(super) fn run_probe_subprocess(
    exe: &Path,
    probe_args: &[&str],
    timeout: Duration,
) -> Result<CodecProbeReport, SubprocessProbeFailure> {
    let mut cmd = Command::new(exe);
    cmd.args(probe_args)
        .env(CODEC_PROBE_CHILD_ENV_VAR, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| SubprocessProbeFailure {
        exit_code: None,
        stage: "spawn_probe_child".to_owned(),
        reason: format!("启动硬件编解码探针子进程失败：{err}"),
    })?;
    let child_job = ProbeChildJob::attach(&child);
    let stdout_rx = spawn_pipe_reader(child.stdout.take());
    let stderr_rx = spawn_pipe_reader(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    child_job.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                child_job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    #[cfg(windows)]
    drop(child_job);
    let drain_deadline = Instant::now() + PROBE_PIPE_DRAIN_GRACE;
    let stdout_bytes = recv_pipe_until(&stdout_rx, drain_deadline);
    let stderr_bytes = recv_pipe_until(&stderr_rx, drain_deadline);
    let last_stage = parse_last_probe_stage(&String::from_utf8_lossy(&stderr_bytes));

    let Some(status) = status else {
        return Err(SubprocessProbeFailure {
            exit_code: None,
            stage: last_stage,
            reason: format!(
                "硬件编解码探测在 {}s 内未响应（疑似驱动初始化超时）",
                timeout.as_secs().max(1)
            ),
        });
    };

    if !status.success() {
        let code = {
            let raw = status.code();
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                raw.or_else(|| status.signal().map(|signal| -signal))
            }
            #[cfg(not(unix))]
            {
                raw
            }
        };
        let detail = code.map_or_else(|| "进程被信号异常终止".to_owned(), describe_probe_exit_code);
        return Err(SubprocessProbeFailure {
            exit_code: code,
            stage: last_stage,
            reason: format!("硬件编解码探测异常退出：{detail}"),
        });
    }

    serde_json::from_slice::<CodecProbeReport>(&stdout_bytes).map_err(|err| {
        SubprocessProbeFailure {
            exit_code: status.code(),
            stage: last_stage,
            reason: format!("解析硬件编解码探测结果失败：{err}"),
        }
    })
}
