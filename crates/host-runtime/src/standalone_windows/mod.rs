//! 每条连接的单写者，所有命令和异步回调都经过当前目录复核。
//! @author kongweiguang

use super::*;
use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowKind as Kind, WindowCaptureTarget,
    WindowDiscoveryPort, WindowInstanceToken,
    host::standalone_app::{LaunchBook, LaunchPermit, ReattachContinuity, WindowSession},
};
use nndesk_infrastructure::platform::{
    DesktopKind, query_host_session_snapshot, win_window_discovery::WinWindowDiscoveryAdapter,
};
use nndesk_media::{
    input::win_window_input::{
        InputOwner, InputTarget, WindowInputOutcome, WindowInputRebind, claims_input_ownership,
        held_window_input, inject_window_input, inspect_window_input, rebind_window_input,
        release_window_input, release_window_input_for_window,
    },
    pipeline::win_window_host::{
        MAX_WINDOW_MEDIA_RETRIES, WindowMediaRunner, WindowMediaSpec, WindowMediaStatus as Status,
        window_media_retry_allowed,
    },
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowCommand as Command,
    RemoteAppWindowState as CatalogState,
};
use nndesk_transport::AbrController;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// 目录变空后仍需持续确认的额外宽限，避免首次瞬时遗漏立即拆链。
pub(super) const SESSION_CLOSE_CONFIRM_GRACE: Duration = Duration::from_millis(750);
/// 待发送控制消息硬上限；目录与同窗暂停通告可合并，只有持续不可写才会触及上限。
pub(super) const PENDING_CONTROL_LIMIT: usize = 512;


#[path = "../standalone_activation/mod.rs"]
mod activation;
mod control;
mod events;
mod lifecycle;
#[cfg(test)]
#[path = "../../tests/suites/standalone_control_queue.rs"]
mod control_queue_tests;

#[path = "../standalone_discovery/mod.rs"]
mod discovery;
use discovery::state::Discovery;
#[path = "../standalone_streams.rs"]
mod streams;
#[path = "../standalone_viewport.rs"]
mod viewport;
use lifecycle::*;

/// 锁屏优先于普通失焦，服务隔离桌面不提供窗口权限。
pub(super) fn desktop() -> Result<(), Pause> {
    let snapshot = query_host_session_snapshot();
    if snapshot.session_locked {
        Err(Pause::Locked)
    } else if snapshot.desktop != DesktopKind::InteractiveDefault {
        Err(Pause::UacOrSecureDesktop)
    } else {
        Ok(())
    }
}

/// 交互桌面上的普通捕获拒绝归为 CaptureError；仅桌面本身锁定或安全桌面才保留对应硬原因。
pub(super) fn media_denied_pause(desktop: Result<(), Pause>) -> Pause {
    match desktop {
        Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => reason,
        _ => Pause::CaptureError,
    }
}

/// 同窗几何/DPI 换代或槽位重绑时的持键处理决策，安全/暂停/关闭路径一律释放。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeldBindingAction {
    Keep,
    Rebind {
        stream_slot: u16,
        generation: u64,
        handle: u64,
    },
    Release,
}

/// 按最新目录判断持键绑定：同窗流换代可改绑，关闭、暂停、丢槽或令牌失效必须释放。
pub(super) fn held_binding_action(
    session: &WindowSession,
    held: (u64, u16, u64),
    current: Option<(&Window, bool)>,
) -> HeldBindingAction {
    let (id, old_slot, old_generation) = held;
    let Some((window, valid)) = current else {
        return HeldBindingAction::Release;
    };
    if !valid {
        return HeldBindingAction::Release;
    }
    if session.bound(id, old_slot, old_generation).is_some() {
        return HeldBindingAction::Keep;
    }
    let Some(item) = session.catalog().find(|item| item.window_id == id) else {
        return HeldBindingAction::Release;
    };
    if item.state != CatalogState::Streaming {
        return HeldBindingAction::Release;
    }
    let Some(stream_slot) = item.stream_slot else {
        return HeldBindingAction::Release;
    };
    if stream_slot == old_slot && item.generation == old_generation {
        return HeldBindingAction::Release;
    }
    HeldBindingAction::Rebind {
        stream_slot,
        generation: item.generation,
        handle: window.token.handle.0,
    }
}

/// 硬暂停原因不可被同代次软提示覆盖，且跨代次通告保持原生命周期顺序。
fn pause_is_hard(reason: Pause) -> bool {
    !matches!(reason, Pause::Occluded | Pause::FocusLost)
}

/// 预算暂停或旧版恢复在激活前需要立即校准目录，让新流槽与新代次先落地。
pub(super) fn activation_needs_scan(session: &WindowSession, window: &Window, legacy_rebind: bool) -> bool {
    legacy_rebind
        || (!window.minimized
            && session
                .catalog()
                .find(|item| item.window_id == window.window_id)
                .is_some_and(|item| item.stream_slot.is_none()))
}

/// 一次输入路由复核所需的绑定身份；保持参数聚合，避免身份字段在调用链中散落。
#[derive(Clone, Copy)]
pub(super) struct InputBindingRef {
    window_id: u64,
    stream_slot: u16,
    generation: u64,
    input_epoch: Option<u64>,
}

/// 旧绑定只允许同一输入连续链的释放事件重路由；过期按下/点击/移动/滚轮/文本不得跨绑定注入。
pub(super) fn resolve_input_binding(
    session: &mut WindowSession,
    binding: InputBindingRef,
    is_release: bool,
    event: &nndesk_protocol::AppWindowInputEvent,
    target: &Window,
) -> Option<(u16, u64, u64)> {
    let exact_bound = session
        .bound(binding.window_id, binding.stream_slot, binding.generation)
        .is_some();
    if !exact_bound && !is_release {
        return None;
    }
    if let Some(epoch) = binding.input_epoch {
        if exact_bound
            && !is_release
            && claims_input_ownership(event)
            && session.input_epoch(binding.window_id) != Some(epoch)
            && !session.adopt_input_epoch(
                binding.window_id,
                binding.stream_slot,
                binding.generation,
                epoch,
                target,
            )
        {
            return None;
        }
        let route = session.resolve_input_route(
            binding.window_id,
            binding.stream_slot,
            binding.generation,
            epoch,
            target,
        )?;
        Some((route.stream_slot, route.generation, route.input_epoch))
    } else {
        exact_bound.then_some((binding.stream_slot, binding.generation, 0))
    }
}

pub(super) enum Event {
    Ready(
        u64,
        String,
        Option<u64>,
        Vec<String>,
        bool,
        Option<(String, String, String)>,
    ),
    Failed(u64, String),
    /// 真实视频帧成功进入发送队列，只有此事件允许增加捕获成功连续计数。
    Frame(u64, u16, u64),
    Media(u64, u16, u64, Status),
    Idr(u16),
}

pub(super) struct Session {
    start: Start,
    owner: (String, u64),
    discovery: Discovery,
    book: LaunchBook,
    resolving: BTreeMap<u64, u64>,
    launches: BTreeMap<u64, Arc<LaunchPermit>>,
    session: WindowSession,
    runners: BTreeMap<u16, WindowMediaRunner>,
    events: mpsc::Sender<Event>,
    abr: AbrController,
    since: Instant,
    retry: BTreeMap<u64, Instant>,
    detached_restores: viewport::DetachedRestores,
    viewport: Option<viewport::ViewportQueue>,
    viewport_intents: viewport::PendingIntents,
    cpu: HashSet<u64>,
    retry_attempts: BTreeMap<u64, u8>,
    /// 真实视频发送成功计数，按窗口实例和代次隔离，任何故障立即清零。
    capture_success: streams::CaptureSuccess,
    /// P1-02：会话级桌面阻断原因（锁屏/安全桌面）。当存在时，流排名、槽位分配
    /// 和媒体 Runner 创建全部统一短路，所有未关闭窗口处于桌面阻断态且零新建 Runner。
    desktop_barrier: Option<Pause>,
    attached: bool,
    empty_since: Option<Instant>,
    pending_control: VecDeque<Message>,
    clean: Arc<AtomicBool>,
    invalidate_input: Option<(u64, u16, u64)>,
    rescan: bool,
    /// 等待本轮新鲜发现结果分类的 Closed 窗口。
    closed_pending: HashSet<u64>,
    activation: activation::ActivationController,
    peer_supports_live_preview: bool,
    /// 对端是否协商 `FEAT_STANDALONE_INPUT_EPOCH`；旧版（v0.1.29）无此能力时重绑必须立即释放。
    peer_supports_input_epoch: bool,
    legacy_recovery: HashSet<(u64, u64)>,
}

/// 待发控制队列合并：只替换可覆盖状态，且必须原位保留它们的先后位置。
///
/// 根因：早期实现先 `retain` 掉旧 `AppWindowCatalogUpdate` 再 `push_back` 新目录，于是
/// “队满 + 目录变更”后队列变成 `Bound → Catalog`；查看端 `Router::bind()` 因目录缺失拒绝绑定，
/// 随后宿主又复用同一代次不再重传，窗口就永久黑屏。这里改为原位替换，目录始终在绑定之前。
pub(super) fn coalesce_pending_control(queue: &mut VecDeque<Message>, message: Message) {
    match &message {
        Message::AppWindowCatalogUpdate { .. } => {
            if let Some(slot) = queue
                .iter_mut()
                .find(|pending| matches!(pending, Message::AppWindowCatalogUpdate { .. }))
            {
                *slot = message;
                return;
            }
        }
        Message::AppWindowPauseNotice {
            window_id,
            generation,
            reason,
        } => {
            if let Some(slot) = queue.iter_mut().find(|pending| {
                matches!(
                    pending,
                    Message::AppWindowPauseNotice {
                        window_id: existing,
                        generation: existing_generation,
                        ..
                    } if existing == window_id && existing_generation == generation
                )
            }) {
                if let Message::AppWindowPauseNotice {
                    reason: existing_reason,
                    ..
                } = slot
                    && pause_is_hard(*existing_reason)
                    && !pause_is_hard(*reason)
                {
                    return;
                }
                *slot = message;
                return;
            }
        }
        _ => {}
    }
    queue.push_back(message);
}

/// 共享事件钩子并定时校准，清理回执与改窗权限都只在本次连接内有效。
pub(super) fn run(
    start: Start,
    receiver: mpsc::Receiver<Message>,
    clean: Arc<AtomicBool>,
    input: InputPumpState,
) {
    let (events, incoming) = mpsc::channel();
    let requests = events.clone();
    start.peer.set_on_display_idr_needed(Arc::new(move |slot| {
        let _ = requests.send(Event::Idr(slot));
    }));
    let owner = (
        format!(
            "{}:{}",
            start.record.peer_endpoint, start.record.logical_session_id
        ),
        start.record.session_generation,
    );
    let abr = AbrController::new(start.abr.clone());
    let peer_capabilities = start
        .orchestrator
        .peer_capabilities_ext(start.record.session_id);
    let peer_supports_live_preview =
        crate::host_net_diag::peer_supports_live_preview(peer_capabilities.as_ref());
    let peer_supports_input_epoch = peer_capabilities
        .as_ref()
        .is_some_and(|info| info.supports(nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH));
    start
        .peer
        .set_video_target_bitrate_kbps(start.config.bitrate_kbps);
    start
        .peer
        .set_video_relay_cap_policy((start.relay_cap_policy_provider)());
    let mut state = Session {
        start,
        owner,
        discovery: Discovery::default(),
        book: LaunchBook::default(),
        resolving: BTreeMap::new(),
        launches: BTreeMap::new(),
        session: WindowSession::default(),
        runners: BTreeMap::new(),
        events,
        abr,
        since: Instant::now(),
        retry: BTreeMap::new(),
        detached_restores: viewport::DetachedRestores::default(),
        viewport: None,
        viewport_intents: viewport::PendingIntents::default(),
        cpu: HashSet::new(),
        retry_attempts: BTreeMap::new(),
        capture_success: streams::CaptureSuccess::default(),
        desktop_barrier: None,
        attached: false,
        empty_since: None,
        pending_control: VecDeque::new(),
        clean,
        invalidate_input: None,
        rescan: false,
        closed_pending: HashSet::new(),
        activation: activation::ActivationController::default(),
        peer_supports_live_preview,
        peer_supports_input_epoch,
        legacy_recovery: HashSet::new(),
    };
    state.ensure_viewport();
    let mut hook = WinWindowDiscoveryAdapter::default()
        .subscribe()
        .map_err(|error| tracing::warn!(%error,"窗口订阅失败，定时校准"))
        .ok();
    let mut next_scan = Instant::now();
    let mut next_abr = Instant::now() + Duration::from_millis(250);
    while !state.start.cancel.is_cancelled() {
        state.reconcile_held_input();
        let mut refresh = Instant::now() >= next_scan;
        if let Some(source) = &hook {
            match source.recv_timeout(0) {
                Ok(event) => refresh |= event.is_some(),
                Err(error) => {
                    tracing::warn!(%error,"窗口订阅中断");
                    hook = None;
                }
            }
        }
        if let Some((id, slot, generation)) = held_window_input(state.start.record.session_id) {
            let target = state
                .session
                .bound(id, slot, generation)
                .and_then(|_| state.discovery.input(id, &state.start.cancel));
            let outcome = inspect_window_input(state.start.record.session_id, target.as_ref());
            state.apply_input_outcome(id, slot, generation, outcome);
        }
        state.flush_control();
        for event in incoming.try_iter().take(32) {
            refresh |= state.event(event);
        }
        state.poll_activation();
        if state.rescan {
            state.rescan = false;
            refresh = true;
            if let Some(source) = &hook
                && let Err(error) = source.request_rescan()
            {
                tracing::warn!(%error, "请求窗口校准失败");
            }
        }
        if refresh {
            state.scan();
            next_scan = Instant::now() + Duration::from_millis(250);
        }
        if Instant::now() >= next_abr {
            state.budget();
            next_abr = Instant::now() + Duration::from_millis(250);
        }
        state.flush_control();
        if let Some(binding) = state.invalidate_input.take() {
            input.remove_pointers_binding(binding.0, binding.1, binding.2);
            for message in receiver.try_iter().take(256) {
                if state.start.cancel.is_cancelled() {
                    break;
                }
                if nndesk_application::host::standalone_app::input_matches_binding(
                    &message, binding.0, binding.1, binding.2,
                ) {
                    continue;
                }
                state.command(message);
            }
        }
        match receiver.recv_timeout(Duration::from_millis(12)) {
            Ok(message) if !state.start.cancel.is_cancelled() => {
                let input = matches!(
                    message,
                    Message::AppWindowInput { .. } | Message::AppWindowInputEpoch { .. }
                );
                state.command(message);
                if input
                    && let Some(source) = &hook
                    && let Err(error) = source.request_rescan()
                {
                    tracing::warn!(%error,"请求窗口校准失败");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for message in input.take_pointers() {
                    if !state.start.cancel.is_cancelled() {
                        state.command(message);
                    }
                }
            }
            _ => break,
        }
    }
    state.cancel_session("SessionLoopEnded", None, "run_loop_exit");
    state.session = WindowSession::default();
    release_window_input(state.start.record.session_id);
    (state.start.withdraw)();
    state.sync();
    if let Some(mut source) = hook
        && let Err(error) = source.shutdown()
    {
        tracing::error!(%error,"关闭窗口订阅失败");
    }
    if let Some(viewport) = &mut state.viewport {
        viewport.finish(state.clean.load(Ordering::Acquire));
    }
}

/// 确认激活后的目录补发判定：校准已发布时不得重复发送目录更新。
pub(super) fn activation_catalog_fallback(published: bool, cancelled: bool) -> bool {
    !published && !cancelled
}

/// 先释放输入持键再执行置顶清理：确保停流、摘窗与退出路径立即松开按住的键位与修饰键，
/// 避免被窗口置顶恢复或系统调用延迟阻塞。
pub(super) fn release_input_then_cleanup(release_input: impl FnOnce(), cleanup_topmost: impl FnOnce()) {
    release_input();
    cleanup_topmost();
}
