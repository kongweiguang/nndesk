//! 单应用窗口待确认激活目标的替换、回滚、代次退休与超时回退逻辑。
//! @author kongweiguang

use super::{ActivationTransition, Actor, Status, state};
use nndesk_domain::SessionId;
use nndesk_ui::AppWindowControlState;
use std::collections::BTreeMap;

impl Actor {
    /// 激活意图绑定当前连接内的窗口与代次，超时后仅释放 UI 激活态而不拆流。
    pub(super) fn pending_activation_matches(
        &self,
        shell: SessionId,
        window_id: u64,
        generation: u64,
    ) -> bool {
        self.pending_activation.as_ref().is_some_and(|pending| {
            pending.shell == shell
                && pending.window_id == window_id
                && pending.generation == generation
                && std::time::Instant::now() < pending.deadline
        })
    }

    /// 原子地替换唯一待确认激活：先把旧壳的 Activating 退回 Background，再优化发布新目标。
    pub(super) fn begin_pending_activation(
        &mut self,
        shell: SessionId,
        window_id: u64,
        generation: u64,
    ) -> ActivationTransition {
        let previous = self.pending_activation;
        let mut previous_controls = BTreeMap::new();
        let mut changed = Vec::new();
        if let Some(old) = previous {
            let replaced =
                old.shell != shell || old.window_id != window_id || old.generation != generation;
            if replaced && let Some(state) = self.windows.get_mut(&old.shell) {
                previous_controls.insert(old.shell, state.snapshot.control_state);
                if state.snapshot.control_state == AppWindowControlState::Activating {
                    state.snapshot.control_state = AppWindowControlState::Background;
                    changed.push(old.shell);
                }
            }
        }
        if let Some(state) = self.windows.get_mut(&shell) {
            previous_controls
                .entry(shell)
                .or_insert(state.snapshot.control_state);
            if state.snapshot.status == Status::Streaming
                && state.snapshot.window_id == window_id
                && state.snapshot.generation == generation
            {
                state.snapshot.control_state = AppWindowControlState::Activating;
                changed.push(shell);
            }
        }
        self.pending_activation = Some(state::PendingActivation {
            shell,
            window_id,
            generation,
            deadline: std::time::Instant::now() + state::ACTIVATION_FALLBACK_TIMEOUT,
        });
        let mut published = Vec::new();
        for shell in changed {
            if !published.contains(&shell) {
                published.push(shell);
                self.publish(shell);
            }
        }
        ActivationTransition {
            previous,
            previous_controls,
        }
    }

    /// 控制命令写入失败时回滚待确认目标与受影响壳的控制态，并发布恢复后的快照。
    pub(super) fn rollback_pending_activation(&mut self, transition: ActivationTransition) {
        self.pending_activation = transition.previous;
        let mut changed = Vec::new();
        for (shell, control) in transition.previous_controls {
            if let Some(state) = self.windows.get_mut(&shell) {
                state.snapshot.control_state = control;
                changed.push(shell);
            }
        }
        for shell in changed {
            self.publish(shell);
        }
    }

    /// 壳被摘除或重试时清掉其待确认激活，避免超时回调影响新绑定。
    pub(super) fn retire_pending_for_shell(&mut self, shell: SessionId) {
        if self
            .pending_activation
            .is_some_and(|pending| pending.shell == shell)
        {
            self.pending_activation = None;
        }
    }

    /// 仅清除与指定目标和代次完全一致的待确认激活，供暂停或聚焦确认使用。
    pub(super) fn clear_pending_target(
        &mut self,
        shell: SessionId,
        window_id: u64,
        generation: u64,
    ) {
        if self.pending_activation.is_some_and(|pending| {
            pending.shell == shell
                && pending.window_id == window_id
                && pending.generation == generation
        }) {
            self.pending_activation = None;
        }
    }

    /// 目录出现同窗更高代次或窗口切换时退休旧待确认目标，防止旧代次超时污染新画面。
    pub(super) fn retire_pending_generation(
        &mut self,
        shell: SessionId,
        window_id: u64,
        generation: u64,
    ) {
        if self.pending_activation.is_some_and(|pending| {
            pending.shell == shell
                && (pending.window_id != window_id || generation > pending.generation)
        }) {
            self.pending_activation = None;
            if let Some(state) = self.windows.get_mut(&shell)
                && state.snapshot.generation == generation
                && state.snapshot.control_state == AppWindowControlState::Activating
            {
                state.snapshot.control_state = AppWindowControlState::Background;
            }
        }
    }

    /// 轮询本地激活回退时限，消息丢失或旧宿主未回目录时也能退出 Activating。
    pub(super) fn expire_activation(&mut self, now: std::time::Instant) -> bool {
        let Some((shell, window_id, generation)) = self
            .pending_activation
            .as_ref()
            .filter(|pending| now >= pending.deadline)
            .map(|pending| (pending.shell, pending.window_id, pending.generation))
        else {
            return false;
        };
        self.pending_activation = None;
        let changed = self.windows.get_mut(&shell).is_some_and(|state| {
            state.snapshot.generation == generation
                && window_id == state.snapshot.window_id
                && state::expire_activation_control(&mut state.snapshot, generation)
        });
        if changed {
            self.publish(shell);
        }
        changed
    }
}
