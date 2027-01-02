//! 单应用窗口会话命令分发、输入路由校验与异步媒体事件处理（`standalone_windows` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use nndesk_application::host::standalone_app::{LaunchPermit, ReattachContinuity};
use nndesk_media::{
    input::win_window_input::{InputOwner, inject_window_input, release_window_input_for_window},
    pipeline::win_window_host::WindowMediaStatus as Status,
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowCommand as Command,
};

use super::{
    Event, InputBindingRef, Message, Session, activation, activation_needs_scan, desktop,
    discovery, lookup_resume_windows, media_denied_pause, release_input_then_cleanup,
    remember_resume_window, resolve_input_binding, viewport,
};

impl Session {
    /// 统一校验普通输入与释放路由；旧协议不回退，新协议必须证明同一输入连续 epoch；
    /// 非精确绑定的普通事件直接拒绝，只有同 epoch 释放可经旧别名重路由。
    fn input_event(
        &mut self,
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        input_epoch: Option<u64>,
        event: nndesk_protocol::AppWindowInputEvent,
    ) {
        self.reconcile_held_input();
        let Some(target) = self.discovery.input(window_id, &self.start.cancel) else {
            return;
        };
        let is_release = matches!(
            event,
            nndesk_protocol::AppWindowInputEvent::ReleaseAll
                | nndesk_protocol::AppWindowInputEvent::Key {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                }
                | nndesk_protocol::AppWindowInputEvent::Button {
                    state: nndesk_protocol::KeyState::Released,
                    ..
                }
        );
        let binding = InputBindingRef {
            window_id,
            stream_slot,
            generation,
            input_epoch,
        };
        let Some((effective_slot, effective_generation, effective_epoch)) = resolve_input_binding(
            &mut self.session,
            binding,
            is_release,
            &event,
            &target.window,
        ) else {
            return;
        };
        let owner = InputOwner::AppWindow {
            session_id: self.start.record.session_id,
            window_id,
            generation: effective_generation,
        };
        let outcome = inject_window_input(
            owner,
            &self.session,
            target,
            effective_slot,
            effective_generation,
            effective_epoch,
            event.clone(),
        );
        if outcome.injected() && !is_release {
            // 只有真实交互注入成功后，才转移剪贴板归属并刷新当前活动窗口的连续性令牌。
            self.start
                .orchestrator
                .set_clipboard_owner(self.start.record.session_id);
            if let Some((window, _)) = self.discovery.windows.get(&window_id) {
                let app = window.app_id.clone();
                let token = window.token.clone();
                remember_resume_window(&self.start.record, &app, token);
            }
        }
        self.apply_input_outcome(window_id, effective_slot, effective_generation, outcome);
    }

    /// 系统目录和启动在独立任务执行；取消只撤销等待，不操作远程进程。
    pub(super) fn command(&mut self, message: Message) {
        if self.start.cancel.is_cancelled() {
            return;
        }
        match message {
            Message::AppLaunchOrAttach {
                request_id,
                app_id,
                executable_path,
                args,
                target_window_id,
            } => {
                self.resolve(
                    request_id,
                    app_id,
                    executable_path,
                    args,
                    target_window_id,
                    false,
                );
            }
            Message::AppReattach {
                request_id,
                app_id,
                executable_path,
            } => {
                self.resolve(request_id, app_id, executable_path, Vec::new(), None, true);
            }
            Message::AppCancelLaunch { request_id } => {
                let unstarted = self
                    .launches
                    .remove(&request_id)
                    .is_some_and(|permit| permit.cancel());
                let reply = if self.resolving.remove(&request_id).is_some() {
                    Some(self.book.fail(request_id, Launch::Cancelled))
                } else if unstarted {
                    self.book.cancel_unstarted(request_id)
                } else {
                    self.book.cancel(request_id)
                };
                if let Some(reply) = reply {
                    self.emit(reply);
                }
            }
            Message::AppWindowInput {
                window_id,
                stream_slot,
                generation,
                event,
            } => self.input_event(window_id, stream_slot, generation, None, event),
            Message::AppWindowInputEpoch {
                window_id,
                stream_slot,
                generation,
                input_epoch,
                event,
            } => self.input_event(window_id, stream_slot, generation, Some(input_epoch), event),
            Message::PeerCapabilitiesExt { feature_bits, .. } => {
                self.peer_supports_live_preview =
                    feature_bits & nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW != 0;
                self.peer_supports_input_epoch =
                    feature_bits & nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH != 0;
                if self.peer_supports_live_preview {
                    self.legacy_recovery.clear();
                }
            }
            Message::AppWindowCommand {
                window_id,
                generation,
                command,
            } => self.window(window_id, generation, command),
            Message::RequestIdr { display_id, .. } => {
                self.event(Event::Idr(display_id));
            }
            Message::UpdateProfile(profile) => self.abr.reconfigure_from_profile(&profile),
            _ => {}
        }
    }

    /// 两种请求共用目录校验，重连的仅附着标志贯穿异步回调，不能产生启动副作用。
    fn resolve(
        &mut self,
        request_id: u64,
        app_id: String,
        executable_path: String,
        args: Vec<String>,
        target_window_id: Option<u64>,
        reattach: bool,
    ) {
        if self.book.known(request_id) || self.resolving.contains_key(&request_id) {
            return;
        }
        if self.resolving.len() >= 8 || self.discovery.apps.len() >= 32 || desktop().is_err() {
            let reply = self.book.fail(request_id, Launch::Rejected);
            self.emit(reply);
            return;
        }
        self.resolving
            .insert(request_id, self.since.elapsed().as_millis() as u64);
        let system = self.start.system.clone();
        let events = self.events.clone();
        tokio::task::spawn_blocking(move || {
            let result = discovery::resolve(&app_id, &executable_path, system.as_ref());
            let _ = events.send(Event::Ready(
                request_id,
                app_id,
                target_window_id,
                args,
                reattach,
                result,
            ));
        });
    }

    /// 异步回调必须复核原请求或绑定，旧代次的失败不能暂停已恢复的窗口。
    pub(super) fn event(&mut self, event: Event) -> bool {
        match event {
            Event::Ready(id, app, target, args, reattach, result) => {
                let Some(started) = self.resolving.remove(&id) else {
                    return false;
                };
                if self.since.elapsed().as_millis() as u64
                    >= started + nndesk_application::host::standalone_app::LAUNCH_TIMEOUT_MS
                {
                    let reply = self.book.fail(id, Launch::Failed);
                    self.emit(reply);
                    return false;
                }
                let Some((name, path, image)) = result else {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return false;
                };
                if discovery::duplicate_image(&self.discovery.apps, &app, &image) {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return false;
                }
                self.discovery.apps.insert(app.clone(), image);
                self.discovery.scan();
                let decision = discovery::launch_discovery_decision(
                    self.discovery.running(&app, reattach),
                    self.discovery.discovery_failed(&app),
                    reattach,
                );
                if decision == discovery::LaunchDiscoveryDecision::Reject {
                    let reply = self.book.fail(id, Launch::Rejected);
                    self.emit(reply);
                    return true;
                }
                if reattach {
                    let tokens = lookup_resume_windows(&self.start.record, &app);
                    let continuity = ReattachContinuity {
                        previous_token: tokens.first().cloned(),
                        previous_tokens: tokens,
                        single_instance: self.discovery.single_instance(&app),
                    };
                    self.book
                        .begin_reattach_with_continuity(id, &app, started, continuity);
                    return true;
                }
                if self.book.begin(
                    id,
                    &app,
                    target,
                    decision == discovery::LaunchDiscoveryDecision::Attach,
                    started,
                ) {
                    let system = self.start.system.clone();
                    let events = self.events.clone();
                    let cancel = self.start.cancel.clone();
                    let permit = Arc::new(LaunchPermit::default());
                    self.launches.insert(id, permit.clone());
                    tokio::task::spawn_blocking(move || {
                        if !cancel.is_cancelled()
                            && permit.claim()
                            && (desktop().is_err()
                                || system.launch_remote_app(&name, &path, &args).is_err())
                        {
                            let _ = events.send(Event::Failed(id, app));
                        }
                    });
                }
            }
            Event::Failed(id, app) => {
                self.launches.remove(&id);
                if let Some(reply) = self.book.launch_failed(id) {
                    self.emit(reply);
                } else {
                    self.book.forget_failed_app(&app);
                }
            }
            Event::Idr(slot) => {
                if let Some(runner) = self.runners.get(&slot) {
                    runner.request_idr();
                }
                return false;
            }
            Event::Frame(id, slot, generation) => {
                self.capture_frame_success(id, slot, generation);
                return false;
            }
            Event::Media(id, slot, generation, status) => {
                if self.session.bound(id, slot, generation).is_none() {
                    return false;
                }
                // 任何媒体路径先观察实时桌面；恢复交互桌面时同步清除陈旧全局屏障。
                let desktop_state = desktop();
                if let Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) = desktop_state {
                    self.desktop_barrier = Some(reason);
                } else if desktop_state.is_ok() && self.desktop_barrier.is_some() {
                    self.reconcile_desktop_blocks(desktop_state);
                }
                self.retire_media_runner(id, slot, generation);
                match status {
                    Status::Minimized => {
                        self.record_hard_pause(id, generation, Pause::Minimized);
                        return true;
                    }
                    Status::Denied => {
                        let pause = media_denied_pause(desktop_state);
                        self.record_hard_pause(id, generation, pause);
                        if !matches!(pause, Pause::Locked | Pause::UacOrSecureDesktop) {
                            self.schedule_media_retry(id);
                        }
                        return true;
                    }
                    Status::Resized(width, height) => {
                        self.session.surface_changed(id, width, height);
                        return true;
                    }
                    Status::Failed => {
                        self.cpu.insert(id);
                        self.record_hard_pause(id, generation, Pause::CaptureError);
                        self.schedule_media_retry(id);
                        return true;
                    }
                    Status::Closed => {
                        // 先退休旧 Runner，重扫后再区分窗口消失与仍存活的有界重建。
                        self.closed_pending.insert(id);
                        self.rescan = true;
                        self.record_hard_pause(id, generation, Pause::CaptureError);
                        return true;
                    }
                }
            }
        }
        true
    }

    /// 摘除先撤销本窗的用户命令，再独立安排清理；没有视口控制器时不积压无法执行的请求。
    fn window(&mut self, id: u64, generation: u64, command: Command) {
        if command == Command::Detach {
            self.activation.cancel_window(id);
            let Some(token) = self
                .session
                .current_target(id)
                .map(|window| window.token.clone())
            else {
                release_window_input_for_window(self.start.record.session_id, id);
                return;
            };
            release_input_then_cleanup(
                || release_window_input_for_window(self.start.record.session_id, id),
                || {
                    activation::cancel_activation_window(token.handle.0);
                    activation::cleanup_activation_window(&token);
                },
            );
            if let Some(viewport) = &mut self.viewport {
                viewport.revoke(id);
            }
            self.session.detach(id);
            if self.start.viewport.is_some() {
                self.detached_restores.defer(token);
            }
            self.publish();
            if self.session.catalog().next().is_none()
                && self.resolving.is_empty()
                && !self.book.has_waiters()
            {
                self.clean.store(true, Ordering::Release);
                self.cancel_session(
                    "ExplicitLastWindowDetached",
                    Some(id),
                    "user_detached_last_window",
                );
            }
            return;
        }
        let Some(window) = self.session.target(id, generation).cloned() else {
            return;
        };
        let valid = self
            .discovery
            .windows
            .get(&id)
            .is_some_and(|(_, adapter)| adapter.validate(&window.token));
        if !valid {
            return;
        }
        if command == Command::RequestIdr {
            if let Some(slot) = self
                .session
                .catalog()
                .find(|item| item.window_id == id)
                .and_then(|item| item.stream_slot)
                && let Some(runner) = self.runners.get(&slot)
            {
                runner.request_idr();
            }
            return;
        }
        if desktop().is_err() {
            return;
        }
        if matches!(command, Command::Focus | Command::Restore) {
            self.session.prioritize(id);
            let legacy_rebind = command == Command::Focus
                && !self.peer_supports_live_preview
                && self.legacy_recovery.remove(&(id, generation));
            if legacy_rebind {
                self.session.rebind_for_legacy_recovery(id);
            }
            // Restore 不在尚未执行还原前重扫；实时恢复确认后由 poll_activation 统一校准。
            if command == Command::Focus
                && activation_needs_scan(&self.session, &window, legacy_rebind)
            {
                self.scan();
                if self.start.cancel.is_cancelled() {
                    return;
                }
            }
            let Some(current) = self.session.current_target(id) else {
                return;
            };
            let valid = current.token.handle.0 == window.token.handle.0
                && self
                    .discovery
                    .windows
                    .get(&id)
                    .is_some_and(|(_, adapter)| adapter.validate(&current.token));
            if !valid {
                return;
            }
            let generation =
                activation::current_generation(&self.session, id).unwrap_or(generation);
            let activation_command = if command == Command::Restore {
                activation::ActivationCommand::Restore
            } else {
                activation::ActivationCommand::Focus
            };
            let Some(request) =
                self.make_activation_request(&window, generation, activation_command)
            else {
                return;
            };
            let previous = self.activation.pending_request();
            let hooks = self.activation_hooks(&window);
            let effects = self.activation.begin_async(request, &hooks, Instant::now());
            let current = self.activation.pending_request();
            if let Some(previous) = previous.filter(|previous| {
                previous.request_id != request.request_id
                    && current.is_none_or(|current| current.request_id != previous.request_id)
            }) {
                activation::cancel_activation(previous.request_id);
            }
            let settled = !effects.is_empty();
            self.apply_activation_effects(effects);
            if settled {
                activation::cancel_activation(request.request_id);
            }
            return;
        }
        if self.start.viewport.is_none() {
            return;
        }
        let kind = match command {
            Command::Resize {
                width,
                height,
                commit: true,
            } if width > 0 && height > 0 => viewport::IntentKind::Resize(width, height),
            Command::RestoreOriginalBounds => viewport::IntentKind::Restore,
            _ => return,
        };
        if !self.viewport_intents.push(viewport::Intent {
            id,
            generation,
            token: window.token.clone(),
            kind,
        }) {
            self.cancel_session(
                "ViewportIntentQueueFull",
                Some(id),
                "viewport_intent_queue_full",
            );
            return;
        }
        self.scan();
    }
}
