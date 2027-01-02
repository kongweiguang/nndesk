//! 主控端零跳鼠标直发快路径与零积压最新值合并器（P4 `< 25 µs` 输入热路径）：
//! - 在线缆空闲且存在直连 `IrohPeerTransport` 时，鼠标移动直接在调用线程栈上编码 9–11 字节并调用
//!   非阻塞 `connection().send_datagram(...)` 直达 QUIC 发送队列（0 次 Tokio 任务唤醒、0 把互斥锁）；
//! - 仅在拥塞窗口满、传输暂不可用或合并器仍有积压事件时，无缝回退至原子单槽最新值合并器，
//!   绝对坐标 100% 保留手停落点，相对位移采用 `i32` 饱和累加并按 `i16` 分块零丢失消费；
//! - 点击前显式清空待发陈旧绝对移动，根除旧位移晚于点击包发出导致的光标回跳竞态。
//!
//! @author kongweiguang

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use bytes::Bytes;
use nndesk_transport::IrohPeerTransport;
use tokio::sync::Notify;

/// Plane 1 `MouseMove` 线缆包标签（与 `nndesk_protocol::datagram` 逐比特一致）。
const TAG_MOUSE_MOVE: u8 = 0x01;
/// Plane 1 `MouseRelative` 线缆包标签（与 `nndesk_protocol::datagram` 逐比特一致）。
const TAG_MOUSE_RELATIVE: u8 = 0x02;

/// 鼠标移动直发包固定长度上限（`MouseMove`: 11B，`MouseRelative`: 9B）。
pub const MOUSE_MOVE_WIRE_LEN: usize = 11;
pub const MOUSE_RELATIVE_WIRE_LEN: usize = 9;

/// 经最新值覆写或饱和累加分块后待发往 Plane 1 的单条鼠标移动事件。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoalescedMouseEvent {
    /// 归一化绝对坐标移动（`0..=65535`）。
    Absolute {
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    /// 锁鼠模式下的单块相对像素增量（`i16::MIN..=i16::MAX`）。
    Relative { dx: i16, dy: i16 },
}

/// 在调用线程栈上零中间分配编码 `MouseMove` 或 `MouseRelative` 紧凑大端报文。
///
/// 设计约束：与 `nndesk_protocol::DatagramPacket::encode_into` 严格逐比特对齐，
/// 返回有效字节数（`11` 或 `9`）。
pub fn encode_mouse_datagram_stack(
    event: CoalescedMouseEvent,
    seq: u32,
    buf: &mut [u8; 16],
) -> usize {
    match event {
        CoalescedMouseEvent::Absolute {
            display_id,
            x_norm,
            y_norm,
        } => {
            buf[0] = TAG_MOUSE_MOVE;
            buf[1..5].copy_from_slice(&seq.to_be_bytes());
            buf[5..7].copy_from_slice(&display_id.to_be_bytes());
            buf[7..9].copy_from_slice(&x_norm.to_be_bytes());
            buf[9..11].copy_from_slice(&y_norm.to_be_bytes());
            MOUSE_MOVE_WIRE_LEN
        }
        CoalescedMouseEvent::Relative { dx, dy } => {
            buf[0] = TAG_MOUSE_RELATIVE;
            buf[1..5].copy_from_slice(&seq.to_be_bytes());
            buf[5..7].copy_from_slice(&dx.to_be_bytes());
            buf[7..9].copy_from_slice(&dy.to_be_bytes());
            MOUSE_RELATIVE_WIRE_LEN
        }
    }
}

/// 尝试在调用线程同步非阻塞直发一条鼠标移动 Datagram（P4 零跳快路径）。
///
/// 返回 `true` 表示已直接交由底层 QUIC 连接发送队列，调用方无需再唤醒后台任务；
/// 返回 `false`（连接已关闭、拥塞窗口满或 MTU 超限）时调用方必须回退到 `MouseMoveCoalescer`。
pub fn try_send_mouse_datagram_direct(
    transport: &IrohPeerTransport,
    event: CoalescedMouseEvent,
    seq: u32,
) -> bool {
    let mut stack_buf = [0u8; 16];
    let len = encode_mouse_datagram_stack(event, seq, &mut stack_buf);
    transport
        .connection()
        .send_datagram(Bytes::copy_from_slice(&stack_buf[..len]))
        .is_ok()
}

/// 合并器受互斥锁保护的内部最新值与累加器状态。
#[derive(Debug, Default)]
struct CoalescedMouseState {
    pending_absolute: Option<(u16, u16, u16)>,
    acc_dx: i32,
    acc_dy: i32,
    closed: bool,
}

impl CoalescedMouseState {
    /// 按“最新绝对位置优先，其次按 `i16` 边界分块切分相对增量”的确定性顺序取出下一条待发事件。
    fn pop_next(&mut self) -> Option<CoalescedMouseEvent> {
        if let Some((display_id, x_norm, y_norm)) = self.pending_absolute.take() {
            return Some(CoalescedMouseEvent::Absolute {
                display_id,
                x_norm,
                y_norm,
            });
        }
        if self.acc_dx != 0 || self.acc_dy != 0 {
            let chunk_dx = self.acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let chunk_dy = self.acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            self.acc_dx -= i32::from(chunk_dx);
            self.acc_dy -= i32::from(chunk_dy);
            return Some(CoalescedMouseEvent::Relative {
                dx: chunk_dx,
                dy: chunk_dy,
            });
        }
        None
    }

    fn is_empty(&self) -> bool {
        self.pending_absolute.is_none() && self.acc_dx == 0 && self.acc_dy == 0
    }
}

/// 线程安全、零排队积压的鼠标移动最新值合并器（附无锁 `has_pending` 快判标志，稳态直发零加锁）。
pub struct MouseMoveCoalescer {
    state: Mutex<CoalescedMouseState>,
    has_pending: AtomicBool,
    closed: AtomicBool,
    direct_seq: AtomicU32,
    notify: Notify,
}

impl Default for MouseMoveCoalescer {
    /// 创建初始为空且处于开启态的鼠标移动合并器。
    fn default() -> Self {
        Self::new()
    }
}

impl MouseMoveCoalescer {
    /// 构造零积压鼠标移动最新值合并器。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CoalescedMouseState::default()),
            has_pending: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            direct_seq: AtomicU32::new(1),
            notify: Notify::new(),
        }
    }

    /// 优先尝试零跳非阻塞直发；若存在待排空积压或底层返回拥塞/错误，则自动退回单槽合并器。
    ///
    /// 并发不变量：仅在 `has_pending == false` 时尝试直发，确保积压未清零前不会出现乱序超车。
    pub fn send_or_coalesce_absolute(
        &self,
        transport: Option<&IrohPeerTransport>,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> bool {
        if !self.closed.load(Ordering::Acquire)
            && !self.has_pending.load(Ordering::Acquire)
            && let Some(iroh) = transport
        {
            let seq = self.direct_seq.fetch_add(1, Ordering::Relaxed);
            let event = CoalescedMouseEvent::Absolute {
                display_id,
                x_norm,
                y_norm,
            };
            if try_send_mouse_datagram_direct(iroh, event, seq) {
                return true;
            }
        }
        self.push_absolute(display_id, x_norm, y_norm);
        false
    }

    /// 相对鼠标位移零跳直发；零增量静默跳过，拥塞或积压时回退 `i32` 饱和累加合并器。
    pub fn send_or_coalesce_relative(
        &self,
        transport: Option<&IrohPeerTransport>,
        dx: i16,
        dy: i16,
    ) -> bool {
        if dx == 0 && dy == 0 {
            return true;
        }
        if !self.closed.load(Ordering::Acquire)
            && !self.has_pending.load(Ordering::Acquire)
            && let Some(iroh) = transport
        {
            let seq = self.direct_seq.fetch_add(1, Ordering::Relaxed);
            let event = CoalescedMouseEvent::Relative { dx, dy };
            if try_send_mouse_datagram_direct(iroh, event, seq) {
                return true;
            }
        }
        self.push_relative(dx, dy);
        false
    }

    /// 覆写待发送的最新归一化绝对坐标并唤醒发送协程。
    pub fn push_absolute(&self, display_id: u16, x_norm: u16, y_norm: u16) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.pending_absolute = Some((display_id, x_norm, y_norm));
            self.has_pending.store(true, Ordering::Release);
        }
        self.notify.notify_one();
    }

    /// 将相对鼠标位移饱和累加至 `i32` 累加器并唤醒发送协程（零增量静默跳过）。
    pub fn push_relative(&self, dx: i16, dy: i16) {
        if dx == 0 && dy == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.acc_dx = guard.acc_dx.saturating_add(i32::from(dx));
            guard.acc_dy = guard.acc_dy.saturating_add(i32::from(dy));
            self.has_pending.store(true, Ordering::Release);
        }
        self.notify.notify_one();
    }

    /// 清空尚未发出的待发绝对坐标移动（不影响锁鼠相对位移累加器）。
    pub fn clear_pending_absolute(&self) {
        if !self.has_pending.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_absolute = None;
        self.has_pending.store(!guard.is_empty(), Ordering::Release);
    }

    /// 清空尚未发出的相对位移累加器（用于退出锁鼠模式切回绝对坐标前）。
    pub fn clear_pending_relative(&self) {
        if !self.has_pending.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.acc_dx = 0;
        guard.acc_dy = 0;
        self.has_pending.store(!guard.is_empty(), Ordering::Release);
    }

    /// 非阻塞同步弹出下一条合并后的鼠标事件。
    pub fn try_pop(&self) -> Option<CoalescedMouseEvent> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let next = guard.pop_next();
        self.has_pending.store(!guard.is_empty(), Ordering::Release);
        next
    }

    /// 异步等待并取出下一条合并后的鼠标事件；调用 `close()` 后立即返回 `None`。
    pub async fn recv(&self) -> Option<CoalescedMouseEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(event) = guard.pop_next() {
                    self.has_pending.store(!guard.is_empty(), Ordering::Release);
                    return Some(event);
                }
                self.has_pending.store(false, Ordering::Release);
                if guard.closed {
                    return None;
                }
            }

            notified.await;
        }
    }

    /// 关闭合并器并唤醒后台发送任务优雅退出。
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.pending_absolute = None;
            guard.acc_dx = 0;
            guard.acc_dy = 0;
            self.has_pending.store(false, Ordering::Release);
        }
        self.notify.notify_waiters();
    }
}
