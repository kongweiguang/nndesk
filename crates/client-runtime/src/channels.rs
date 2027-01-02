//! 主控端有界异步通道统一容量常量与安全发送辅助（B10：彻底禁止 `unbounded_channel`）。
//!
//! 设计原因与约束：
//! - 网络拥塞、对端卡顿或重连期间，无界通道会将终端按键、窗口控制与重连意图无限积压在堆内存中；
//! - 统一使用显式有界深度 `256` 配合非阻塞 `try_send`，满载时显式返回错误给调用方或按策略丢弃/告警。
//!
//! @author kongweiguang

use tokio::sync::mpsc::{self, error::TrySendError};

/// 远程持久化 PTY 终端出站命令通道固定容量（B10）。
pub const TERMINAL_CMD_CHANNEL_CAPACITY: usize = 256;

/// 单应用远控独立窗口意图（`Intent`）单写者通道固定容量（B10）。
pub const STANDALONE_INTENT_CHANNEL_CAPACITY: usize = 256;

/// 有界发送结果，区分已投递、队列已满与对端已关闭，便于调用方按语义处理背压。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoundedSendOutcome {
    Sent,
    Full,
    Closed,
}

/// 在不阻塞 GUI / 回调线程的前提下尝试向有界 `mpsc::Sender` 投递消息。
pub fn try_send_bounded<T>(tx: &mpsc::Sender<T>, item: T) -> BoundedSendOutcome {
    match tx.try_send(item) {
        Ok(()) => BoundedSendOutcome::Sent,
        Err(TrySendError::Full(_)) => BoundedSendOutcome::Full,
        Err(TrySendError::Closed(_)) => BoundedSendOutcome::Closed,
    }
}
