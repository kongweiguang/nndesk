//! GPUI 主线程窗口句柄注册表与异步开窗令牌管理。
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui_kit::{AnyWindowHandle, WeakEntity};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{FileTransferView, MainConsoleView, RemoteSessionView, TerminalView};

use super::standalone;

/// 主控制台异步打开期间排队的视图动作回调类型。
pub(crate) type PendingConsoleAction =
    Box<dyn FnOnce(&mut MainConsoleView, &mut gpui_kit::Context<MainConsoleView>)>;

/// GPUI 主线程窗口句柄注册表（支持主会话窗、单连接拆出的副屏窗、文件传输窗与持久化远程终端窗）。
///
/// GPUI 0.3.0 / `gpui-kit 1.2.0` 的 `open_window` 为异步任务，因此额外追踪各类在途打开态与
/// 待主控制台就绪后执行的动作队列，避免并发命令重复创建窗口或静默丢失动作；
/// 主/副屏会话使用单调递增打开令牌区分连续「打开 → 关闭 → 重开」，彻底消除异步完成时的 ABA 竞态。
#[derive(Default)]
pub(crate) struct WindowRegistry {
    pub(crate) console: Option<(AnyWindowHandle, WeakEntity<MainConsoleView>)>,
    pub(crate) console_opening: bool,
    pub(crate) pending_console_actions: Vec<PendingConsoleAction>,
    pub(crate) next_open_token: u64,
    pub(crate) sessions: HashMap<SessionId, (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) opening_sessions: HashMap<SessionId, u64>,
    pub(crate) secondary_sessions:
        HashMap<(SessionId, u16), (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) opening_secondary_sessions: HashMap<(SessionId, u16), u64>,
    pub(crate) file_transfer_windows:
        HashMap<DeviceId, (AnyWindowHandle, WeakEntity<FileTransferView>)>,
    pub(crate) opening_file_transfers: HashSet<DeviceId>,
    pub(crate) terminal_windows: HashMap<DeviceId, (AnyWindowHandle, WeakEntity<TerminalView>)>,
    pub(crate) opening_terminals: HashSet<DeviceId>,
    pub(crate) standalone_windows: HashMap<SessionId, standalone::StandaloneWindow>,
    pub(crate) opening_standalone_windows: HashMap<SessionId, standalone::PendingStandalone>,
    pub(crate) was_controlled: Rc<Cell<bool>>,
}

impl WindowRegistry {
    /// 分配单调递增的异步开窗令牌，用于消除同一键在「关闭后立即重开」场景下的 ABA 误销。
    fn alloc_open_token(&mut self) -> u64 {
        self.next_open_token = self.next_open_token.wrapping_add(1).max(1);
        self.next_open_token
    }

    /// 尝试登记主会话异步开窗；若同 `session_id` 已在途则返回 `None` 去重。
    pub(crate) fn begin_session_open(&mut self, session_id: SessionId) -> Option<u64> {
        if self.opening_sessions.contains_key(&session_id) {
            return None;
        }
        let token = self.alloc_open_token();
        self.opening_sessions.insert(session_id, token);
        Some(token)
    }

    /// 仅当在途令牌与当前登记值完全一致时消费并返回 `true`，防止已取消的旧任务误拔新请求令牌。
    pub(crate) fn finish_session_open(&mut self, session_id: SessionId, token: u64) -> bool {
        if self.opening_sessions.get(&session_id) == Some(&token) {
            self.opening_sessions.remove(&session_id);
            true
        } else {
            false
        }
    }

    /// 取消指定会话在途的主窗与全部副屏开窗请求。
    pub(crate) fn cancel_session_open(&mut self, session_id: SessionId) {
        self.opening_sessions.remove(&session_id);
        self.cancel_secondary_opens_for_session(session_id);
    }

    /// 尝试登记独立副屏异步开窗；若同 `(session_id, display_id)` 已在途则返回 `None` 去重。
    pub(crate) fn begin_secondary_session_open(
        &mut self,
        session_id: SessionId,
        display_id: u16,
    ) -> Option<u64> {
        let key = (session_id, display_id);
        if self.opening_secondary_sessions.contains_key(&key) {
            return None;
        }
        let token = self.alloc_open_token();
        self.opening_secondary_sessions.insert(key, token);
        Some(token)
    }

    /// 仅当在途副屏令牌与当前登记值一致时消费并返回 `true`，防止旧开窗回包误杀新副屏窗。
    pub(crate) fn finish_secondary_session_open(
        &mut self,
        session_id: SessionId,
        display_id: u16,
        token: u64,
    ) -> bool {
        let key = (session_id, display_id);
        if self.opening_secondary_sessions.get(&key) == Some(&token) {
            self.opening_secondary_sessions.remove(&key);
            true
        } else {
            false
        }
    }

    /// 取消指定独立副屏的在途开窗请求。
    pub(crate) fn cancel_secondary_session_open(&mut self, session_id: SessionId, display_id: u16) {
        self.opening_secondary_sessions
            .remove(&(session_id, display_id));
    }

    /// 取消某主会话下全部在途独立副屏开窗请求，防止主窗关闭后残留孤儿副屏窗。
    pub(crate) fn cancel_secondary_opens_for_session(&mut self, session_id: SessionId) {
        self.opening_secondary_sessions
            .retain(|(sid, _), _| *sid != session_id);
    }
}
