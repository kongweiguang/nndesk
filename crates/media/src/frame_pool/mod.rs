//! 零每帧堆分配的帧缓冲池、深度为 1 的最新帧覆写槽与跨平台帧表面抽象导出入口。
//!
//! @author kongweiguang

mod surface;

use std::{
    fmt,
    ops::{Deref, DerefMut},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};

#[cfg(windows)]
pub use self::surface::D3d11SharedVideoSurface;
#[cfg(target_os = "macos")]
pub use self::surface::MacPixelBufferSurface;
pub use self::surface::{DecodedSurface, FrameSurface, GpuSurfaceBackend};

/// 默认单块缓冲区回收池允许保留的最大容量上限（64 MiB）。
const DEFAULT_MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// 生产管线统一的 4K BGRA8 帧缓冲池单块回收上限（40 MiB）。
pub const DEFAULT_FRAME_POOL_MAX_BYTES: usize = 40 * 1024 * 1024;

/// 复用帧缓冲池，通过有界无锁队列循环回收 `Vec<u8>`。
#[derive(Clone, Debug)]
pub struct FrameBufferPool {
    inner: Arc<FrameBufferPoolInner>,
}

#[derive(Debug)]
struct FrameBufferPoolInner {
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    max_retained_bytes: usize,
    allocations: AtomicU64,
    reuses: AtomicU64,
    recycles: AtomicU64,
}

/// 缓冲池统计快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FramePoolStats {
    pub allocations: u64,
    pub reuses: u64,
    pub recycles: u64,
    pub available: usize,
}

impl FrameBufferPool {
    /// 创建指定池深度与单块回收上限的复用缓冲池。
    pub fn new(pool_depth: usize, max_retained_bytes: usize) -> Self {
        let depth = pool_depth.max(1);
        let (tx, rx) = bounded(depth);
        Self {
            inner: Arc::new(FrameBufferPoolInner {
                tx,
                rx,
                max_retained_bytes: max_retained_bytes.max(4096),
                allocations: AtomicU64::new(0),
                reuses: AtomicU64::new(0),
                recycles: AtomicU64::new(0),
            }),
        }
    }

    /// 使用默认回收上限（64 MiB）创建缓冲池并预热 `prewarm_count` 块缓冲。
    pub fn with_prewarm(pool_depth: usize, prewarm_count: usize, initial_bytes: usize) -> Self {
        let pool = Self::new(pool_depth, DEFAULT_MAX_RETAINED_BYTES);
        let count = prewarm_count.min(pool_depth.max(1));
        for _ in 0..count {
            let buf = Vec::with_capacity(initial_bytes);
            if pool.inner.tx.try_send(buf).is_ok() {
                pool.inner.allocations.fetch_add(1, Ordering::Relaxed);
            }
        }
        pool
    }

    fn acquire_internal(
        &self,
        min_capacity: usize,
        clear: bool,
        resize_to: Option<usize>,
    ) -> PooledBuffer {
        let mut data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                if clear {
                    reused.clear();
                }
                if reused.capacity() < min_capacity {
                    reused.reserve(min_capacity - reused.capacity());
                }
                reused
            }
            Err(_) => {
                self.inner.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::with_capacity(min_capacity)
            }
        };
        if let Some(len) = resize_to {
            data.resize(len, 0);
        }
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// 获取一块长度恰好为 `len` 的可写缓冲区。
    pub fn acquire_sized(&self, len: usize) -> PooledBuffer {
        self.acquire_internal(len, true, Some(len))
    }

    /// 获取一块已清空但至少具备 `min_capacity` 容量的可写缓冲区。
    pub fn acquire_with_capacity(&self, min_capacity: usize) -> PooledBuffer {
        self.acquire_internal(min_capacity, true, None)
    }

    /// 获取一块保留已初始化长度的可覆写缓冲区。
    pub fn acquire_reusable_len(&self, min_capacity: usize) -> PooledBuffer {
        self.acquire_internal(min_capacity, false, None)
    }

    /// 显式归还外部 `Vec<u8>` 到缓冲池。
    pub fn recycle(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > self.inner.max_retained_bytes {
            return;
        }
        if self.inner.tx.try_send(buf).is_ok() {
            self.inner.recycles.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 返回当前缓冲池统计快照。
    pub fn stats(&self) -> FramePoolStats {
        FramePoolStats {
            allocations: self.inner.allocations.load(Ordering::Relaxed),
            reuses: self.inner.reuses.load(Ordering::Relaxed),
            recycles: self.inner.recycles.load(Ordering::Relaxed),
            available: self.inner.rx.len(),
        }
    }
}

/// 受池托管的 RAII 字节缓冲句柄：`Drop` 时自动归还到 `FrameBufferPool`。
#[derive(Debug)]
pub struct PooledBuffer {
    data: Option<Vec<u8>>,
    pool: Arc<FrameBufferPoolInner>,
}

impl PooledBuffer {
    /// 返回底层字节切片。
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_deref().unwrap_or(&[])
    }

    /// 返回底层可变 `Vec<u8>` 引用。
    pub fn as_vec_mut(&mut self) -> &mut Vec<u8> {
        self.data.get_or_insert_with(Vec::new)
    }

    /// 返回当前已分配容量。
    pub fn capacity(&self) -> usize {
        self.data.as_ref().map_or(0, Vec::capacity)
    }

    /// 脱离缓冲池托管并移交底层 `Vec<u8>` 所有权。
    pub fn into_vec(mut self) -> Vec<u8> {
        self.data.take().unwrap_or_default()
    }
}

impl Deref for PooledBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for PooledBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data.as_deref_mut().unwrap_or(&mut [])
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        if let Some(buf) = self.data.take()
            && buf.capacity() > 0
            && buf.capacity() <= self.pool.max_retained_bytes
            && self.pool.tx.try_send(buf).is_ok()
        {
            self.pool.recycles.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Debug)]
struct LatestSlotState<T> {
    frame: Option<T>,
    closed: bool,
}

type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

/// 深度为 1 的最新帧覆写槽：写入新帧时直接淘汰未消费旧帧，支持事件唤醒回调。
pub struct AtomicLatestFrameSlot<T> {
    state: Mutex<LatestSlotState<T>>,
    ready: Condvar,
    wakeup: Mutex<Option<WakeupCallback>>,
    pushed: AtomicU64,
    dropped: AtomicU64,
}

impl<T: fmt::Debug> fmt::Debug for AtomicLatestFrameSlot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicLatestFrameSlot")
            .field("pushed", &self.pushed.load(Ordering::Relaxed))
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

/// 最新帧槽统计快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatestSlotStats {
    pub pushed: u64,
    pub dropped: u64,
    pub has_pending: bool,
    pub closed: bool,
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<T> AtomicLatestFrameSlot<T> {
    /// 创建空的深度=1 最新帧槽。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LatestSlotState {
                frame: None,
                closed: false,
            }),
            ready: Condvar::new(),
            wakeup: Mutex::new(None),
            pushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// 注册或替换非阻塞事件驱动唤醒回调。
    pub fn set_wakeup_callback(&self, callback: Option<WakeupCallback>) {
        *lock_unpoisoned(&self.wakeup) = callback;
    }

    fn fire_wakeup(&self) {
        let cb = lock_unpoisoned(&self.wakeup).clone();
        if let Some(callback) = cb {
            callback();
        }
    }

    /// 推入最新一帧，返回被覆盖淘汰的旧帧。
    pub fn push(&self, frame: T) -> Option<T> {
        let mut guard = self.lock_state();
        if guard.closed {
            return Some(frame);
        }
        let replaced = guard.frame.replace(frame);
        self.pushed.fetch_add(1, Ordering::Relaxed);
        if replaced.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(guard);
        self.ready.notify_one();
        self.fire_wakeup();
        replaced
    }

    /// 非阻塞取走当前最新帧。
    pub fn take_latest(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// 阻塞等待新帧到达、槽关闭或超时。
    pub fn wait_latest(&self, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock_state();
        loop {
            if let Some(frame) = guard.frame.take() {
                return Some(frame);
            }
            if guard.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next_guard, wait_res) = self
                .ready
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                return guard.frame.take();
            }
        }
    }

    /// 清空当前尚未消费的帧并返回之。
    pub fn clear(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// 持锁标记关闭并唤醒全部等待者，杜绝丢唤醒。
    pub fn close(&self) {
        let mut guard = self.lock_state();
        guard.closed = true;
        drop(guard);
        self.ready.notify_all();
        self.fire_wakeup();
    }

    /// 判断槽是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.lock_state().closed
    }

    /// 返回统计快照。
    pub fn stats(&self) -> LatestSlotStats {
        let guard = self.lock_state();
        LatestSlotStats {
            pushed: self.pushed.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            has_pending: guard.frame.is_some(),
            closed: guard.closed,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LatestSlotState<T>> {
        lock_unpoisoned(&self.state)
    }
}

impl<T> Default for AtomicLatestFrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}
