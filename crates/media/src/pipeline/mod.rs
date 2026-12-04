//! 高优先级独立 OS 媒体线程运行器模块：桥接同步采集/编解码与异步传输/渲染层，
//! 零阻塞投递并严格遵循 `ShutdownDeadline` 优雅退出与资源回收。
//!
//! @author kongweiguang

pub mod host_runner;
pub mod still_keepalive;
pub mod viewer_runner;
#[cfg(windows)]
pub mod win_vram_host;

use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};

use nndesk_application::{AppError, ShutdownDeadline};

pub use host_runner::{HostMediaConfig, HostMediaRunner, HostMediaStats, HostPipelineCommand};
pub use still_keepalive::{
    DEFAULT_STILL_KEEPALIVE_INTERVAL, STILL_FRAME_REFINEMENT_COUNT,
    STILL_FRAME_REFINEMENT_INTERVAL, STILL_REFINEMENT_CONVERGED_BYTES, StillPacingTracker,
    UnchangedEncodeAction,
};
pub use viewer_runner::{
    DECODER_REBUILD_ERROR_THRESHOLD, DecoderRebuilder, ViewerIdrNeededCallback, ViewerMediaRunner,
    ViewerMediaStats,
};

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
