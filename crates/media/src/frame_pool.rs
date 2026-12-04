//! 零每帧堆分配的帧缓冲池、深度为 1 的最新帧覆写槽与跨平台帧表面抽象。
//!
//! @author kongweiguang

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
use nndesk_application::ports::media::PixelFormat;

/// 默认单块缓冲区回收池允许保留的最大容量上限（64 MiB），防止极端分辨率切换后常驻内存膨胀。
const DEFAULT_MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// 生产管线统一的 4K BGRA8（3840x2160x4 ≈ 33.2 MiB + 对齐余量）帧缓冲池单块回收上限（40 MiB），
/// 彻底避免 4K 画面在宿主采集与主控解码路径因 16/32 MiB 过小上限被每帧丢弃并反复堆分配。
pub const DEFAULT_FRAME_POOL_MAX_BYTES: usize = 40 * 1024 * 1024;

/// 复用帧缓冲池，通过有界无锁队列循环回收 `Vec<u8>`，稳态推流阶段实现零每帧堆分配。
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

/// 缓冲池统计快照，用于诊断稳态热路径是否存在意外堆分配。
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

    /// 使用默认回收上限（64 MiB）创建缓冲池，并按给定初始字节数预热 `prewarm_count` 块缓冲。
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

    /// 获取一块长度恰好为 `len` 的可写缓冲区；优先复用池中既有内存，不足时仅扩展容量。
    pub fn acquire_sized(&self, len: usize) -> PooledBuffer {
        let mut data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                reused.clear();
                if reused.capacity() < len {
                    reused.reserve(len - reused.capacity());
                }
                reused
            }
            Err(_) => {
                self.inner.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::with_capacity(len)
            }
        };
        data.resize(len, 0);
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// 获取一块已清空但至少具备 `min_capacity` 容量的可写缓冲区，适合编码器复用输出切片。
    pub fn acquire_with_capacity(&self, min_capacity: usize) -> PooledBuffer {
        let data = match self.inner.rx.try_recv() {
            Ok(mut reused) => {
                self.inner.reuses.fetch_add(1, Ordering::Relaxed);
                reused.clear();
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
        PooledBuffer {
            data: Some(data),
            pool: Arc::clone(&self.inner),
        }
    }

    /// 显式归还一块外部所有权 `Vec<u8>` 到缓冲池，供桥接 `CapturedFrame`/`DecodedFrame` 复用内存。
    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > self.inner.max_retained_bytes {
            return;
        }
        buf.clear();
        if self.inner.tx.try_send(buf).is_ok() {
            self.inner.recycles.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 返回当前缓冲池分配、复用与空闲计数快照。
    pub fn stats(&self) -> FramePoolStats {
        FramePoolStats {
            allocations: self.inner.allocations.load(Ordering::Relaxed),
            reuses: self.inner.reuses.load(Ordering::Relaxed),
            recycles: self.inner.recycles.load(Ordering::Relaxed),
            available: self.inner.rx.len(),
        }
    }
}

/// 受池托管的 RAII 字节缓冲句柄：`Drop` 时自动归还到 `FrameBufferPool`，避免热路径频繁分配释放。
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

    /// 返回当前已分配容量，便于测试验证零重复扩容。
    pub fn capacity(&self) -> usize {
        self.data.as_ref().map_or(0, Vec::capacity)
    }

    /// 脱离缓冲池托管并移交底层 `Vec<u8>` 所有权（用于交付给端口层 DTO）。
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
        if let Some(mut buf) = self.data.take()
            && buf.capacity() > 0
            && buf.capacity() <= self.pool.max_retained_bytes
        {
            buf.clear();
            if self.pool.tx.try_send(buf).is_ok() {
                self.pool.recycles.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// 跨平台 GPU 表面后端标识，为 M3 D3D11/CVPixelBuffer/DMA-BUF 零拷贝管线预留稳定契约。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum GpuSurfaceBackend {
    D3D11Texture2D,
    CvPixelBuffer,
    DmaBuf,
}

/// 跨平台视频帧表面抽象：当前阶段承载池化 CPU BGRA/NV12/I420 帧，并保留未来 GPU 零拷贝句柄分支。
#[derive(Debug)]
pub enum FrameSurface {
    Cpu {
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: PixelFormat,
        buffer: PooledBuffer,
    },
    GpuHandle {
        backend: GpuSurfaceBackend,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        shared_handle: u64,
    },
}

impl FrameSurface {
    /// 返回表面像素宽度。
    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu { width, .. } | Self::GpuHandle { width, .. } => *width,
        }
    }

    /// 返回表面像素高度。
    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu { height, .. } | Self::GpuHandle { height, .. } => *height,
        }
    }

    /// 返回表面像素格式。
    pub fn pixel_format(&self) -> PixelFormat {
        match self {
            Self::Cpu { pixel_format, .. } | Self::GpuHandle { pixel_format, .. } => *pixel_format,
        }
    }

    /// 判断当前表面是否位于 GPU 显存零拷贝路径。
    pub fn is_gpu_surface(&self) -> bool {
        matches!(self, Self::GpuHandle { .. })
    }
}

#[derive(Debug)]
struct LatestSlotState<T> {
    frame: Option<T>,
    closed: bool,
}

type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

/// 深度为 1 的最新帧覆写槽：写入新帧时直接淘汰尚未消费的旧帧，彻底消除帧队列积压延迟。
/// 将 `frame` 与 `closed` 纳入同一把互斥锁保护，从根因消除 `Condvar` 关闭唤醒丢失竞态；
/// 同时支持注册非阻塞事件唤醒回调（`set_wakeup_callback`），让 GPUI 渲染层在解码落槽瞬间立即渲染，
/// 彻底摆脱 16ms 定时轮询带来的高刷掉帧与延迟抖动。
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

/// 最新帧槽的投递与丢弃统计。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatestSlotStats {
    pub pushed: u64,
    pub dropped: u64,
    pub has_pending: bool,
    pub closed: bool,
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

    /// 注册/替换事件驱动唤醒回调：每次 `push()` 写入新帧或 `close()` 关闭槽后在释放状态锁后调用，
    /// 供 GPUI 异步渲染泵零轮询即时响应（回调实现必须非阻塞且极快）。
    pub fn set_wakeup_callback(&self, callback: Option<WakeupCallback>) {
        let mut guard = match self.wakeup.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = callback;
    }

    /// 触发已注册的非阻塞外部事件唤醒回调。
    fn fire_wakeup(&self) {
        let cb = {
            let guard = match self.wakeup.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        };
        if let Some(callback) = cb {
            callback();
        }
    }

    /// 推入最新一帧；若槽已关闭则直接退回 `Some(frame)` 不再入槽；
    /// 若槽中仍有未被消费的旧帧，则直接覆盖并返回被淘汰的旧帧（供调用方回收内存）。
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

    /// 非阻塞取走当前最新帧；若槽为空返回 `None`。
    pub fn take_latest(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// 阻塞等待直到有新帧到达、槽被关闭或超过 `timeout`；超时或已关闭且无残留帧时返回 `None`。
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
            let wait_for = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = match self.ready.wait_timeout(guard, wait_for) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
            if wait_res.timed_out() {
                return guard.frame.take();
            }
        }
    }

    /// 清空当前尚未消费的帧并返回之，常用于切屏或重连冲刷旧画面。
    pub fn clear(&self) -> Option<T> {
        self.lock_state().frame.take()
    }

    /// 在持锁状态下标记槽已关闭再唤醒全部等待消费者，彻底杜绝条件变量丢失唤醒。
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

    /// 返回投递次数、被最新帧覆盖淘汰次数与当前占用状态。
    pub fn stats(&self) -> LatestSlotStats {
        let guard = self.lock_state();
        LatestSlotStats {
            pushed: self.pushed.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            has_pending: guard.frame.is_some(),
            closed: guard.closed,
        }
    }

    /// 获取内部状态互斥锁，遇到毒化时安全恢复避免热路径 panic。
    fn lock_state(&self) -> std::sync::MutexGuard<'_, LatestSlotState<T>> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl<T> Default for AtomicLatestFrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}
