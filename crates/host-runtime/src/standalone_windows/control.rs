//! 单应用窗口会话控制队列、桌面屏障、持键对账与异步激活协调（`standalone_windows` 子模块）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Instant};

use nndesk_application::DiscoveredWindow as Window;
use nndesk_media::input::win_window_input::{
    WindowInputOutcome, WindowInputRebind, held_window_input, rebind_window_input,
    release_window_input, release_window_input_for_window,
};
use nndesk_protocol::AppWindowPauseReason as Pause;

use super::{
    HeldBindingAction, Message, PENDING_CONTROL_LIMIT, Session, activation,
    activation_catalog_fallback, coalesce_pending_control, desktop, held_binding_action,
    release_input_then_cleanup, remember_resume_window,
};

impl Session {
    /// 统一撤销入口记录结构化原因，诊断可区分瞬时缺失、队列耗尽与远端撤权。
    pub(super) fn cancel_session(&self, reason: &str, window_id: Option<u64>, observation: &str) {
        release_input_then_cleanup(
            || release_window_input(self.start.record.session_id),
            || {
                for item in self.session.catalog() {
                    if let Some(window) = self.session.current_target(item.window_id) {
                        activation::cancel_activation_window(window.token.handle.0);
                        activation::cleanup_activation_window(&window.token);
                    }
                }
                for (window, _) in self.discovery.windows.values() {
                    activation::cleanup_activation_window(&window.token);
                }
            },
        );
        if reason == "SessionLoopEnded" {
            tracing::info!(
                logical_session_id = %self.start.record.logical_session_id,
                connection_generation = self.start.record.session_generation,
                session_id = %self.start.record.session_id,
                window_id = ?window_id,
                cancellation_reason = reason,
                discovery_observation = observation,
                queue_depth = self.pending_control.len(),
                "单应用会话结束"
            );
        } else {
            tracing::warn!(
                logical_session_id = %self.start.record.logical_session_id,
                connection_generation = self.start.record.session_generation,
                session_id = %self.start.record.session_id,
                window_id = ?window_id,
                cancellation_reason = reason,
                discovery_observation = observation,
                queue_depth = self.pending_control.len(),
                "取消单应用会话"
            );
        }
        self.start.cancel.cancel();
    }

    /// 目录与换代通知必须有序可靠；瞬时拥塞进入有界待发队列并合并可覆盖状态，不立即拆链。
    pub(super) fn emit(&mut self, message: Message) {
        if self.start.cancel.is_cancelled() {
            return;
        }
        if self.pending_control.is_empty() && self.start.peer.try_enqueue_control(message.clone()) {
            return;
        }
        coalesce_pending_control(&mut self.pending_control, message);
        if self.pending_control.len() > PENDING_CONTROL_LIMIT {
            self.cancel_session("ControlQueueFull", None, "pending_control_overflow");
        }
    }

    /// 逐帧尝试冲刷待发控制队列；只有持续不可写触及硬上限才撤销会话。
    pub(super) fn flush_control(&mut self) {
        while let Some(front) = self.pending_control.front() {
            if self.start.peer.try_enqueue_control(front.clone()) {
                self.pending_control.pop_front();
            } else {
                break;
            }
        }
    }

    /// 软暂停只失效当前绑定窗口的排队输入并释放该窗口持键，不误伤同会话其他窗口。
    pub(super) fn notice_soft_binding(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        reason: Pause,
    ) {
        self.session.retire_input(window_id);
        release_window_input_for_window(self.start.record.session_id, window_id);
        self.invalidate_input = Some((window_id, stream_slot, generation));
        if !self.peer_supports_live_preview {
            self.legacy_recovery.insert((window_id, generation));
        }
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 目录侧软提示按当前槽位失效排队输入，仅定向释放指定窗口持键。
    pub(super) fn notice_soft(&mut self, window_id: u64, generation: u64, reason: Pause) {
        let slot = self
            .session
            .catalog()
            .find(|item| item.window_id == window_id)
            .and_then(|item| item.stream_slot);
        if let Some(slot) = slot {
            self.notice_soft_binding(window_id, slot, generation, reason);
        } else {
            self.session.retire_input(window_id);
            release_window_input_for_window(self.start.record.session_id, window_id);
            if !self.peer_supports_live_preview {
                self.legacy_recovery.insert((window_id, generation));
            }
            self.emit(Message::AppWindowPauseNotice {
                window_id,
                generation,
                reason,
            });
        }
    }

    /// 硬屏障统一停流；锁屏/安全桌面触发会话级释放与全部 Runner 回收，单窗硬暂停仅释放对应窗口。
    ///
    /// 设计原因：所有停流路径都必须先于 `cleanup_activation_window` 与 Runner 回收释放按住的键位，
    /// 防止修饰键/按键卡死直到置顶清理返回。
    pub(super) fn record_hard_pause(&mut self, window_id: u64, generation: u64, reason: Pause) {
        if matches!(reason, Pause::Locked | Pause::UacOrSecureDesktop) {
            release_window_input(self.start.record.session_id);
            self.desktop_barrier = Some(reason);
            let paused = self.session.reconcile_desktop(Err(reason));
            for (id, paused_generation, paused_reason) in paused {
                self.activation.cancel_window(id);
                if id != window_id || paused_generation != generation {
                    self.emit(Message::AppWindowPauseNotice {
                        window_id: id,
                        generation: paused_generation,
                        reason: paused_reason,
                    });
                }
            }
            self.retire_all_runners();
            self.activation.cancel_window(window_id);
            if let Some(window) = self.session.current_target(window_id) {
                activation::cancel_activation_window(window.token.handle.0);
                activation::cleanup_activation_window(&window.token);
            }
        } else {
            self.activation.cancel_window(window_id);
            let token = self
                .session
                .current_target(window_id)
                .map(|window| window.token.clone());
            release_input_then_cleanup(
                || release_window_input_for_window(self.start.record.session_id, window_id),
                || {
                    if let Some(token) = token.as_ref() {
                        activation::cancel_activation_window(token.handle.0);
                        activation::cleanup_activation_window(token);
                    }
                },
            );
        }
        self.session.pause(window_id, reason);
        self.emit(Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        });
    }

    /// 桌面锁定或安全桌面出现时一轮暂停全部实时未阻塞窗口；交互桌面恢复后无条件清除遗留桌面屏障。
    ///
    /// P1-02 根因修复：维护显式的会话级 `desktop_barrier`。旧实现仅依靠 `reconcile_desktop()`
    /// 给上一轮 Streaming 窗口登记暂停屏障，导致第 5+ 个处于 PausedBudget 的窗口在随后的
    /// reconcile() 中反而被分配新视频槽位并创建无用媒体 Runner。这里将桌面阻断提升为会话级事实，
    /// 流排名、槽位分配和 Runner 创建全部据此短路。
    pub(super) fn reconcile_desktop_blocks(&mut self, desktop_state: Result<(), Pause>) {
        match desktop_state {
            Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => {
                self.desktop_barrier = Some(reason);
                release_window_input(self.start.record.session_id);
            }
            Ok(()) => {
                self.desktop_barrier = None;
            }
            Err(_) => {}
        }
        let paused = self.session.reconcile_desktop(desktop_state);
        for (window_id, generation, reason) in paused {
            self.activation.cancel_window(window_id);
            self.emit(Message::AppWindowPauseNotice {
                window_id,
                generation,
                reason,
            });
        }
    }

    /// 统一路由输入结果：几何变动只触发校准，软阻塞保活，硬屏障立即停流并发布。
    pub(super) fn apply_input_outcome(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        outcome: WindowInputOutcome,
    ) {
        match outcome {
            WindowInputOutcome::Injected | WindowInputOutcome::Ignored => {}
            WindowInputOutcome::GeometryChanged => self.rescan = true,
            WindowInputOutcome::InputBlocked(_) => {
                if let Some(reason) = outcome.wire_pause() {
                    self.notice_soft_binding(window_id, stream_slot, generation, reason);
                }
            }
            WindowInputOutcome::HardPause(reason) => {
                self.retire_media_runner(window_id, stream_slot, generation);
                self.record_hard_pause(window_id, generation, reason);
                self.publish();
            }
        }
    }

    /// 激活结果仅要求窗口仍为当前目录实例与有效令牌，不把合法换代误判为失效。
    pub(super) fn current_activation_generation(&self, window_id: u64) -> Option<u64> {
        let current = self.session.current_target(window_id)?;
        self.discovery
            .windows
            .get(&window_id)
            .filter(|(discovered, adapter)| {
                discovered.token.handle.0 == current.token.handle.0
                    && adapter.validate(&current.token)
            })?;
        activation::current_generation(&self.session, window_id)
    }

    /// 确认一次显式激活：按当前目录代次更新剪贴板归属与续接记忆，校准后权威推送目录。
    pub(super) fn activation_confirmed(&mut self, window_id: u64, generation: u64) {
        let Some(current_generation) = self.current_activation_generation(window_id) else {
            return;
        };
        self.start
            .orchestrator
            .set_clipboard_owner(self.start.record.session_id);
        if let Some((window, _)) = self.discovery.windows.get(&window_id) {
            let app = window.app_id.clone();
            let token = window.token.clone();
            remember_resume_window(&self.start.record, &app, token);
        }
        self.session.prioritize(window_id);
        self.legacy_recovery.remove(&(window_id, generation));
        self.legacy_recovery
            .remove(&(window_id, current_generation));
        let published_catalog = self.scan();
        if activation_catalog_fallback(published_catalog, self.start.cancel.is_cancelled()) {
            self.emit(Message::AppWindowCatalogUpdate {
                windows: self.session.catalog().cloned().collect(),
            });
        }
    }

    /// 激活失败只发软提示并保持流存活，绝不改变当前剪贴板归属。
    pub(super) fn activation_failed(&mut self, window_id: u64, _generation: u64, reason: Pause) {
        let Some(current_generation) = self.current_activation_generation(window_id) else {
            return;
        };
        self.notice_soft(window_id, current_generation, reason);
    }

    /// 对账持键与当前目录：仅当对端协商 `FEAT_STANDALONE_INPUT_EPOCH` 且存在非零连续 epoch 时
    /// 允许同窗改绑账本；旧协议（`input_epoch == 0`）或失效/暂停/关闭立即定向释放该窗口持键。
    pub(super) fn reconcile_held_input(&mut self) {
        let session_id = self.start.record.session_id;
        let Some(held) = held_window_input(session_id) else {
            return;
        };
        let id = held.0;
        let current = self
            .discovery
            .windows
            .get(&id)
            .map(|(window, adapter)| (window, adapter.validate(&window.token)));
        match held_binding_action(&self.session, held, current) {
            HeldBindingAction::Keep => {}
            HeldBindingAction::Rebind {
                stream_slot,
                generation,
                handle,
            } => {
                let Some(input_epoch) = self
                    .peer_supports_input_epoch
                    .then(|| self.session.input_epoch(id))
                    .flatten()
                    .filter(|epoch| *epoch != 0)
                else {
                    release_window_input_for_window(session_id, id);
                    return;
                };
                let rebind = WindowInputRebind {
                    window_id: id,
                    old_slot: held.1,
                    old_generation: held.2,
                    new_slot: stream_slot,
                    new_generation: generation,
                    handle,
                    input_epoch,
                };
                if !rebind_window_input(session_id, rebind) {
                    release_window_input_for_window(session_id, id);
                }
            }
            HeldBindingAction::Release => release_window_input_for_window(session_id, id),
        }
    }

    /// 应用控制器返回的立即确认/拒绝效果。
    pub(super) fn apply_activation_effects(&mut self, effects: Vec<activation::ActivationEffect>) {
        for effect in effects {
            match effect {
                activation::ActivationEffect::Confirmed {
                    window_id,
                    generation,
                } => self.activation_confirmed(window_id, generation),
                activation::ActivationEffect::Failed {
                    window_id,
                    generation,
                    reason,
                } => self.activation_failed(window_id, generation, reason),
            }
        }
    }

    /// 构造 worker 执行前复验闭包；取消、桌面或原生实例任一失效都禁止后续阶段。
    pub(super) fn activation_hooks(&self, window: &Window) -> activation::ActivationHooks<'static> {
        let token = window.token.clone();
        let adapter = self
            .discovery
            .windows
            .get(&window.window_id)
            .map(|(_, adapter)| adapter.clone());
        let cancel = self.start.cancel.clone();
        activation::system_hooks(Arc::new(move || {
            !cancel.is_cancelled()
                && desktop().is_ok()
                && adapter
                    .as_ref()
                    .is_some_and(|adapter| adapter.validate(&token))
        }))
    }

    /// 分配带进程级单调请求序号和完整实例身份的激活任务，绝不只携带可复用的裸 HWND。
    pub(super) fn make_activation_request(
        &self,
        window: &Window,
        generation: u64,
        command: activation::ActivationCommand,
    ) -> Option<activation::ActivationRequest> {
        let window_instance = activation::ActivationWindowInstance::from_token(&window.token)?;
        Some(activation::ActivationRequest {
            request_id: activation::next_request_id(),
            window_id: window.window_id,
            generation,
            handle: window.token.handle.0,
            window_instance,
            command,
        })
    }

    /// 周期观察唯一待确认激活；结果消费和超时取消均非阻塞，合法换代不取消激活。
    pub(super) fn poll_activation(&mut self) {
        let Some(pending) = self.activation.pending_request() else {
            return;
        };
        let window_id = pending.window_id;
        let handle = pending.handle;
        let valid = desktop().is_ok()
            && self
                .session
                .current_target(window_id)
                .is_some_and(|window| {
                    window.token.handle.0 == handle
                        && self
                            .discovery
                            .windows
                            .get(&window_id)
                            .is_some_and(|(_, adapter)| adapter.validate(&window.token))
                });
        if !valid {
            self.activation.cancel();
            activation::cancel_activation(pending.request_id);
            return;
        }
        let Some(window) = self.session.current_target(window_id).cloned() else {
            self.activation.cancel();
            activation::cancel_activation(pending.request_id);
            return;
        };
        let hooks = self.activation_hooks(&window);
        if self.activation.awaiting_restore() && !(hooks.is_iconic)(handle) {
            // 只有实时观察到还原完成才重扫；发出 Restore 命令本身不改变发现事实。
            self.scan();
            if self.start.cancel.is_cancelled() {
                return;
            }
        }
        let Some(current) = self.activation.pending_request() else {
            activation::cancel_activation(pending.request_id);
            return;
        };
        let result = activation::take_activation_result(current.request_id);
        let now = Instant::now();
        let deadline = self.activation.pending_deadline();
        let effects = self.activation.poll_async(now, &hooks, result);
        let settled = !effects.is_empty() || deadline.is_some_and(|deadline| now >= deadline);
        self.apply_activation_effects(effects);
        if settled {
            activation::cancel_activation(current.request_id);
        }
    }

}
