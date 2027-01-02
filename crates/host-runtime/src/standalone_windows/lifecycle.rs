//! 单应用窗口连续性记忆、视口工作者调度、发现校准与目录发布（`standalone_windows` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::{HashSet, VecDeque},
    sync::{Mutex, OnceLock, atomic::Ordering},
    time::Instant,
};

use nndesk_application::WindowInstanceToken;
use nndesk_media::input::win_window_input::release_window_input_for_window;
use nndesk_protocol::AppLaunchStatus as Launch;

use super::super::HostSessionRecord;
use super::{
    Message, SESSION_CLOSE_CONFIRM_GRACE, Session, activation, desktop, release_input_then_cleanup,
    viewport,
};

const RESUME_MEMORY_LIMIT: usize = 256;

static RESUME_MEMORY: OnceLock<Mutex<VecDeque<(String, WindowInstanceToken)>>> = OnceLock::new();

/// 连续性键必须包含已验证对端身份与逻辑会话，禁止仅凭设备名或同应用跨对端续接。
fn resume_key(record: &HostSessionRecord, app: &str) -> String {
    format!(
        "{}:{}:{app}",
        record.peer_endpoint, record.logical_session_id
    )
}

/// 记住已验证附着的窗口令牌：同一应用可能同时控制多个顶层窗口，全部留存才能在一扇关闭后
/// 继续保留其余幸存窗口，而不是退回选窗。
pub(super) fn remember_resume_window(
    record: &HostSessionRecord,
    app: &str,
    token: WindowInstanceToken,
) {
    let memory = RESUME_MEMORY.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = resume_key(record, app);
    let mut entries = memory.lock().unwrap_or_else(|error| error.into_inner());
    entries.retain(|(existing, remembered)| existing != &key || !remembered.matches(&token));
    entries.push_back((key, token));
    while entries.len() > RESUME_MEMORY_LIMIT {
        entries.pop_front();
    }
}

/// 返回该应用全部记忆令牌（最近附着优先），供重连时恢复所有仍幸存且已验证的窗口。
pub(super) fn lookup_resume_windows(
    record: &HostSessionRecord,
    app: &str,
) -> Vec<WindowInstanceToken> {
    let memory = RESUME_MEMORY.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = resume_key(record, app);
    memory
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .rev()
        .filter(|(existing, _)| existing == &key)
        .map(|(_, token)| token.clone())
        .collect()
}

impl Session {
    /// 忙碌的旧工作者释放后重试，不在会话泵等待账本锁。
    pub(super) fn ensure_viewport(&mut self) {
        if self.viewport.is_some() || self.start.cancel.is_cancelled() {
            return;
        }
        if let Some(viewport) = &self.start.viewport {
            match viewport::ViewportQueue::start(
                viewport.clone(),
                self.owner.clone(),
                self.start.cancel.clone(),
            ) {
                Ok(queue) => self.viewport = queue,
                Err(error) => {
                    tracing::error!(%error, "启动窗口账本工作者失败");
                    self.cancel_session(
                        "ViewportWorkerUnavailable",
                        None,
                        "viewport_worker_start_failed",
                    );
                }
            }
        }
    }

    /// 先按最新目录淘汰失效意图，再排旧清理和新命令，锁屏或租约繁忙也不保留旧代次。
    fn restore_detached(&mut self) {
        self.viewport_intents.reconcile(&self.session);
        self.ensure_viewport();
        let Some(viewport) = &mut self.viewport else {
            return;
        };
        for (token, settled) in viewport.take_results() {
            self.detached_restores.complete(token, settled);
        }
        if desktop().is_err() {
            return;
        }
        self.detached_restores
            .dispatch(|token| viewport.restore_detached(token));
        while let Some(intent) = self.viewport_intents.pop() {
            if !self
                .discovery
                .windows
                .get(&intent.id)
                .is_some_and(|(_, adapter)| adapter.validate(&intent.token))
            {
                continue;
            }
            self.detached_restores.supersede(&intent.token);
            if !viewport.command(intent) {
                break;
            }
        }
    }

    /// 先刷新发现结果再通过发布流程提交改窗，返回本轮是否已发布目录更新。
    pub(super) fn scan(&mut self) -> bool {
        self.discovery.scan();
        // 最小化恢复必须使用本轮实时状态，不能让宽限期内保留的旧快照决定是否重建。
        for (window, adapter) in self.discovery.windows.values_mut() {
            if let Some(minimized) = adapter.is_minimized(&window.token) {
                window.minimized = minimized;
            }
        }
        // Closed 重扫后，已消失窗口不得留下重试、CPU 降级或成功计数任务。
        let live: HashSet<u64> = self.discovery.windows.keys().copied().collect();
        self.apply_closed_recovery(&live);
        self.retry.retain(|id, _| live.contains(id));
        self.retry_attempts.retain(|id, _| live.contains(id));
        self.cpu.retain(|id| live.contains(id));
        for id in self
            .session
            .catalog()
            .map(|item| item.window_id)
            .collect::<Vec<_>>()
        {
            if !live.contains(&id) {
                self.capture_success.on_fault(id);
                let token = self
                    .session
                    .current_target(id)
                    .map(|window| window.token.clone());
                release_input_then_cleanup(
                    || release_window_input_for_window(self.start.record.session_id, id),
                    || {
                        if let Some(token) = token.as_ref() {
                            activation::cleanup_activation_window(token);
                        }
                    },
                );
            }
        }
        let now = self.since.elapsed().as_millis() as u64;
        for (id, _) in self
            .resolving
            .extract_if(.., |_, started| {
                now >= *started + nndesk_application::host::standalone_app::LAUNCH_TIMEOUT_MS
            })
            .collect::<Vec<_>>()
        {
            let reply = self.book.fail(id, Launch::Failed);
            self.emit(reply);
        }
        let app_keys: Vec<_> = self.discovery.apps.keys().cloned().collect();
        for app in app_keys {
            let windows = self
                .discovery
                .windows
                .values()
                .filter(|(window, _)| window.app_id == app)
                .map(|(window, _)| window.clone())
                .collect::<Vec<_>>();
            for reply in self.book.poll(&app, &windows, now) {
                if let Message::AppLaunchResult { request_id, .. } = &reply
                    && let Some(permit) = self.launches.remove(request_id)
                {
                    permit.cancel();
                }
                if let Message::AppLaunchResult {
                    request_id,
                    status: Launch::Attached | Launch::StartedAndAttached,
                    windows,
                    ..
                } = &reply
                {
                    let id = windows[0].window_id;
                    if self.book.take_reattach_attachment(*request_id) {
                        self.discovery.attach_window_tree(id);
                        // 恢复同一应用其余仍幸存且已验证的窗口：重连不能丢失原有多顶层窗口控制范围。
                        for token in lookup_resume_windows(&self.start.record, &app) {
                            let survivor =
                                self.discovery.windows.values().find_map(|(window, _)| {
                                    (window.app_id == app && token.matches(&window.token))
                                        .then_some(window.window_id)
                                });
                            if let Some(survivor) = survivor
                                && survivor != id
                            {
                                self.discovery.attach_window_tree(survivor);
                            }
                        }
                    } else {
                        self.discovery.attach(id);
                    }
                    if let Some((window, _)) = self.discovery.windows.get(&id) {
                        remember_resume_window(&self.start.record, &app, window.token.clone());
                    }
                    self.session.attach(id);
                    self.attached = true;
                }
                self.emit(reply);
            }
        }
        // 桌面锁定/安全桌面主动暂停全部实时窗口；交互桌面恢复时无条件清除遗留桌面屏障。
        let desktop_state = desktop();
        self.reconcile_desktop_blocks(desktop_state);
        if desktop_state.is_ok() {
            self.retry.retain(|id, when| {
                if *when <= Instant::now() {
                    self.session.retry(*id);
                    false
                } else {
                    true
                }
            });
        }
        let published_catalog = self.publish();
        let awaiting_files = self.attached
            && self.session.catalog().next().is_none()
            && self.resolving.is_empty()
            && !self.book.has_waiters();
        if awaiting_files {
            let since = *self.empty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SESSION_CLOSE_CONFIRM_GRACE {
                self.clean.store(true, Ordering::Release);
                self.cancel_session(
                    "LastWindowConfirmedClosed",
                    None,
                    "window_catalog_empty_past_grace",
                );
            } else {
                tracing::info!(
                    logical_session_id = %self.start.record.logical_session_id,
                    connection_generation = self.start.record.session_generation,
                    window_id = ?None::<u64>,
                    cancellation_reason = "Pending",
                    discovery_observation = "last_window_temporarily_missing",
                    queue_depth = self.pending_control.len(),
                    "等待最后窗口关闭确认"
                );
            }
        } else {
            self.empty_since = None;
        }
        published_catalog
    }

    /// 目录校准后立即撤销关闭或换代的权限，待提交命令与工作者共用同一轮目录，返回是否已发布目录。
    pub(super) fn publish(&mut self) -> bool {
        // 所有 publish 入口统一尊重实时桌面屏障，避免输入硬暂停绕过定时扫描。
        self.reconcile_desktop_blocks(desktop());
        let windows = self.discovery.selected.iter().filter_map(|id| {
            self.discovery
                .windows
                .get(id)
                .map(|(window, _)| window.clone())
        });
        let changes = self.session.reconcile(windows);
        if let Some(viewport) = &mut self.viewport {
            viewport.reconcile(&self.session);
        }
        let published_catalog = changes
            .iter()
            .any(|message| matches!(message, Message::AppWindowCatalogUpdate { .. }));
        self.reconcile_held_input();
        for message in changes {
            self.emit(message);
        }
        if self.session.exhausted() {
            self.cancel_session("AppVideoSlotExhausted", None, "stream_slot_exhausted");
        }
        if !self.start.cancel.is_cancelled() {
            self.restore_detached();
        }
        self.sync();
        published_catalog && !self.start.cancel.is_cancelled()
    }
}
