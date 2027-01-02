//! 单应用请求派发、目录对账、视频绑定提交与图标补拉逻辑。
//! @author kongweiguang

use super::{
    Actor, FrameSlot, Snapshot, Status, WindowState,
    bridge::{Bridge, InputContinuity, Ticket},
    policy,
    routing::Binding,
    send_control, state, video,
};
use crate::{runtime::WindowCommand, windowing::StandaloneCommand};
use nndesk_proto::SessionId;
use nndesk_proto::{AppLaunchStatus, RemoteAppWindowDescriptor, RemoteAppWindowState};
use nndesk_session_core::ControlMessage;
use std::sync::Arc;

impl Actor {
    /// 显式启动与重连查找使用不同消息，断线后绝不盲目重启进程。
    pub(super) async fn request(
        &mut self,
        shell: SessionId,
        target: Option<u64>,
        reattach: bool,
        transport: &Arc<dyn nndesk_session_core::ports::transport::PeerTransport>,
    ) -> Result<(), nndesk_session_core::AppError> {
        let Some(state) = self.windows.get_mut(&shell) else {
            return Ok(());
        };
        self.next_request = self.next_request.saturating_add(1);
        let id = self.next_request;
        state.request = Some(id);
        if target.is_none() {
            state.request_reattach = reattach;
        }
        state.candidate_request = None;
        state.candidates.clear();
        state.snapshot.status = Status::Launching {
            app_name: state.app.name.clone(),
            can_cancel: true,
        };
        let message = policy::request(id, &state.app, target, reattach);
        self.requests.insert(id, shell);
        self.publish(shell);
        send_control(transport, &message).await
    }

    /// 会话只处理当前请求的结果；取消后的迟到结果不创建窗口。
    pub(super) fn launch_result(
        &mut self,
        request_id: u64,
        status: AppLaunchStatus,
        list: Vec<RemoteAppWindowDescriptor>,
        message: Option<String>,
    ) {
        let Some(shell) = self.requests.remove(&request_id) else {
            return;
        };
        let Some(state) = self.windows.get_mut(&shell) else {
            return;
        };
        if state.request != Some(request_id) {
            return;
        }
        state.request = None;
        state.request_reattach = policy::request_mode_after_result(state.request_reattach, status);
        match status {
            AppLaunchStatus::Attached | AppLaunchStatus::StartedAndAttached if list.len() == 1 => {
                if self.router.attach(shell, list[0].window_id) {
                    self.next_input_epoch = self.next_input_epoch.saturating_add(1);
                    state.set_continuity(Some(InputContinuity {
                        connection_generation: self.generation,
                        window_id: list[0].window_id,
                        input_epoch: self.next_input_epoch,
                    }));
                    state.snapshot.window_id = list[0].window_id;
                    state.snapshot.generation = list[0].generation;
                    state.snapshot.status = Status::Launching {
                        app_name: state.app.name.clone(),
                        can_cancel: false,
                    };
                } else {
                    state.snapshot.status = Status::LaunchFailed {
                        message: "远端窗口绑定冲突".into(),
                    };
                }
            }
            AppLaunchStatus::MultipleCandidates if !list.is_empty() => {
                state.set_candidates(request_id, list);
            }
            _ => {
                state.snapshot.status = Status::LaunchFailed {
                    message: message.unwrap_or_else(|| "远端应用无法打开或已取消".into()),
                }
            }
        }
        if matches!(
            state.snapshot.status,
            Status::LaunchFailed { .. } | Status::SelectCandidate { .. }
        ) {
            self.close_unattached_siblings(shell);
        }
        self.publish(shell);
    }

    /// 目录是全量快照，换代先禁输入并撤销旧帧，再等待新绑定。
    pub(super) fn catalog(
        &mut self,
        list: Vec<RemoteAppWindowDescriptor>,
        video: &mut video::Video,
    ) {
        self.catalog_with(list, |window_id| video.unbind(window_id));
    }

    /// 同一目录对账主体允许测试替换视频解绑，路由和快照语义保持一致；
    /// Streaming 与暂停目录分别维护命令票据，Closed 目录清除票据。
    pub(super) fn catalog_with(
        &mut self,
        mut list: Vec<RemoteAppWindowDescriptor>,
        mut unbind: impl FnMut(u64),
    ) {
        self.detached_windows
            .retain(|id| list.iter().any(|item| item.window_id == *id));
        list.retain(|item| !self.detached_windows.contains(&item.window_id));
        for state in self.windows.values() {
            if let Some(ticket) = state.ticket
                && !list.iter().any(|item| item.window_id == ticket.window_id)
            {
                unbind(ticket.window_id);
            }
        }
        let (created, removed) = self.router.reconcile(&list);
        for shell in removed {
            self.retire_pending_for_shell(shell);
            self.windows.remove(&shell);
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::Standalone(Box::new(
                    StandaloneCommand::Close { shell_id: shell },
                )));
        }
        let mut retire_generation = Vec::new();
        let mut clear_pending = Vec::new();
        for shell in created {
            let Some(item) = list
                .iter()
                .find(|item| self.router.shell_for_window(item.window_id) == Some(shell))
            else {
                continue;
            };
            let Some((template, icon_png)) = self
                .windows
                .values()
                .find(|state| state.app.app_id.as_deref() == Some(&item.app_id))
                .map(|state| (state.app.clone(), state.snapshot.icon_png.clone()))
            else {
                self.router.remove(shell);
                continue;
            };
            let snapshot = Snapshot {
                app_name: template.name.clone(),
                device_name: self.runtime.resolve_device_display_name(self.device),
                clipboard_enabled: self.profile.clipboard_sync,
                quality_preset: self
                    .windows
                    .values()
                    .next()
                    .map_or_else(nndesk_ui::AppWindowQualityPreset::default, |state| {
                        state.snapshot.quality_preset
                    }),
                icon_png,
                ..Default::default()
            };
            self.windows.insert(
                shell,
                WindowState {
                    app: template,
                    snapshot,
                    frames: None,
                    ticket: None,
                    continuity: None,
                    paused_slot: None,
                    request: None,
                    request_reattach: false,
                    candidate_request: None,
                    candidates: Vec::new(),
                    bridge: Bridge::with_input_hub(
                        shell,
                        None,
                        None,
                        None,
                        self.sender.clone(),
                        Arc::clone(&self.input_hub),
                    ),
                },
            );
        }
        for item in list {
            let Some(shell) = self.router.shell_for_window(item.window_id) else {
                continue;
            };
            let Some(state) = self.windows.get_mut(&shell) else {
                continue;
            };
            if item.state == RemoteAppWindowState::Streaming
                && state.snapshot.generation == item.generation
                && policy::paused_slot_is_stale(state.paused_slot, item.stream_slot)
            {
                continue;
            }
            if !state::generation_not_older(state.snapshot.generation, item.generation) {
                continue;
            }
            let next_binding = (item.window_id, item.stream_slot, item.generation);
            let binding_changed = state.snapshot.binding() != next_binding;
            let generation_changed = state.snapshot.generation != item.generation;
            let stays_blocked = !item.focused
                && !generation_changed
                && matches!(
                    state.snapshot.control_state,
                    nndesk_ui::AppWindowControlState::Blocked(_)
                );
            let continuous_rebind = item.state == RemoteAppWindowState::Streaming
                && (!binding_changed || self.supports_input_epoch)
                && state.continuity.is_some_and(|continuity| {
                    continuity.connection_generation == self.generation
                        && continuity.window_id == item.window_id
                })
                && matches!(
                    state.snapshot.status,
                    Status::Streaming | Status::Launching { .. }
                );
            if item.state == RemoteAppWindowState::Streaming && !continuous_rebind && !stays_blocked
            {
                self.next_input_epoch = self.next_input_epoch.saturating_add(1);
                state.set_continuity(Some(InputContinuity {
                    connection_generation: self.generation,
                    window_id: item.window_id,
                    input_epoch: self.next_input_epoch,
                }));
            }
            if binding_changed || item.state != RemoteAppWindowState::Streaming {
                unbind(item.window_id);
                self.router.unbind(item.window_id);
                state.frames = None;
            }
            if item.state != RemoteAppWindowState::Streaming {
                state.set_continuity(None);
            }
            let pending = self.pending_activation.as_ref().is_some_and(|pending| {
                pending.shell == shell
                    && pending.window_id == item.window_id
                    && pending.generation == item.generation
            });
            let hard_reason = self.hard_pauses.get(&shell).copied();
            state.snapshot.window_id = item.window_id;
            state.snapshot.generation = item.generation;
            state.snapshot.stream_slot = item.stream_slot;
            state.snapshot.window_title = item.title.clone();
            state.snapshot.remote_width = item.width;
            state.snapshot.remote_height = item.height;
            state.snapshot.dpi_scale_percent = item.dpi_scale_percent;
            if generation_changed {
                state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
            }
            state.ticket = match item.state {
                RemoteAppWindowState::Streaming => Some(Ticket {
                    connection_generation: self.generation,
                    window_id: item.window_id,
                    generation: item.generation,
                    stream_slot: item.stream_slot,
                    input_epoch: state.snapshot.input_epoch,
                }),
                RemoteAppWindowState::PausedMinimized
                | RemoteAppWindowState::PausedBudget
                | RemoteAppWindowState::PausedBlocked => Some(Ticket {
                    connection_generation: self.generation,
                    window_id: item.window_id,
                    generation: item.generation,
                    stream_slot: None,
                    input_epoch: 0,
                }),
                RemoteAppWindowState::Closed => None,
            };
            state.snapshot.status = match item.state {
                RemoteAppWindowState::Streaming if !binding_changed && state.frames.is_some() => {
                    Status::Streaming
                }
                RemoteAppWindowState::Streaming => Status::Launching {
                    app_name: state.app.name.clone(),
                    can_cancel: false,
                },
                RemoteAppWindowState::PausedMinimized => Status::Paused {
                    reason: nndesk_ui::AppWindowPauseReason::Minimized,
                    can_restore: true,
                },
                RemoteAppWindowState::PausedBudget => Status::Paused {
                    reason: nndesk_ui::AppWindowPauseReason::BudgetSuspended,
                    can_restore: true,
                },
                RemoteAppWindowState::PausedBlocked => Status::Paused {
                    reason: state::hard_pause_reason(hard_reason, item.generation),
                    can_restore: true,
                },
                RemoteAppWindowState::Closed => Status::RemoteClosed {
                    app_name: state.app.name.clone(),
                },
            };
            state::reconcile_catalog_control(&mut state.snapshot, &item, pending);
            if item.state != RemoteAppWindowState::Streaming {
                state.snapshot.control_state = nndesk_ui::AppWindowControlState::Background;
            }
            if self.pending_activation.is_some_and(|pending| {
                pending.shell == shell
                    && (pending.window_id != item.window_id || item.generation > pending.generation)
            }) {
                retire_generation.push((shell, item.window_id, item.generation));
            }
            if pending && item.focused {
                clear_pending.push((shell, item.window_id, item.generation));
            }
            self.publish(shell);
        }
        for (shell, window_id, generation) in retire_generation {
            self.retire_pending_generation(shell, window_id, generation);
        }
        for (shell, window_id, generation) in clear_pending {
            self.clear_pending_target(shell, window_id, generation);
        }
    }

    /// 仅在目录和绑定消息完全一致时创建解码器；任何旧回调都不能恢复输入。
    pub(super) async fn bound(
        &mut self,
        binding: Binding,
        dimensions: (u32, u32, u16),
        video: &mut video::Video,
    ) {
        self.bound_with(
            binding,
            dimensions,
            |window_id, slot, generation, width, height| {
                video.bind(window_id, slot, generation, width, height)
            },
        )
        .await;
    }

    /// 同一绑定提交主体允许测试提供 frame slot，不改变路由、票据或发布顺序；
    /// 绑定失败时同时清除命令票据，防止旧桥继续发送窗口命令。
    pub(super) async fn bound_with<F, Fut>(
        &mut self,
        binding: Binding,
        dimensions: (u32, u32, u16),
        bind: F,
    ) where
        F: FnOnce(u64, u16, u64, u32, u32) -> Fut,
        Fut: std::future::Future<Output = Result<FrameSlot, nndesk_session_core::AppError>>,
    {
        let Binding {
            window_id: id,
            stream_slot: slot,
            generation,
            ..
        } = binding;
        let (width, height, dpi) = dimensions;
        if self
            .router
            .shell_for_window(id)
            .and_then(|shell| self.windows.get(&shell))
            .is_some_and(|state| {
                policy::paused_slot_is_stale(state.paused_slot, Some(slot))
                    || state.snapshot.binding() != (id, Some(slot), generation)
                    || !state.continuity.is_some_and(|continuity| {
                        continuity.connection_generation == self.generation
                            && continuity.window_id == id
                            && continuity.input_epoch == state.snapshot.input_epoch
                    })
            })
        {
            return;
        }
        let Some(shell) = self.router.bind(binding) else {
            return;
        };
        if self.router.frame_binding(self.generation, slot) != Some((shell, binding)) {
            return;
        }
        match bind(id, slot, generation, width, height).await {
            Ok(frames) => {
                if let Some(state) = self.windows.get_mut(&shell) {
                    state.frames = Some(frames);
                    state.paused_slot = None;
                    state.ticket = Some(Ticket {
                        connection_generation: self.generation,
                        window_id: id,
                        generation,
                        stream_slot: Some(slot),
                        input_epoch: state.snapshot.input_epoch,
                    });
                    state.snapshot.remote_width = width;
                    state.snapshot.remote_height = height;
                    state.snapshot.dpi_scale_percent = dpi;
                    state.snapshot.status = Status::Streaming;
                    // 新授权绑定生效后旧硬暂停原因失效，软阻塞控制态保持到宿主确认焦点。
                    self.hard_pauses.remove(&shell);
                }
            }
            Err(error) => {
                self.router.unbind(id);
                if let Some(state) = self.windows.get_mut(&shell) {
                    state.frames = None;
                    state.set_continuity(None);
                    state.ticket = None;
                    state.snapshot.status = Status::Failed {
                        message: error.to_string(),
                    };
                }
            }
        }
        self.publish(shell);
    }

    /// 能力通告可能晚于协商；按协议上限分批并去重，避免重复请求放大。
    pub(super) async fn request_icons(
        &mut self,
        transport: &Arc<dyn nndesk_session_core::ports::transport::PeerTransport>,
    ) -> Result<(), nndesk_session_core::AppError> {
        if !self.supports_icons {
            return Ok(());
        }
        let mut paths = Vec::new();
        for state in self.windows.values() {
            let path = state.app.executable_path.clone();
            if !path.is_empty() && self.requested_icons.insert(path.clone()) {
                paths.push(path);
            }
        }
        for batch in paths.chunks(nndesk_proto::MAX_APP_ICONS) {
            send_control(
                transport,
                &ControlMessage::GetAppIcons {
                    paths: batch.to_vec(),
                },
            )
            .await?;
        }
        Ok(())
    }
}
