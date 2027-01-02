//! 零堆分配 64 槽位序号环形包重排窗口与固定容量循环 `f32` PCM 缓冲。
//!
//! 设计原因与性能取舍（P5 硬实时音频）：
//! - 以 `Box<[PacketSlot; 64]>`（按 `seq & 63` O(1) 寻址）彻底替代 `BTreeMap<i64, QueuedPacket>`，
//!   消除每包红黑树节点堆分配与 `O(log N)` 指针追踪；
//! - 内联 `[u8; MAX_OPUS_PACKET_BYTES]` 覆盖全部真实 10ms/20ms Opus 包（稳态 **0 堆分配**），
//!   仅在测试用超长裸 PCM 帧超过 640B 时才落入可选 `overflow` 槽位以保持 100% 兼容性；
//! - `PcmSampleRing` 为 2 次幂定长环形缓冲，支持 O(1) 追加、弹出与零搬移交叉淡化裁剪。
//!
//! @author kongweiguang

use crate::audio::opus_codec::MAX_OPUS_PACKET_BYTES;

/// 乱序重排环形槽位数（必须为 2 的整数次幂）。
pub(super) const MAX_REORDER_WINDOW_PACKETS: usize = 64;
const REORDER_RING_MASK: u64 = (MAX_REORDER_WINDOW_PACKETS - 1) as u64;

/// 单个重排包槽位（构造期一次分配，稳态复用）。
pub(super) struct PacketSlot {
    occupied: bool,
    seq: i64,
    frame_ms: u8,
    inline_len: usize,
    inline_data: [u8; MAX_OPUS_PACKET_BYTES],
    overflow: Option<Vec<u8>>,
}

impl PacketSlot {
    /// 构造空槽位。
    const fn empty() -> Self {
        Self {
            occupied: false,
            seq: 0,
            frame_ms: 0,
            inline_len: 0,
            inline_data: [0u8; MAX_OPUS_PACKET_BYTES],
            overflow: None,
        }
    }

    /// 写入新包；正常 Opus 包直接拷入内联栈阵（0 alloc）。
    fn write(&mut self, seq: i64, frame_ms: u8, payload: &[u8]) {
        self.occupied = true;
        self.seq = seq;
        self.frame_ms = frame_ms.max(1);
        if payload.len() <= MAX_OPUS_PACKET_BYTES {
            self.inline_data[..payload.len()].copy_from_slice(payload);
            self.inline_len = payload.len();
            self.overflow = None;
        } else {
            self.inline_len = 0;
            let buf = self.overflow.get_or_insert_with(Vec::new);
            buf.clear();
            buf.extend_from_slice(payload);
        }
    }

    /// 返回当前载荷字节视图。
    #[inline]
    pub(super) fn payload(&self) -> &[u8] {
        match &self.overflow {
            Some(buf) => buf.as_slice(),
            None => &self.inline_data[..self.inline_len],
        }
    }

    /// 返回包时长（毫秒）。
    #[inline]
    pub(super) const fn frame_ms(&self) -> u8 {
        self.frame_ms
    }

    /// 清空占用标记（保留已分配 `overflow` 容量以便极端情况下复用）。
    #[inline]
    fn clear(&mut self) {
        self.occupied = false;
        self.inline_len = 0;
        if let Some(buf) = &mut self.overflow {
            buf.clear();
        }
    }
}

/// 插入重排环形窗口的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RingInsertResult {
    /// 正常写入空槽位。
    Inserted,
    /// 同序号重复包，已忽略。
    Duplicate,
    /// 窗口已满或槽位冲突且丢弃了某个较远未来包。
    InsertedEvictedFuture,
    /// 新包比当前槽位内较早包更远（超出 64 槽窗口），被直接丢弃。
    DroppedTooFar,
}

/// 固定 64 槽位 O(1) 序号寻址重排窗口。
pub(super) struct ReorderPacketRing {
    slots: Box<[PacketSlot; MAX_REORDER_WINDOW_PACKETS]>,
    count: usize,
    cached_frames: usize,
    sample_rate: usize,
}

impl ReorderPacketRing {
    /// 预分配 64 个槽位。
    pub(super) fn new(sample_rate: u32) -> Self {
        let mut vec = Vec::with_capacity(MAX_REORDER_WINDOW_PACKETS);
        for _ in 0..MAX_REORDER_WINDOW_PACKETS {
            vec.push(PacketSlot::empty());
        }
        let slots = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| Box::new(std::array::from_fn(|_| PacketSlot::empty())));
        Self {
            slots,
            count: 0,
            cached_frames: 0,
            sample_rate: sample_rate.max(8_000) as usize,
        }
    }

    /// 计算序号对应槽位下标（2 次幂掩码，O(1) 无分支）。
    #[inline]
    fn index_for(seq: i64) -> usize {
        ((seq as u64) & REORDER_RING_MASK) as usize
    }

    /// 计算单包对应的每声道帧数。
    #[inline]
    fn frames_for(&self, frame_ms: u8) -> usize {
        (self.sample_rate * usize::from(frame_ms.max(1))) / 1000
    }

    /// 返回窗口是否为空。
    #[inline]
    pub(super) const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// 返回窗口内所有待解码包累计的每声道总帧数（O(1)）。
    #[inline]
    pub(super) const fn total_frames(&self) -> usize {
        self.cached_frames
    }

    /// 清空所有槽位并归零计数。
    pub(super) fn clear(&mut self) {
        for slot in self.slots.iter_mut() {
            slot.clear();
        }
        self.count = 0;
        self.cached_frames = 0;
    }

    /// 丢弃所有序号严格小于 `min_seq` 的旧包。
    pub(super) fn retain_ge(&mut self, min_seq: i64) {
        let sr = self.sample_rate;
        for slot in self.slots.iter_mut() {
            if slot.occupied && slot.seq < min_seq {
                let frames = (sr * usize::from(slot.frame_ms.max(1))) / 1000;
                self.cached_frames = self.cached_frames.saturating_sub(frames);
                self.count = self.count.saturating_sub(1);
                slot.clear();
            }
        }
    }

    /// 返回窗口内最早（序号最小）的有效包序号。
    pub(super) fn earliest_seq(&self) -> Option<i64> {
        let mut best: Option<i64> = None;
        for slot in self.slots.iter() {
            if slot.occupied {
                best = Some(best.map_or(slot.seq, |cur| cur.min(slot.seq)));
            }
        }
        best
    }

    /// 按 O(1) 槽位写入数据包；保证永远不覆盖 `expected_seq`。
    pub(super) fn insert(
        &mut self,
        seq: i64,
        frame_ms: u8,
        payload: &[u8],
        expected_seq: Option<i64>,
    ) -> RingInsertResult {
        let idx = Self::index_for(seq);
        let sr = self.sample_rate;
        let slot = &mut self.slots[idx];
        if slot.occupied {
            if slot.seq == seq {
                return RingInsertResult::Duplicate;
            }
            if Some(slot.seq) == expected_seq || seq > slot.seq {
                return RingInsertResult::DroppedTooFar;
            }
            let old_frames = (sr * usize::from(slot.frame_ms.max(1))) / 1000;
            let new_frames = (sr * usize::from(frame_ms.max(1))) / 1000;
            slot.write(seq, frame_ms, payload);
            self.cached_frames = self
                .cached_frames
                .saturating_sub(old_frames)
                .saturating_add(new_frames);
            return RingInsertResult::InsertedEvictedFuture;
        }
        let new_frames = (sr * usize::from(frame_ms.max(1))) / 1000;
        slot.write(seq, frame_ms, payload);
        self.count += 1;
        self.cached_frames = self.cached_frames.saturating_add(new_frames);
        RingInsertResult::Inserted
    }

    /// 若 `seq` 命中则执行只读借用闭包（零拷贝读取）。
    #[inline]
    pub(super) fn peek_seq(&self, seq: i64) -> Option<(u8, &[u8])> {
        let slot = &self.slots[Self::index_for(seq)];
        (slot.occupied && slot.seq == seq).then(|| (slot.frame_ms(), slot.payload()))
    }

    /// 若 `seq` 命中则弹出该槽位并执行消费闭包（避免额外 payload 拷贝）。
    pub(super) fn take_seq_with<R>(
        &mut self,
        seq: i64,
        f: impl FnOnce(u8, &[u8]) -> R,
    ) -> Option<R> {
        let idx = Self::index_for(seq);
        if !self.slots[idx].occupied || self.slots[idx].seq != seq {
            return None;
        }
        let fm = self.slots[idx].frame_ms;
        let out = f(fm, self.slots[idx].payload());
        self.cached_frames = self.cached_frames.saturating_sub(self.frames_for(fm));
        self.count = self.count.saturating_sub(1);
        self.slots[idx].clear();
        Some(out)
    }
}

/// 预分配 2 次幂定长 `f32` 循环 PCM 队列（替代 `VecDeque<f32>`，支持零搬移交叉淡化裁剪）。
pub(super) struct PcmSampleRing {
    buf: Box<[f32]>,
    mask: usize,
    head: usize,
    len: usize,
}

impl PcmSampleRing {
    /// 创建不小于 `min_samples` 的 2 次幂定长循环队列。
    pub(super) fn with_min_capacity(min_samples: usize) -> Self {
        let cap = min_samples.max(256).next_power_of_two();
        Self {
            buf: vec![0.0_f32; cap].into_boxed_slice(),
            mask: cap - 1,
            head: 0,
            len: 0,
        }
    }

    /// 返回当前已缓存样本数。
    #[inline]
    pub(super) const fn len(&self) -> usize {
        self.len
    }

    /// 返回是否为空。
    #[inline]
    pub(super) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 清空全部缓存样本（O(1)）。
    #[inline]
    pub(super) fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// 将整帧样本切片写入环尾；正常稳态绝不分配，仅在极端超容突发时按 2 倍扩容。
    pub(super) fn extend_from_slice(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let needed = self.len.saturating_add(samples.len());
        if needed > self.buf.len() {
            self.grow_to(needed);
        }
        let cap = self.buf.len();
        let tail = (self.head + self.len) & self.mask;
        let first = samples.len().min(cap - tail);
        self.buf[tail..tail + first].copy_from_slice(&samples[..first]);
        let rest = samples.len() - first;
        if rest > 0 {
            self.buf[..rest].copy_from_slice(&samples[first..]);
        }
        self.len += samples.len();
    }

    /// O(1) 弹出队首单个样本。
    #[inline]
    pub(super) fn pop_front(&mut self) -> Option<f32> {
        if self.len == 0 {
            return None;
        }
        let v = self.buf[self.head];
        self.head = (self.head + 1) & self.mask;
        self.len -= 1;
        Some(v)
    }

    /// 读取相对队首 `offset` 处的样本值（用于交叉淡化原地计算）。
    #[inline]
    pub(super) fn get(&self, offset: usize) -> f32 {
        self.buf[(self.head + offset) & self.mask]
    }

    /// 超限裁剪专用：原地将队首 `A[0..fade]` 与 `B[trim..trim+fade]` 交叉淡化，
    /// 并将 `head` 前进 `trim_frames * ch`，精确净裁掉 `trim_frames` 帧且零堆分配。
    pub(super) fn trim_front_with_crossfade(
        &mut self,
        trim_frames: usize,
        fade_frames: usize,
        channels: usize,
        scratch: &mut [f32],
    ) {
        let denom = (fade_frames + 1) as f32;
        for f in 0..fade_frames {
            let alpha = ((f + 1) as f32) / denom;
            let a_base = f * channels;
            let b_base = (trim_frames + f) * channels;
            for c in 0..channels {
                let sa = self.get(a_base + c);
                let sb = self.get(b_base + c);
                scratch[f * channels + c] = sa * (1.0 - alpha) + sb * alpha;
            }
        }
        let drop_samples = trim_frames * channels;
        self.head = (self.head + drop_samples) & self.mask;
        self.len = self.len.saturating_sub(drop_samples);
        for f in 0..fade_frames {
            for c in 0..channels {
                let idx = (self.head + f * channels + c) & self.mask;
                self.buf[idx] = scratch[f * channels + c];
            }
        }
    }

    /// 极端突发超容时按 2 次幂扩容并保持逻辑顺序连续。
    fn grow_to(&mut self, min_cap: usize) {
        let new_cap = min_cap.next_power_of_two();
        let mut next = vec![0.0_f32; new_cap].into_boxed_slice();
        let old_cap = self.buf.len();
        let first = self.len.min(old_cap - self.head);
        next[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let rest = self.len - first;
        if rest > 0 {
            next[first..first + rest].copy_from_slice(&self.buf[..rest]);
        }
        self.buf = next;
        self.mask = new_cap - 1;
        self.head = 0;
    }
}
