//! `nndesk-media` 单一集成测试二进制入口（将原 11 个独立测试二进制合流为 1 个 `it` 可执行文件）。
//!
//! 同时挂载**线程隔离**的 `ThreadCountingAllocator` 全局分配器：仅在测试线程显式进入
//! `measure_thread_allocs` 作用域期间累加本线程堆分配，确保并行 `cargo test` 下
//! 64 槽音频抗抖动环与 256 槽输入合并环的稳态零分配证明 100% 确定且零串扰。
//!
//! @author kongweiguang

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

/// 串行化共享进程级硬件护盾/准入全局状态的测试模块，防止同进程并发污染。
pub(crate) static GLOBAL_CODEC_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 当前正在统计堆分配的 OS 线程 ID（`0` 表示未开启度量；仅单一持锁测试线程可进入）。
static TRACKED_TID: AtomicU32 = AtomicU32::new(0);
static THREAD_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
static THREAD_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static THREAD_ALLOC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 返回当前 OS 线程的轻量无分配整数标识（避免调用可能首次分配 TLS 的 `std::thread::current()`）。
#[inline]
fn raw_thread_id() -> u32 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        // SAFETY: `GetCurrentThreadId` 无副作用且永不触发堆分配。
        unsafe { GetCurrentThreadId().max(1) }
    }
    #[cfg(unix)]
    {
        // SAFETY: `pthread_self` 无副作用且永不触发堆分配。
        let id = unsafe { libc::pthread_self() as usize };
        ((id ^ (id >> 32)) as u32).max(1)
    }
    #[cfg(not(any(windows, unix)))]
    {
        1
    }
}

/// 线程隔离的零分配度量包装分配器：未命中 `TRACKED_TID` 时仅多一次 `Relaxed` 原子读。
struct ThreadCountingAllocator;

unsafe impl GlobalAlloc for ThreadCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let tracked = TRACKED_TID.load(Ordering::Relaxed);
        if tracked != 0 && tracked == raw_thread_id() {
            THREAD_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            THREAD_ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 原样透传调用方有效 layout。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 原样透传已分配指针与 layout。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let tracked = TRACKED_TID.load(Ordering::Relaxed);
        if tracked != 0 && tracked == raw_thread_id() {
            THREAD_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            THREAD_ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 原样透传调用方有效 layout。
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let tracked = TRACKED_TID.load(Ordering::Relaxed);
        if tracked != 0 && tracked == raw_thread_id() {
            THREAD_ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            if new_size > layout.size() {
                THREAD_ALLOC_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            }
        }
        // SAFETY: 原样透传 ptr/layout/new_size。
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: ThreadCountingAllocator = ThreadCountingAllocator;

/// 在当前线程上独占度量同步闭包的堆分配 `(calls, bytes)`，与并行测试线程完全隔离。
pub(crate) fn measure_current_thread_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    let _guard = THREAD_ALLOC_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    THREAD_ALLOC_CALLS.store(0, Ordering::Release);
    THREAD_ALLOC_BYTES.store(0, Ordering::Release);
    TRACKED_TID.store(raw_thread_id(), Ordering::Release);
    let out = f();
    TRACKED_TID.store(0, Ordering::Release);
    let calls = THREAD_ALLOC_CALLS.load(Ordering::Acquire);
    let bytes = THREAD_ALLOC_BYTES.load(Ordering::Acquire);
    (out, calls, bytes)
}

#[path = "host_media/mod.rs"]
mod host_media;
#[path = "viewer_media/mod.rs"]
mod viewer_media;

#[cfg(feature = "desktop")]
#[path = "it/linux_media_policy.rs"]
mod linux_media_policy;
#[cfg(feature = "desktop")]
#[path = "it/mac_media_policy.rs"]
mod mac_media_policy;
#[cfg(feature = "desktop")]
#[path = "it/native_nvenc_and_wasapi.rs"]
mod native_nvenc_and_wasapi;
#[cfg(feature = "desktop")]
#[path = "it/perf_benchmark.rs"]
mod perf_benchmark;
#[cfg(feature = "desktop")]
#[path = "it/stream_budget.rs"]
mod stream_budget;
#[cfg(feature = "desktop")]
#[path = "it/stream_deadlock_and_cursor_regression.rs"]
mod stream_deadlock_and_cursor_regression;
#[cfg(feature = "desktop")]
#[path = "it/uipi_and_decoder_silent_stall.rs"]
mod uipi_and_decoder_silent_stall;
#[cfg(feature = "desktop")]
#[path = "it/wave2_wakeup_resize_and_idr_recovery.rs"]
mod wave2_wakeup_resize_and_idr_recovery;
#[cfg(feature = "desktop")]
#[path = "it/win_input_and_codec.rs"]
mod win_input_and_codec;
#[cfg(feature = "desktop")]
#[path = "it/zero_alloc_proofs.rs"]
mod zero_alloc_proofs;
