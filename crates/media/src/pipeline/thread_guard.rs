//! 媒体线程高精度定时器 RAII 守卫、线程优先级提升与有界退出等待（拆离自 `pipeline/mod.rs`）。
//!
//! @author kongweiguang

use std::thread::JoinHandle;
#[cfg(not(windows))]
use std::time::{Duration, Instant};

use nndesk_session_core::{AppError, ShutdownDeadline};

/// Windows 高精度多媒体定时器 RAII 守卫（`timeBeginPeriod(1)` / `timeEndPeriod(1)`）：
/// - Windows 默认调度时钟粒度为 `15.625ms`，未开启 1ms 粒度时 `thread::sleep(2..=4ms)` 实际休眠 `15.6ms`，
///   直接拖慢采集步进与首帧响应；
/// - 仅在活跃媒体线程生命周期内持有，线程退出析构时严格配对 `timeEndPeriod(1)` 归还系统节电时钟。
pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

impl HighResTimerGuard {
    /// 请求 1ms 系统定时器分辨率（非 Windows 平台为空操作）。
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            const TIMERR_NOERROR: u32 = 0;
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: Win32 多媒体定时器标准 API，仅在返回 `TIMERR_NOERROR` 时标记以便 Drop 配对释放。
            let ok = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    /// 线程退出时配对归还 `timeEndPeriod(1)` 系统时钟分辨率。
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: 与 `timeBeginPeriod(1)` 严格成对释放，避免长期占用系统全局高精度时钟。
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// 将当前媒体专用 OS 线程提升至高于普通优先级，并在 Windows 上初始化该线程专属的 COM 多线程套间。
pub fn elevate_current_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let _ = crate::codec::win_mf_common::ensure_thread_com_initialized();
        // SAFETY: 仅调整当前线程调度优先级，无内存或句柄生命周期风险。
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// 在给定 `ShutdownDeadline` 预算内有界等待 OS 线程退出；若超时保留句柄供后续重试回收。
pub(crate) fn join_with_deadline(
    handle_slot: &mut Option<JoinHandle<()>>,
    deadline: ShutdownDeadline,
    thread_label: &str,
) -> Result<(), AppError> {
    let Some(handle) = handle_slot.as_ref() else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        let millis = deadline.remaining().as_millis().saturating_add(1);
        let timeout = millis.min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: JoinHandle 保持所有权，等待期间系统句柄有效。
        let result = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), timeout) };
        if result == WAIT_TIMEOUT {
            return Err(AppError::Timeout(format!(
                "媒体线程 {thread_label} 未能在关闭截止时间内退出"
            )));
        }
        if result != WAIT_OBJECT_0 {
            return Err(AppError::Internal(format!(
                "等待媒体线程 {thread_label} 退出失败：{result:?}"
            )));
        }
    }
    #[cfg(not(windows))]
    while !handle.is_finished() {
        if deadline.is_expired() {
            return Err(AppError::Timeout(format!(
                "媒体线程 {thread_label} 未能在关闭截止时间内退出"
            )));
        }
        let step = deadline.remaining().min(Duration::from_millis(5));
        let start = Instant::now();
        std::thread::sleep(step);
        if start.elapsed().is_zero() {
            std::thread::yield_now();
        }
    }
    if let Some(finished) = handle_slot.take() {
        finished
            .join()
            .map_err(|_| AppError::Internal(format!("媒体线程 {thread_label} 异常 panic 退出")))?;
    }
    Ok(())
}
