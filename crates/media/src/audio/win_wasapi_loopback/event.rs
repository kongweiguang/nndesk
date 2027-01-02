//! 线程安全的 Win32 手动重置事件 RAII 封装（`Arc<Win32Event>` 根治 B01 句柄 UAF）。
//!
//! 设计原因：工作线程与控制句柄共同持有 `Arc<Win32Event>`，确保 `CloseHandle` 严格仅在
//! 最后一个引用释放后执行恰好一次，彻底消除 `init_rx.recv_timeout` 或 `Drop` 竞态下
//! 对已关闭/内核复用句柄调用 `SetEvent` 的高危隐患。
//!
//! @author kongweiguang

use std::ptr;

#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_session_core::AppError;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
    },
    core::PCWSTR,
};

/// 单线程独占 Win32 `HANDLE` 自动关闭守卫（不跨线程别名）。
pub(super) struct OwnedHandle(pub(super) HANDLE);

impl Drop for OwnedHandle {
    /// 析构时关闭独占 Win32 内核句柄。
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `OwnedHandle` 独占所有权且仅在析构时关闭一次。
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE(ptr::null_mut());
        }
    }
}

/// 线程安全、引用计数托管的 Win32 事件句柄。
pub(crate) struct Win32Event {
    handle: HANDLE,
    #[cfg(test)]
    close_count: Option<Arc<AtomicUsize>>,
}

// SAFETY: Win32 Event 内核对象允许跨线程调用 `SetEvent` / `WaitForSingleObject`，
// 且 `CloseHandle` 仅在最后一个 `Arc<Win32Event>` 析构时执行唯一一次。
unsafe impl Send for Win32Event {}
unsafe impl Sync for Win32Event {}

impl Win32Event {
    /// 创建手动重置、初始未置位的匿名 Win32 事件对象。
    pub(crate) fn create_manual_reset() -> Result<Self, AppError> {
        // SAFETY: 标准匿名事件创建，无外部指针生命周期依赖。
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|err| AppError::Media(format!("创建 WASAPI 停止事件失败：{err}")))?;
        Ok(Self {
            handle,
            #[cfg(test)]
            close_count: None,
        })
    }

    /// 触发事件置位；`&self` 借用保证句柄引用计数 `>= 1`。
    pub(crate) fn set(&self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            // SAFETY: `self.handle` 由 `Win32Event` 独占托管并在 `Drop` 前持续有效。
            unsafe {
                let _ = SetEvent(self.handle);
            }
        }
    }

    /// 非阻塞查询事件是否已置位。
    pub(crate) fn is_signaled(&self) -> bool {
        if self.handle.is_invalid() || self.handle.0.is_null() {
            return true;
        }
        // SAFETY: `&self` 借用保证句柄存活。
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    #[cfg(test)]
    pub(super) fn set_close_counter(&mut self, counter: Arc<AtomicUsize>) {
        self.close_count = Some(counter);
    }
}

impl Drop for Win32Event {
    /// 仅在最后一个持有者释放引用时执行唯一一次 `CloseHandle`。
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            #[cfg(test)]
            if let Some(counter) = &self.close_count {
                counter.fetch_add(1, Ordering::AcqRel);
            }
            // SAFETY: 所有 `Arc` 引用已清零，无任何线程可再访问 `self.handle`。
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE(ptr::null_mut());
        }
    }
}
