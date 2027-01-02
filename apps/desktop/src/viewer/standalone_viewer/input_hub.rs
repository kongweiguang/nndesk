//! 单应用窗口高频输入合并槽、可靠生命周期兜底队列与防卡键释放锁存器（P2-1）。
//!
//! 设计原因与不变量：
//! - `Pointer`（悬停/移动）与 `Wheel`（滚轮）按 `shell_id` 进入独立最新值覆盖/饱和累加槽，
//!   永不挤占可靠控制/按键通道，避免高频鼠标事件导致 `Detach`/`Cancel`/`Key Released` 丢失；
//! - `Detach`/`Cancel`/`Reconnect`/`Relaunch`/`Select`/`Resize(commit: true)` 优先走主队列保持原序，
//!   仅在主队列满（`TrySendError::Full`）时落入按 `shell_id` 严格有界的 `lifecycle` 表并唤醒单写者，
//!   绝不使用无界通道；
//! - 任一 `Key/Button Released` 或 `ReleaseAllModifiers` 遇到队满时置位每壳 `AtomicBool` 锁存标志
//!   `release_all_needed`，确保远端按键永不卡死；窗口一旦标记关闭即清除全部残留输入并禁止复活。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_proto::{NormalizedCoord, RemoteAppWindowCommand, SessionId};
use nndesk_ui::AppWindowInputEvent;
use tokio::sync::Notify;

use super::bridge::{InputContinuity, Intent, Ticket};

/// 单壳最新指针位置覆盖槽。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoalescedPointer {
    pub ticket: Option<Ticket>,
    pub continuity: Option<InputContinuity>,
    pub pos: NormalizedCoord,
}

/// 单壳滚轮饱和累加合并槽（仅在相同绑定与精度模式下合并增量）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoalescedWheel {
    pub ticket: Option<Ticket>,
    pub continuity: Option<InputContinuity>,
    pub pos: NormalizedCoord,
    pub delta_x: i16,
    pub delta_y: i16,
    pub high_resolution: bool,
}

/// 窗口关闭意图类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseKind {
    Cancel,
    Detach,
}

#[derive(Default)]
struct PendingLifecycle {
    close: Option<CloseKind>,
    reconnect: bool,
    relaunch: bool,
    select: Option<(Option<u64>, u64)>,
    committed_resize: Option<(Option<Ticket>, u32, u32)>,
}

struct ShellInputSlot {
    pointer: Mutex<Option<CoalescedPointer>>,
    wheel: Mutex<Option<CoalescedWheel>>,
    release_all_needed: AtomicBool,
    release_target: Mutex<Option<(Option<Ticket>, Option<InputContinuity>)>>,
}

impl Default for ShellInputSlot {
    fn default() -> Self {
        Self {
            pointer: Mutex::new(None),
            wheel: Mutex::new(None),
            release_all_needed: AtomicBool::new(false),
            release_target: Mutex::new(None),
        }
    }
}

/// 每个单应用设备 `Session` 共享的严格有界输入合并与生命周期保底中心。
#[derive(Default)]
pub(crate) struct StandaloneInputHub {
    slots: Mutex<HashMap<SessionId, Arc<ShellInputSlot>>>,
    lifecycle: Mutex<BTreeMap<SessionId, PendingLifecycle>>,
    /// 仅由关闭/取消/释放锁存/生命周期兜底触发（高优先级，永不被高频移动淹没）。
    urgent_notify: Notify,
    /// 仅由高频 `Pointer`/`Wheel` 触发（最低优先级，杜绝 `biased;` 饥饿可靠控制与按键）。
    coalesced_notify: Notify,
}

impl StandaloneInputHub {
    /// 获取高优先级紧急/生命周期唤醒通知句柄。
    pub(crate) fn urgent_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.urgent_notify.notified()
    }

    /// 获取低优先级合并鼠标/滚轮唤醒通知句柄。
    pub(crate) fn coalesced_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.coalesced_notify.notified()
    }

    /// 取得或初始化指定壳的高频输入槽；若该壳已被标记待关闭则返回 `None`。
    fn slot_if_open(&self, shell: SessionId) -> Option<Arc<ShellInputSlot>> {
        if self
            .lifecycle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&shell)
            .is_some_and(|pending| pending.close.is_some())
        {
            return None;
        }
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        Some(Arc::clone(slots.entry(shell).or_default()))
    }

    /// 覆盖写入指定壳的最新指针移动位置（永不阻塞主队列）。
    pub(crate) fn push_pointer(
        &self,
        shell: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        pos: NormalizedCoord,
    ) {
        let Some(slot) = self.slot_if_open(shell) else {
            return;
        };
        *slot.pointer.lock().unwrap_or_else(|p| p.into_inner()) = Some(CoalescedPointer {
            ticket,
            continuity,
            pos,
        });
        self.coalesced_notify.notify_one();
    }

    /// 饱和累加同绑定滚轮增量（永不阻塞主队列）。
    pub(crate) fn push_wheel(&self, shell: SessionId, incoming: CoalescedWheel) {
        let Some(slot) = self.slot_if_open(shell) else {
            return;
        };
        {
            let mut guard = slot.wheel.lock().unwrap_or_else(|p| p.into_inner());
            *guard = match *guard {
                Some(prev)
                    if prev.ticket == incoming.ticket
                        && prev.continuity == incoming.continuity
                        && prev.high_resolution == incoming.high_resolution =>
                {
                    Some(CoalescedWheel {
                        pos: incoming.pos,
                        delta_x: prev.delta_x.saturating_add(incoming.delta_x),
                        delta_y: prev.delta_y.saturating_add(incoming.delta_y),
                        ..incoming
                    })
                }
                _ => Some(incoming),
            };
        }
        self.coalesced_notify.notify_one();
    }

    /// 当按键/按钮释放或全释放屏障遭遇队满时，原子锁存 `release_all_needed` 防止远端卡键。
    pub(crate) fn latch_release_all(
        &self,
        shell: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
    ) {
        let Some(slot) = self.slot_if_open(shell) else {
            return;
        };
        *slot
            .release_target
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((ticket, continuity));
        slot.release_all_needed.store(true, Ordering::Release);
        self.urgent_notify.notify_one();
    }

    /// 兜底登记窗口关闭/取消意图：立即压制同壳其它待发生命周期与高频输入，防止复活或泄漏。
    pub(crate) fn enqueue_close(&self, shell: SessionId, kind: CloseKind) {
        {
            let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            let entry = lifecycle.entry(shell).or_default();
            entry.close = Some(kind);
            entry.reconnect = false;
            entry.relaunch = false;
            entry.select = None;
            entry.committed_resize = None;
        }
        self.slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&shell);
        self.urgent_notify.notify_one();
    }

    /// 兜底登记显式重连意图（若该壳已标记关闭则忽略）。
    pub(crate) fn enqueue_reconnect(&self, shell: SessionId) {
        let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        let entry = lifecycle.entry(shell).or_default();
        if entry.close.is_none() {
            entry.reconnect = true;
            drop(lifecycle);
            self.urgent_notify.notify_one();
        }
    }

    /// 兜底登记显式重新打开意图（若该壳已标记关闭则忽略）。
    pub(crate) fn enqueue_relaunch(&self, shell: SessionId) {
        let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        let entry = lifecycle.entry(shell).or_default();
        if entry.close.is_none() {
            entry.relaunch = true;
            drop(lifecycle);
            self.urgent_notify.notify_one();
        }
    }

    /// 兜底登记候选选窗意图（保留最新一次用户选择，已标记关闭则忽略）。
    pub(crate) fn enqueue_select(
        &self,
        shell: SessionId,
        candidate_request: Option<u64>,
        window_id: u64,
    ) {
        let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        let entry = lifecycle.entry(shell).or_default();
        if entry.close.is_none() {
            entry.select = Some((candidate_request, window_id));
            drop(lifecycle);
            self.urgent_notify.notify_one();
        }
    }

    /// 兜底登记已提交窗口尺寸（`commit: true`），覆盖同壳未消费旧提交尺寸。
    pub(crate) fn enqueue_committed_resize(
        &self,
        shell: SessionId,
        ticket: Option<Ticket>,
        width: u32,
        height: u32,
    ) {
        let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        let entry = lifecycle.entry(shell).or_default();
        if entry.close.is_none() {
            entry.committed_resize = Some((ticket, width, height));
            drop(lifecycle);
            self.urgent_notify.notify_one();
        }
    }

    /// 彻底移除已关闭壳的高频输入槽与兜底生命周期记录。
    pub(crate) fn remove_shell(&self, shell: SessionId) {
        self.slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&shell);
        self.lifecycle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&shell);
    }

    /// 按严格安全优先级取出待处理高优先级项：关闭/取消 > 锁存全释放 > 重连/重开/选窗/提交尺寸。
    pub(crate) fn drain_urgent(&self) -> Vec<Intent> {
        let mut out = Vec::new();
        let pending = {
            let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *lifecycle)
        };
        let mut deferred = Vec::new();
        for (shell, item) in pending {
            match item.close {
                Some(CloseKind::Cancel) => {
                    self.slots
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&shell);
                    out.push(Intent::Cancel(shell));
                }
                Some(CloseKind::Detach) => {
                    self.slots
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&shell);
                    out.push(Intent::Detach(shell));
                }
                None => deferred.push((shell, item)),
            }
        }
        let slots: Vec<(SessionId, Arc<ShellInputSlot>)> = self
            .slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(k, v)| (*k, Arc::clone(v)))
            .collect();
        for (shell, slot) in slots {
            if slot.release_all_needed.swap(false, Ordering::AcqRel) {
                let (ticket, continuity) = slot
                    .release_target
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                    .unwrap_or((None, None));
                out.push(Intent::Input {
                    shell,
                    ticket,
                    continuity,
                    event: AppWindowInputEvent::ReleaseAllModifiers,
                    pre_paste: false,
                });
            }
        }
        for (shell, item) in deferred {
            if item.reconnect {
                out.push(Intent::Reconnect(shell));
            }
            if item.relaunch {
                out.push(Intent::Relaunch(shell));
            }
            if let Some((req, window_id)) = item.select {
                out.push(Intent::Select(shell, req, window_id));
            }
            if let Some((ticket, width, height)) = item.committed_resize {
                out.push(Intent::Command(
                    shell,
                    ticket,
                    RemoteAppWindowCommand::Resize {
                        width,
                        height,
                        commit: true,
                    },
                ));
            }
        }
        out
    }

    /// 取出全部存活壳待合并刷出的 `Pointer` 与 `Wheel` 输入意图。
    pub(crate) fn drain_coalesced(&self) -> Vec<Intent> {
        let slots: Vec<(SessionId, Arc<ShellInputSlot>)> = self
            .slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(k, v)| (*k, Arc::clone(v)))
            .collect();
        let mut out = Vec::new();
        for (shell, slot) in slots {
            if let Some(ptr) = slot
                .pointer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                out.push(Intent::Input {
                    shell,
                    ticket: ptr.ticket,
                    continuity: ptr.continuity,
                    event: AppWindowInputEvent::Pointer { pos: ptr.pos },
                    pre_paste: false,
                });
            }
            if let Some(wh) = slot.wheel.lock().unwrap_or_else(|p| p.into_inner()).take() {
                out.push(Intent::Input {
                    shell,
                    ticket: wh.ticket,
                    continuity: wh.continuity,
                    event: AppWindowInputEvent::Wheel {
                        pos: wh.pos,
                        delta_x: wh.delta_x,
                        delta_y: wh.delta_y,
                        high_resolution: wh.high_resolution,
                    },
                    pre_paste: false,
                });
            }
        }
        out
    }
}

/// 判定某单应用输入事件是否属于释放类（遭遇队满时必须锁存 `release_all_needed` 防止卡键）。
pub(crate) fn is_release_input(event: &AppWindowInputEvent) -> bool {
    matches!(
        event,
        AppWindowInputEvent::ReleaseAllModifiers
            | AppWindowInputEvent::Key {
                state: nndesk_proto::KeyState::Released,
                ..
            }
            | AppWindowInputEvent::Button {
                state: nndesk_proto::KeyState::Released,
                ..
            }
    )
}
