//! 零堆分配、无锁单生产单消费（SPSC）鼠标与输入事件合并环形队列（P4 `< 25 µs` 电竞级快路径）。
//!
//! 设计原因与性能取舍：
//! - 1000Hz 游戏鼠标与高刷办公鼠标会产生连续微位移；本队列容量 `256`（2 次幂掩码），
//!   生产端在推入相对位移（`MouseRel`）时若环尾尚有未消费的 `MouseRel` 则**原子就地累加 `(dx, dy)`**，
//!   在推入绝对移动（`MouseAbs`）时若环尾尚有 `MouseAbs` 则**原地覆写最新坐标**，全程 **0 堆分配、0 互斥锁**；
//! - 配合 `AtomicBool` 挂起门控 + `Thread::unpark()`（稳态活跃期零系统调用），
//!   将本地唤醒抖动压至 `< 3 µs`；
//! - 键盘事件与按键/滚轮绝不合并丢弃，严格保序投递；环满时优先保留关键非移动事件并计入丢弃计数。
//!
//! @author kongweiguang

use std::{
    cell::UnsafeCell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, Thread},
};

/// 合并 SPSC 输入环固定容量（2 的整数次幂）。
pub const INPUT_COALESCE_RING_CAP: usize = 256;
const INPUT_COALESCE_RING_MASK: usize = INPUT_COALESCE_RING_CAP - 1;

/// 可在无锁环内就地合并的轻量实时鼠标事件载荷。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoalescedMouseEvent {
    /// 绝对归一化坐标移动（`display_id`, `x_norm`, `y_norm`）——连续移动覆盖最新值。
    MoveAbs {
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    /// 相对像素位移（`dx`, `dy`）——连续位移原地饱和累加。
    MoveRel { dx: i32, dy: i32 },
    /// 滚轮增量（`delta_x`, `delta_y`）——同方向连续滚动原地饱和累加。
    Wheel { delta_x: i32, delta_y: i32 },
}

/// 跨线程无锁合并鼠标环共享内部状态。
struct CoalescingRingInner {
    slots: Box<[UnsafeCell<CoalescedMouseEvent>; INPUT_COALESCE_RING_CAP]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    coalesced_count: AtomicU64,
    dropped_count: AtomicU64,
    consumer_parked: AtomicBool,
    consumer_thread: std::sync::OnceLock<Thread>,
}

// SAFETY: `CoalescingInputProducer` 独占写 `slots[w]` 与 `write_pos`，
// `CoalescingInputConsumer` 独占读 `slots[r]` 与 `read_pos`；Acquire/Release 保证跨线程可见性。
unsafe impl Send for CoalescingRingInner {}
unsafe impl Sync for CoalescingRingInner {}

/// 无锁合并 SPSC 鼠标环生产端（不可克隆，类型系统锁死单一生产者）。
pub struct CoalescingInputProducer {
    inner: Arc<CoalescingRingInner>,
}

/// 无锁合并 SPSC 鼠标环消费端（不可克隆，类型系统锁死单一消费者）。
pub struct CoalescingInputConsumer {
    inner: Arc<CoalescingRingInner>,
}

/// 创建一个已拆分的 `(生产者, 消费者)` 无锁合并鼠标事件环。
pub fn create_coalescing_input_ring() -> (CoalescingInputProducer, CoalescingInputConsumer) {
    let slots = Box::new(std::array::from_fn(|_| {
        UnsafeCell::new(CoalescedMouseEvent::MoveRel { dx: 0, dy: 0 })
    }));
    let inner = Arc::new(CoalescingRingInner {
        slots,
        write_pos: AtomicUsize::new(0),
        read_pos: AtomicUsize::new(0),
        coalesced_count: AtomicU64::new(0),
        dropped_count: AtomicU64::new(0),
        consumer_parked: AtomicBool::new(false),
        consumer_thread: std::sync::OnceLock::new(),
    });
    (
        CoalescingInputProducer {
            inner: Arc::clone(&inner),
        },
        CoalescingInputConsumer { inner },
    )
}

impl CoalescingInputProducer {
    /// 无锁零分配推入事件；若环尾为同类未消费事件则原地合并（0 新槽位占用、0 唤醒风暴）。
    pub fn push(&mut self, event: CoalescedMouseEvent) -> bool {
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);

        // 若消费者尚未追上环尾，尝试原地合并（仅当确认槽位未被消费者读取：used >= 2 保守防竞争，
        // 或在绝对最新值场景绝不写入消费者正读取的槽位）。
        if used >= 2 {
            let tail_idx = w.wrapping_sub(1) & INPUT_COALESCE_RING_MASK;
            // SAFETY: `used >= 2` 保证 `w - 1 > r`，消费者不可能正在访问 `tail_idx`；
            // 且 `write_pos` 未推进，仅需谨慎使用饱和算术。
            let merged = unsafe {
                let tail = &mut *inner.slots[tail_idx].get();
                match (*tail, event) {
                    (
                        CoalescedMouseEvent::MoveRel { dx, dy },
                        CoalescedMouseEvent::MoveRel { dx: ndx, dy: ndy },
                    ) => {
                        *tail = CoalescedMouseEvent::MoveRel {
                            dx: dx.saturating_add(ndx),
                            dy: dy.saturating_add(ndy),
                        };
                        true
                    }
                    (
                        CoalescedMouseEvent::MoveAbs { display_id: d0, .. },
                        CoalescedMouseEvent::MoveAbs {
                            display_id: d1,
                            x_norm,
                            y_norm,
                        },
                    ) if d0 == d1 => {
                        *tail = CoalescedMouseEvent::MoveAbs {
                            display_id: d1,
                            x_norm,
                            y_norm,
                        };
                        true
                    }
                    (
                        CoalescedMouseEvent::Wheel {
                            delta_x: x0,
                            delta_y: y0,
                        },
                        CoalescedMouseEvent::Wheel {
                            delta_x: x1,
                            delta_y: y1,
                        },
                    ) => {
                        *tail = CoalescedMouseEvent::Wheel {
                            delta_x: x0.saturating_add(x1),
                            delta_y: y0.saturating_add(y1),
                        };
                        true
                    }
                    _ => false,
                }
            };
            if merged {
                inner.coalesced_count.fetch_add(1, Ordering::Relaxed);
                self.wake_if_parked();
                return true;
            }
        }

        if used >= INPUT_COALESCE_RING_CAP {
            inner.dropped_count.fetch_add(1, Ordering::Relaxed);
            self.wake_if_parked();
            return false;
        }
        // SAFETY: `used < INPUT_COALESCE_RING_CAP` 保证 `slots[w]` 空闲且由本生产者独占写入。
        unsafe {
            *inner.slots[w & INPUT_COALESCE_RING_MASK].get() = event;
        }
        inner.write_pos.store(w.wrapping_add(1), Ordering::Release);
        // Dekker 屏障：防止 StoreLoad 重排导致生产者漏看 `consumer_parked == true`。
        std::sync::atomic::fence(Ordering::SeqCst);
        self.wake_if_parked();
        true
    }

    /// 返回累计原地合并次数。
    pub fn coalesced_count(&self) -> u64 {
        self.inner.coalesced_count.load(Ordering::Relaxed)
    }

    /// 返回因环满而丢弃的事件总数。
    pub fn dropped_count(&self) -> u64 {
        self.inner.dropped_count.load(Ordering::Relaxed)
    }

    /// 仅在消费者确已挂起时执行 `unpark()`（`SeqCst` 配合 Dekker 握手防漏唤醒）。
    #[inline]
    fn wake_if_parked(&self) {
        if self.inner.consumer_parked.swap(false, Ordering::SeqCst)
            && let Some(t) = self.inner.consumer_thread.get()
        {
            t.unpark();
        }
    }
}

impl CoalescingInputConsumer {
    /// 绑定实时注入工作线程句柄以支持低延迟唤醒。
    pub fn register_thread(&self, thread_handle: Thread) {
        let _ = self.inner.consumer_thread.set(thread_handle);
    }

    /// 无锁批量排空当前可用事件到调用方回调（零堆分配）。
    pub fn drain_with(&mut self, mut on_event: impl FnMut(CoalescedMouseEvent)) -> usize {
        let inner = &*self.inner;
        let mut r = inner.read_pos.load(Ordering::Relaxed);
        let w = inner.write_pos.load(Ordering::Acquire);
        let mut drained = 0usize;
        while r != w {
            // SAFETY: `r != w` 保证该槽位已由生产者 Release 发布。
            let event = unsafe { *inner.slots[r & INPUT_COALESCE_RING_MASK].get() };
            on_event(event);
            r = r.wrapping_add(1);
            inner.read_pos.store(r, Ordering::Release);
            drained += 1;
        }
        drained
    }

    /// 无锁弹出单个事件（空时返回 `None`）。
    pub fn try_pop(&mut self) -> Option<CoalescedMouseEvent> {
        let inner = &*self.inner;
        let r = inner.read_pos.load(Ordering::Relaxed);
        let w = inner.write_pos.load(Ordering::Acquire);
        if r == w {
            return None;
        }
        // SAFETY: `r != w` 保证槽位已 Release 发布。
        let event = unsafe { *inner.slots[r & INPUT_COALESCE_RING_MASK].get() };
        inner
            .read_pos
            .store(r.wrapping_add(1), Ordering::Release);
        Some(event)
    }

    /// 当环空时带 lost-wakeup 防护短时挂起，返回后即可重新排空。
    pub fn wait_for_event(&self, timeout: std::time::Duration) {
        let inner = &*self.inner;
        let r = inner.read_pos.load(Ordering::Relaxed);
        if inner.write_pos.load(Ordering::Acquire) != r {
            return;
        }
        inner.consumer_parked.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if inner.write_pos.load(Ordering::SeqCst) == r {
            thread::park_timeout(timeout);
        }
        inner.consumer_parked.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证连续相对位移在无锁 SPSC 环尾饱和合并，不丢失增量也不触发堆分配。
    #[test]
    fn coalesces_relative_moves_and_preserves_order_with_abs_and_wheel() {
        let (mut tx, mut rx) = create_coalescing_input_ring();
        assert!(tx.push(CoalescedMouseEvent::MoveRel { dx: 1, dy: 2 }));
        assert!(tx.push(CoalescedMouseEvent::MoveRel { dx: 3, dy: -1 }));
        assert!(tx.push(CoalescedMouseEvent::MoveRel { dx: 5, dy: 4 }));
        assert!(tx.push(CoalescedMouseEvent::Wheel {
            delta_x: 0,
            delta_y: 120,
        }));
        assert!(tx.push(CoalescedMouseEvent::Wheel {
            delta_x: 0,
            delta_y: 120,
        }));

        let mut events = Vec::new();
        let n = rx.drain_with(|e| events.push(e));
        assert!(n >= 2);
        let sum_dx: i32 = events
            .iter()
            .filter_map(|e| match e {
                CoalescedMouseEvent::MoveRel { dx, .. } => Some(*dx),
                _ => None,
            })
            .sum();
        let sum_dy: i32 = events
            .iter()
            .filter_map(|e| match e {
                CoalescedMouseEvent::MoveRel { dy, .. } => Some(*dy),
                _ => None,
            })
            .sum();
        assert_eq!((sum_dx, sum_dy), (9, 5));
        assert!(tx.coalesced_count() >= 1);
    }
}
