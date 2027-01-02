//! 主控端零跳鼠标直发快路径与零积压最新值合并器（P4 `< 25 µs` 输入热路径）：
//! - 在线缆空闲且存在直连 `IrohPeerTransport` 时，鼠标移动直接在调用线程栈上编码 9–11 字节并调用
//!   非阻塞 `connection().send_datagram(...)` 直达 QUIC 发送队列（0 次 Tokio 任务唤醒、0 把互斥锁）；
//! - 与编排器共享同一个单调 `seq` 计数器（由调用方传入），并通过 `DrainGuard`（`in_flight` 标志）
//!   严格禁止在排空协程尚未发送完成事件 N 前直发事件 N+1，彻底消除超车乱序与序号碰撞；
//! - 仅在拥塞窗口满、传输暂不可用或存在待排空/在途事件时，无缝回退至单槽最新值合并器。
//!
//! @author kongweiguang

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use bytes::Bytes;
use nndesk_net::IrohPeerTransport;
use tokio::sync::Notify;

/// Plane 1 `MouseMove` 线缆包标签（与 `nndesk_proto::protocol::datagram` 逐比特一致）。
const TAG_MOUSE_MOVE: u8 = 0x01;
/// Plane 1 `MouseRelative` 线缆包标签（与 `nndesk_proto::protocol::datagram` 逐比特一致）。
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
/// 设计约束：与 `nndesk_proto::DatagramPacket::encode_into` 严格逐比特对齐，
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

/// 排空在途 RAII 守卫：持有期间 `in_flight = true`，阻止直发快路径超车尚未发完的回退事件。
pub struct MouseDrainGuard<'a> {
    coalescer: &'a MouseMoveCoalescer,
}

impl Drop for MouseDrainGuard<'_> {
    fn drop(&mut self) {
        self.coalescer.in_flight.store(false, Ordering::SeqCst);
    }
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

/// 线程安全、零排队积压的鼠标移动最新值合并器（附无锁 `has_pending` + `in_flight` 防超车门禁）。
pub struct MouseMoveCoalescer {
    state: Mutex<CoalescedMouseState>,
    has_pending: AtomicBool,
    in_flight: AtomicBool,
    closed: AtomicBool,
    notify: Notify,
}

impl Default for MouseMoveCoalescer {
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
            in_flight: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    /// 判断当前是否允许走零跳直发快路径（未关闭、无积压且无排空在途事件）。
    pub fn can_send_direct(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
            && !self.in_flight.load(Ordering::SeqCst)
            && !self.has_pending.load(Ordering::SeqCst)
    }

    /// 优先尝试零跳非阻塞直发（使用调用方传入的共享单调 `seq`）；拥塞、积压或在途时回退合并器。
    pub fn send_or_coalesce_absolute(
        &self,
        transport: Option<&IrohPeerTransport>,
        seq: u32,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> bool {
        if self.can_send_direct()
            && let Some(iroh) = transport
        {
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

    /// 相对鼠标位移零跳直发（使用调用方传入的共享单调 `seq`）；零增量跳过，拥塞或在途时饱和累加。
    pub fn send_or_coalesce_relative(
        &self,
        transport: Option<&IrohPeerTransport>,
        seq: u32,
        dx: i16,
        dy: i16,
    ) -> bool {
        if dx == 0 && dy == 0 {
            return true;
        }
        if self.can_send_direct()
            && let Some(iroh) = transport
        {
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
            self.has_pending.store(true, Ordering::SeqCst);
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
            self.has_pending.store(true, Ordering::SeqCst);
        }
        self.notify.notify_one();
    }

    /// 清空尚未发出的待发绝对坐标移动（不影响锁鼠相对位移累加器）。
    pub fn clear_pending_absolute(&self) {
        if !self.has_pending.load(Ordering::SeqCst) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_absolute = None;
        self.has_pending.store(!guard.is_empty(), Ordering::SeqCst);
    }

    /// 清空尚未发出的相对位移累加器（用于退出锁鼠模式切回绝对坐标前）。
    pub fn clear_pending_relative(&self) {
        if !self.has_pending.load(Ordering::SeqCst) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.acc_dx = 0;
        guard.acc_dy = 0;
        self.has_pending.store(!guard.is_empty(), Ordering::SeqCst);
    }

    /// 非阻塞同步弹出下一条合并后的鼠标事件（不持有在途守卫，供纯队列单测使用）。
    pub fn try_pop(&self) -> Option<CoalescedMouseEvent> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let next = guard.pop_next();
        self.has_pending.store(!guard.is_empty(), Ordering::SeqCst);
        next
    }

    /// 非阻塞弹出下一条事件并持有 `MouseDrainGuard`，确保发送完成前直发路径不会超车。
    pub fn try_pop_guarded(&self) -> Option<(CoalescedMouseEvent, MouseDrainGuard<'_>)> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let next = guard.pop_next()?;
        // 并发不变量：必须先置 `in_flight = true`，再更新 `has_pending`，防止双 `false` 窗口。
        self.in_flight.store(true, Ordering::SeqCst);
        self.has_pending.store(!guard.is_empty(), Ordering::SeqCst);
        Some((next, MouseDrainGuard { coalescer: self }))
    }

    /// 异步等待并取出下一条事件及 `MouseDrainGuard`；调用 `close()` 后立即返回 `None`。
    pub async fn recv_guarded(&self) -> Option<(CoalescedMouseEvent, MouseDrainGuard<'_>)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(event) = guard.pop_next() {
                    self.in_flight.store(true, Ordering::SeqCst);
                    self.has_pending.store(!guard.is_empty(), Ordering::SeqCst);
                    return Some((event, MouseDrainGuard { coalescer: self }));
                }
                self.has_pending.store(false, Ordering::SeqCst);
                if guard.closed {
                    return None;
                }
            }

            notified.await;
        }
    }

    /// 异步等待并取出下一条合并后的鼠标事件（兼容无守卫调用方）。
    pub async fn recv(&self) -> Option<CoalescedMouseEvent> {
        self.recv_guarded().await.map(|(event, _guard)| event)
    }

    /// 关闭合并器并唤醒后台发送任务优雅退出。
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.pending_absolute = None;
            guard.acc_dx = 0;
            guard.acc_dy = 0;
            self.has_pending.store(false, Ordering::SeqCst);
        }
        self.notify.notify_waiters();
    }
}
