//! 零拷贝环形 `BytesMut` Slab 缓冲池与受界增量流读取辅助。
//!
//! 设计原因与不变量：
//! - 传统每帧 `vec![0u8; header.payload_len]` 存在两大问题：
//!   1. 安全炸弹：恶意或异常对端仅发送 28B 假头（声明 32 MiB）即可诱发 16×32 MiB = 512 MiB 瞬时分配（B03 同源隐患）；
//!   2. 性能损耗：稳态高频视频帧与数据报频繁触发堆分配/释放（P3）；
//! - `BytesMutSlabPool` 维护固定上限的预分配 `BytesMut` 槽位，签出 `BytesMut` 供发送端直接写入并 `.freeze()`；
//! - `read_incremental_vec` / `read_exact_incremental` 将初始分配严格封顶在 `INITIAL_READ_CAP_BYTES`（64 KiB），
//!   仅在实际字节从网络到达后才按倍增扩容至声明长度，彻底消除假头 OOM 攻击面。
//!
//! @author kongweiguang

use bytes::{Bytes, BytesMut};
use iroh::endpoint::{ReadError, ReadExactError, RecvStream};

use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;

use crate::sync::FastMutex;

/// 流载荷初始预分配上限（64 KiB）：既覆盖常见 P 帧/控制帧避免多次扩容，又阻断 32 MiB 假头瞬时 OOM。
pub const INITIAL_READ_CAP_BYTES: usize = 64 * 1024;
/// 默认 Slab 池单槽保留上限（1 MiB）：超过该大小的极端 4K IDR 释放时不长期滞留内存。
pub const DEFAULT_MAX_RETAINED_SLOT_BYTES: usize = 1024 * 1024;
/// 默认视频帧 Slab 池槽位上限。
pub const DEFAULT_VIDEO_SLAB_SLOTS: usize = 8;
/// 默认 Datagram 小包 Slab 池单槽容量（覆盖常见 IPv6/QUIC Path MTU）。
pub const DEFAULT_DATAGRAM_SLOT_BYTES: usize = 2048;

/// 可归还的 `BytesMut` Slab 槽位池（线程安全、无锁中毒）。
///
/// 内部同时维护：
/// - `slots`：按需签出/归还整块 `BytesMut`（用于可变构建路径）；
/// - `ring`：预分配连续环形 `BytesMut`（`freeze_copy` 与 `pack_header_chunk` 直接切片 `.freeze()`，
///   在先前 `Bytes` 释放或尾部仍有余量时严格达成稳态 `0` 堆分配，无需任何 `unsafe`）。
#[derive(Debug)]
pub struct BytesMutSlabPool {
    slots: FastMutex<Vec<BytesMut>>,
    ring: FastMutex<BytesMut>,
    max_slots: usize,
    default_slot_cap: usize,
    max_retained_cap: usize,
}

impl BytesMutSlabPool {
    /// 创建预分配参数受界的 Slab 缓冲池；`ring` 默认按 `default_slot_cap * max_slots.min(4)`
    /// 一次性分配连续零拷贝切片池（封顶 `max_retained_cap`），消除高频小包/帧头逐帧 `malloc`。
    pub fn new(max_slots: usize, default_slot_cap: usize, max_retained_cap: usize) -> Self {
        let cap = max_slots.max(1);
        let default_cap = default_slot_cap.max(64);
        let retained_cap = max_retained_cap.max(default_cap);
        let ring_cap = default_cap.saturating_mul(cap.min(4)).min(retained_cap);
        Self {
            slots: FastMutex::new(Vec::with_capacity(cap)),
            ring: FastMutex::new(BytesMut::with_capacity(ring_cap)),
            max_slots: cap,
            default_slot_cap: default_cap,
            max_retained_cap: retained_cap,
        }
    }

    /// 构造适用于 Plane 2 视频帧收发的默认 Slab 池。
    pub fn video_default() -> Self {
        Self::new(
            DEFAULT_VIDEO_SLAB_SLOTS,
            INITIAL_READ_CAP_BYTES,
            DEFAULT_MAX_RETAINED_SLOT_BYTES,
        )
    }

    /// 构造适用于 Plane 1 高频键鼠/音频数据报的默认 Slab 池（64 KiB 连续环形缓冲）。
    pub fn datagram_default() -> Self {
        Self::new(16, DEFAULT_DATAGRAM_SLOT_BYTES, 64 * 1024)
    }

    /// 签出一个至少拥有 `min_capacity` 容量的清空 `BytesMut`。
    /// 优先复用池内已有槽位，池空时才回退到堆分配。
    pub fn checkout(&self, min_capacity: usize) -> BytesMut {
        let target = min_capacity.max(self.default_slot_cap);
        let mut pooled = {
            let mut guard = self.slots.lock();
            guard.pop()
        };
        if let Some(ref mut buf) = pooled {
            buf.clear();
            if buf.capacity() < target {
                buf.reserve(target.saturating_sub(buf.capacity()));
            }
            if let Some(ready) = pooled {
                return ready;
            }
        }
        BytesMut::with_capacity(target)
    }

    /// 将已用毕的 `BytesMut` 归还池中；若容量超过保留上限或池已满则直接丢弃回收。
    pub fn recycle(&self, mut buf: BytesMut) {
        if buf.capacity() > self.max_retained_cap {
            return;
        }
        buf.clear();
        let mut guard = self.slots.lock();
        if guard.len() < self.max_slots {
            guard.push(buf);
        }
    }

    /// 将切片写入内部连续环形 `BytesMut` 并 `.freeze()` 为 `Bytes`。
    /// 只要尾部仍有余量或此前 `Bytes` 切片已消费释放，`bytes::BytesMut::reserve` 会原地回收
    /// 底层内存（切忌在 `ring.capacity() < data.len()` 时绕过 `reserve()`，否则环尾归零后会退化为
    /// 每包一次堆分配！）；仅单包超过 `max_retained_cap` 时才旁路直配，避免撑大常驻环。
    pub fn freeze_copy(&self, data: &[u8]) -> Bytes {
        if data.is_empty() {
            return Bytes::new();
        }
        if data.len() > self.max_retained_cap {
            let mut buf = BytesMut::with_capacity(data.len());
            buf.extend_from_slice(data);
            return buf.freeze();
        }
        let mut ring = self.ring.lock();
        ring.reserve(data.len());
        ring.extend_from_slice(data);
        ring.split_to(data.len()).freeze()
    }

    /// 返回当前池内空闲可复用槽位数（供单测与诊断观测）。
    pub fn pooled_count(&self) -> usize {
        self.slots.lock().len()
    }

    /// 返回内部环形切片缓冲的当前总容量（供基准与零分配测试确认预分配到位）。
    pub fn ring_capacity(&self) -> usize {
        self.ring.lock().capacity()
    }
}

/// 打包可选的 28B `video_epoch` 前导块与 28B 视频帧头至复用 `BytesMut` 环形缓冲并冻结为 `Bytes`。
/// 稳态下（前序头切片已发送释放或环尾仍有余量）严格 `0` 堆分配（P3）。
#[inline]
pub fn pack_header_chunk(
    ring: &mut BytesMut,
    epoch: u64,
    needs_epoch_prefix: bool,
    header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
) -> Bytes {
    let header_len = if needs_epoch_prefix {
        VIDEO_FRAME_HEADER_SIZE * 2
    } else {
        VIDEO_FRAME_HEADER_SIZE
    };
    ring.reserve(header_len);
    if needs_epoch_prefix {
        ring.extend_from_slice(&crate::video_epoch::prefix(epoch));
    }
    ring.extend_from_slice(header_bytes);
    ring.split_to(header_len).freeze()
}

/// 面向 Plane 2 / Plane 3 的受界增量读取错误，保留 `Reset` 与提前 EOF 的精确字节进度。
#[derive(Debug)]
pub enum IncrementalReadError {
    ReadError(ReadError),
    FinishedEarly(usize),
}

impl From<IncrementalReadError> for ReadExactError {
    /// 转换回 `noq::ReadExactError` 以复用上层既有 Reset/断连分类逻辑。
    fn from(value: IncrementalReadError) -> Self {
        match value {
            IncrementalReadError::ReadError(err) => Self::ReadError(err),
            IncrementalReadError::FinishedEarly(bytes) => Self::FinishedEarly(bytes),
        }
    }
}

/// 从 QUIC `RecvStream` 按需增量读取恰好 `expected_len` 字节（初始容量封顶 `INITIAL_READ_CAP_BYTES`）。
///
/// 安全约束：
/// - 绝不在读到真实载荷前一次性分配 `expected_len` 字节，彻底封死伪造长度头 OOM 炸弹；
/// - 每次扩容严格以 `expected_len` 为上界，绝不超量预留。
pub(crate) async fn read_exact_incremental_vec(
    recv: &mut RecvStream,
    prefix: &[u8],
    expected_len: usize,
) -> Result<Vec<u8>, IncrementalReadError> {
    let total_expected = prefix.len().saturating_add(expected_len);
    let initial_cap = prefix
        .len()
        .saturating_add(expected_len.min(INITIAL_READ_CAP_BYTES));
    let mut out = Vec::with_capacity(initial_cap);
    out.extend_from_slice(prefix);

    let mut read_total = 0usize;
    let mut scratch = [0u8; 8 * 1024];
    while read_total < expected_len {
        let remaining = expected_len - read_total;
        // 直接读入空闲容量可避免一次额外内存拷贝；仅当剩余空间耗尽时按倍增且封顶的方式扩容。
        let current_cap = out.capacity();
        if out.len() == current_cap {
            let next_target = current_cap
                .max(INITIAL_READ_CAP_BYTES)
                .saturating_mul(2)
                .min(total_expected);
            let grow = next_target
                .saturating_sub(out.len())
                .max(remaining.min(8 * 1024));
            out.reserve(grow.min(remaining));
        }
        let chunk_max = remaining.min(scratch.len());
        match recv.read(&mut scratch[..chunk_max]).await {
            Ok(Some(0)) | Ok(None) => return Err(IncrementalReadError::FinishedEarly(read_total)),
            Ok(Some(n)) => {
                out.extend_from_slice(&scratch[..n]);
                read_total = read_total.saturating_add(n);
            }
            Err(err) => return Err(IncrementalReadError::ReadError(err)),
        }
    }
    Ok(out)
}

/// 从 QUIC `RecvStream` 按需增量读取恰好 `expected_len` 字节到 `BytesMut`（用于零拷贝 Slab 复用）。
///
/// 当读取中途被 `RESET_STREAM` 或 EOF 打断时，调用方应将 `buf` 交回 `BytesMutSlabPool::recycle`。
pub async fn read_exact_incremental_bytes(
    recv: &mut RecvStream,
    buf: &mut BytesMut,
    expected_len: usize,
) -> Result<(), IncrementalReadError> {
    buf.clear();
    let initial_cap = expected_len.min(INITIAL_READ_CAP_BYTES);
    if buf.capacity() < initial_cap {
        buf.reserve(initial_cap.saturating_sub(buf.capacity()));
    }
    let mut read_total = 0usize;
    let mut scratch = [0u8; 8 * 1024];
    while read_total < expected_len {
        let remaining = expected_len - read_total;
        let chunk_max = remaining.min(scratch.len());
        match recv.read(&mut scratch[..chunk_max]).await {
            Ok(Some(0)) | Ok(None) => return Err(IncrementalReadError::FinishedEarly(read_total)),
            Ok(Some(n)) => {
                if buf.capacity() - buf.len() < n {
                    let target = buf
                        .capacity()
                        .max(INITIAL_READ_CAP_BYTES)
                        .saturating_mul(2)
                        .min(expected_len);
                    let grow = target.saturating_sub(buf.len()).max(n);
                    buf.reserve(grow.min(remaining));
                }
                buf.extend_from_slice(&scratch[..n]);
                read_total = read_total.saturating_add(n);
            }
            Err(err) => return Err(IncrementalReadError::ReadError(err)),
        }
    }
    Ok(())
}
