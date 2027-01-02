//! 全局堆分配计数分配器封装（`CountingAllocator`），用于验证热路径稳态零分配不变量。
//!
//! 设计原因：热路径性能回归往往源自一次不经意的 `Vec` 克隆或 `Box::pin`；
//! 将 `#[global_allocator] static ALLOC: CountingAllocator<std::alloc::System> = CountingAllocator::new(std::alloc::System);`
//! 挂入基准或集成测试入口后，`measure_allocs` 可在纳秒级精确统计堆分配次数与字节数。
//!
//! 约束：计数器采用进程级 `AtomicUsize`（`Relaxed` 序），并发多线程同时跑基准时须串行执行
//! 或使用独立测试二进制；测量自身绝不触发任何堆分配。
//!
//! @author kongweiguang

use std::{
    alloc::{GlobalAlloc, Layout},
    sync::atomic::{AtomicUsize, Ordering},
};

static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static DEALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

/// 包装任意底层 `GlobalAlloc`，在每次分配/释放时累加无锁原子计数。
pub struct CountingAllocator<A> {
    inner: A,
}

impl<A> CountingAllocator<A> {
    /// 构造常量可初始化的计数分配器包装。
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: 原样透传调用方提供的有效 layout 给底层分配器。
        unsafe { self.inner.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        DEALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: 原样透传已分配指针与对应 layout 给底层分配器。
        unsafe { self.inner.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: 原样透传有效 layout 给底层分配器。
        unsafe { self.inner.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        if new_size > layout.size() {
            ALLOC_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 原样透传 ptr/layout/new_size 给底层分配器。
        unsafe { self.inner.realloc(ptr, layout, new_size) }
    }
}

/// 单次代码区间的堆分配度量快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocMetrics {
    pub alloc_calls: usize,
    pub alloc_bytes: usize,
    pub dealloc_calls: usize,
}

impl AllocMetrics {
    /// 是否严格满足零堆分配不变量。
    pub const fn is_zero_alloc(self) -> bool {
        self.alloc_calls == 0 && self.alloc_bytes == 0
    }
}

/// 读取进程累计分配次数。
pub fn alloc_calls_total() -> usize {
    ALLOC_CALLS.load(Ordering::Relaxed)
}

/// 读取进程累计分配字节数。
pub fn alloc_bytes_total() -> usize {
    ALLOC_BYTES.load(Ordering::Relaxed)
}

/// 读取进程累计释放次数。
pub fn dealloc_calls_total() -> usize {
    DEALLOC_CALLS.load(Ordering::Relaxed)
}

/// 将进程级分配计数器归零。
pub fn reset_alloc_counters() {
    ALLOC_CALLS.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    DEALLOC_CALLS.store(0, Ordering::Relaxed);
}

/// 度量同步闭包执行期间的堆分配增量并返回结果与统计。
pub fn measure_allocs<T, F: FnOnce() -> T>(f: F) -> (T, AllocMetrics) {
    let before_calls = alloc_calls_total();
    let before_bytes = alloc_bytes_total();
    let before_deallocs = dealloc_calls_total();
    let out = f();
    let metrics = AllocMetrics {
        alloc_calls: alloc_calls_total().saturating_sub(before_calls),
        alloc_bytes: alloc_bytes_total().saturating_sub(before_bytes),
        dealloc_calls: dealloc_calls_total().saturating_sub(before_deallocs),
    };
    (out, metrics)
}
