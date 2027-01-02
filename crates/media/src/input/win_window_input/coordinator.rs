//! 全局串行输入归属协调器及桌面/单应用跨归属切换入口。
//!
//! 设计原因：将 `SHARED_INPUT` 互斥锁守卫、跨归属释放顺序与预检逻辑集中在单一模块，
//! 确保迟到释放事件绝不抢走当前前台归属。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use nndesk_application::{AppError, host::standalone_app::WindowSession};
use nndesk_domain::SessionId;
use nndesk_protocol::{AppWindowInputEvent as Event, MouseButton};

use super::{
    InputBlockReason, InputDispatch, InputOwner, InputTarget, ResolvedWinKey, WinSendInputWorker,
    WindowInputEngine, WindowInputOutcome, WindowInputRebind, claims_input_ownership,
    outcome_to_app_error,
};

/// 全局串行输入归属与注入协调器；锁只跨越单次同步状态转换/注入，绝不跨 `.await` 或会话寿命持有。
pub struct InputCoordinator {
    pub(super) owner: InputOwner,
    pub(super) app: WindowInputEngine,
    pub(super) desktop_held: Option<(InputOwner, HashSet<ResolvedWinKey>, HashSet<MouseButton>)>,
    pub(super) epoch: u64,
}

impl Default for InputCoordinator {
    /// 创建独立隔离的输入归属协调器实例，供测试或隔离上下文验证状态转换。
    fn default() -> Self {
        Self {
            owner: InputOwner::None,
            app: WindowInputEngine::with_worker(Arc::new(WinSendInputWorker::new())),
            desktop_held: None,
            epoch: 0,
        }
    }
}

static SHARED_INPUT: OnceLock<Mutex<InputCoordinator>> = OnceLock::new();

/// 取得全局输入归属协调器锁，锁只覆盖单次同步状态转换或注入，不跨异步边界。
fn coordinator() -> MutexGuard<'static, InputCoordinator> {
    SHARED_INPUT
        .get_or_init(|| {
            Mutex::new(InputCoordinator {
                owner: InputOwner::None,
                app: WindowInputEngine::default(),
                desktop_held: None,
                epoch: 0,
            })
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// 为桌面注入器分配唯一会话归属；同一进程内多个桌面连接互不冒领。
pub(in crate::input) fn desktop_input_owner() -> InputOwner {
    InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    }
}

impl InputCoordinator {
    /// 切换归属前完整释放前任持键/按钮，失败则保持原归属阻塞新注入，防止残留按键跨会话卡住。
    fn transition_locked(&mut self, next: &InputOwner) -> Result<bool, AppError> {
        self.transition_with(
            next,
            |app| app.release_all_modifiers(),
            |app, keys, buttons| app.release_snapshot(keys, buttons),
        )
    }

    /// 可注入释放操作的归属切换内核，供回归测试验证失败保留与释放顺序而不触碰真实系统输入。
    pub(super) fn transition_with(
        &mut self,
        next: &InputOwner,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if self.owner == *next {
            return Ok(false);
        }
        match &self.owner {
            InputOwner::None => {}
            InputOwner::AppWindow { .. } => release_app(&mut self.app)?,
            InputOwner::Desktop { .. } => {
                if let Some((held_owner, mut keys, mut buttons)) = self.desktop_held.take()
                    && held_owner == self.owner
                    && let Err(error) = release_desktop(&mut self.app, &mut keys, &mut buttons)
                {
                    self.desktop_held = Some((held_owner, keys, buttons));
                    return Err(error);
                }
            }
        }
        self.owner = next.clone();
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 应用窗口事件的归属决策与注入内核（可注入释放与注入闭包，供回归测试复现迟到事件）。
    ///
    /// 决策顺序是根因修复点：先看事件是否允许接管（释放类一律不允许），再看目标是否通过前台预检，
    /// 最后才驱逐现有归属。
    pub(super) fn dispatch_app_event_with(
        &mut self,
        owner: &InputOwner,
        event: &Event,
        eligible: bool,
        mut release_app: impl FnMut(&mut WindowInputEngine) -> Result<(), AppError>,
        mut release_desktop: impl FnMut(
            &mut WindowInputEngine,
            &mut HashSet<ResolvedWinKey>,
            &mut HashSet<MouseButton>,
        ) -> Result<(), AppError>,
        inject: impl FnOnce(&mut WindowInputEngine) -> WindowInputOutcome,
    ) -> WindowInputOutcome {
        if self.owner != *owner {
            if *event == Event::ReleaseAll || !eligible {
                return WindowInputOutcome::Ignored;
            }
            if self
                .transition_with(owner, &mut release_app, &mut release_desktop)
                .is_err()
            {
                return WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied);
            }
        }
        inject(&mut self.app)
    }

    /// 仅释放属于指定应用会话的当前归属；可注入释放操作便于测试确认桌面归属不受影响。
    pub(super) fn release_app_session_with(
        &mut self,
        session_id: SessionId,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of(session_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 仅释放属于指定应用会话且指定窗口的当前归属，同会话兄弟窗口与桌面持键均不受影响。
    pub(super) fn release_app_window_with(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        release_app: impl FnOnce(&mut WindowInputEngine) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        if !self.owner.is_app_window_of_window(session_id, window_id) {
            return Ok(false);
        }
        release_app(&mut self.app)?;
        self.owner = InputOwner::None;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    /// 返回当前属于该应用会话的持键绑定三元组，用于多窗口隔离与重绑验证。
    pub fn held_window_input(&self, session_id: SessionId) -> Option<(u64, u16, u64)> {
        self.owner
            .is_app_window_of(session_id)
            .then(|| self.app.held_target())
            .flatten()
    }

    /// 返回当前活跃输入归属引用，供多窗口及跨会话隔离测试核验。
    pub fn owner(&self) -> &InputOwner {
        &self.owner
    }

    /// 隔离上下文注入入口：沿完整生产路由校验与账本更新，仅将最终系统批注入替换为回调。
    pub fn inject_app_with_sink(
        &mut self,
        owner: InputOwner,
        session: &WindowSession,
        dispatch: InputDispatch,
        dispatch_batch: impl FnMut(usize) -> Result<(), WindowInputOutcome>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        if self.owner != owner
            && let Err(outcome) =
                precheck_takeover_target(session, &target, slot, generation, &event)
        {
            return outcome;
        }
        let inject_event = event.clone();
        let dispatch_cell = std::cell::RefCell::new(dispatch_batch);
        self.dispatch_app_event_with(
            &owner,
            &event,
            true,
            |app| {
                app.release_with(|_, batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app, keys, buttons| {
                app.release_snapshot_with(keys, buttons, |batch| {
                    (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                })
            },
            |app| {
                app.inject_with_hooks(
                    session,
                    InputDispatch {
                        target,
                        slot,
                        generation,
                        input_epoch,
                        event: inject_event,
                    },
                    |batch, verify| {
                        verify()?;
                        (dispatch_cell.borrow_mut())(batch.len())
                    },
                    |_, batch| {
                        (dispatch_cell.borrow_mut())(batch.len()).map_err(outcome_to_app_error)
                    },
                )
            },
        )
    }

    /// 隔离上下文按 `(session_id, window_id)` 定向释放持键，回调返回实际释放的 `INPUT` 条数。
    pub fn release_app_window_with_sink(
        &mut self,
        session_id: SessionId,
        window_id: u64,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_window_with(session_id, window_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// 隔离上下文按 `session_id` 会话级释放持键，用于锁屏/安全桌面与会话关闭校验。
    pub fn release_app_session_with_sink(
        &mut self,
        session_id: SessionId,
        mut on_release: impl FnMut(usize) -> Result<(), AppError>,
    ) -> Result<bool, AppError> {
        self.release_app_session_with(session_id, |app| {
            app.release_with(|_, batch| on_release(batch.len()))
        })
    }

    /// 同一原生窗因尺寸/DPI 世代或槽位重绑时在归属内改绑持键账本，不触发任何合成释放。
    pub fn rebind_app_window(&mut self, session_id: SessionId, rebind: WindowInputRebind) -> bool {
        let InputOwner::AppWindow {
            session_id: owner_session,
            window_id: owner_window,
            generation: owner_generation,
        } = &mut self.owner
        else {
            return false;
        };
        if *owner_session != session_id
            || *owner_window != rebind.window_id
            || *owner_generation != rebind.old_generation
        {
            return false;
        }
        if !self.app.rebind_binding(rebind) {
            return false;
        }
        *owner_generation = rebind.new_generation;
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// 仅在当前归属仍为调用方时同步桌面持键快照，供下次切换释放。
    fn sync_desktop_held(
        &mut self,
        owner: &InputOwner,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        if self.owner != *owner {
            return;
        }
        if keys.is_empty() && buttons.is_empty() {
            self.desktop_held = None;
        } else {
            self.desktop_held = Some((owner.clone(), keys.clone(), buttons.clone()));
        }
    }
}

/// 桌面注入守卫：进入时确保当前归属并返回是否需要清理本地陈旧账本。
pub(in crate::input) struct DesktopInputGuard {
    inner: MutexGuard<'static, InputCoordinator>,
    reset: bool,
}

impl DesktopInputGuard {
    /// 当另一归属曾介入并释放旧持键后，注入器必须清空本地陈旧按下集再处理新事件。
    pub(in crate::input) fn reset_local(&self) -> bool {
        self.reset
    }

    /// 单次同步注入结束后提交当前持键快照，供归属切换时释放。
    pub(in crate::input) fn sync_held(
        &mut self,
        keys: &HashSet<ResolvedWinKey>,
        buttons: &HashSet<MouseButton>,
    ) {
        let owner = self.inner.owner.clone();
        self.inner.sync_desktop_held(&owner, keys, buttons);
    }
}

/// 桌面注入操作进入当前归属；释放失败时拒绝注入并保留原归属等待重试。
pub(in crate::input) fn enter_desktop_input(
    owner: &InputOwner,
) -> Result<DesktopInputGuard, AppError> {
    let mut inner = coordinator();
    let reset = inner.transition_locked(owner)?;
    Ok(DesktopInputGuard { inner, reset })
}

/// 仅在调用方已是当前归属时取得释放守卫，避免非前台桌面断开时抢走 RemoteApp 输入。
pub(in crate::input) fn enter_desktop_input_if_owner(
    owner: &InputOwner,
) -> Option<DesktopInputGuard> {
    let inner = coordinator();
    (inner.owner == *owner).then_some(DesktopInputGuard {
        inner,
        reset: false,
    })
}

/// 桌面注入器销毁时仅释放自己持有的归属，绝不影响正在使用的 RemoteApp 归属。
pub(in crate::input) fn release_desktop_input(
    owner: &InputOwner,
    keys: &HashSet<ResolvedWinKey>,
    buttons: &HashSet<MouseButton>,
) {
    let mut inner = coordinator();
    if inner.owner != *owner {
        return;
    }
    if !keys.is_empty() || !buttons.is_empty() {
        let mut keys = keys.clone();
        let mut buttons = buttons.clone();
        if let Err(error) = inner.app.release_snapshot(&mut keys, &mut buttons) {
            tracing::warn!(%error, "释放桌面持键失败，保留归属等待下次交接重试");
            inner.desktop_held = Some((owner.clone(), keys, buttons));
            return;
        }
    }
    inner.desktop_held = None;
    inner.owner = InputOwner::None;
    inner.epoch = inner.epoch.wrapping_add(1);
}

/// 跨归属接管前按绑定、夺权事件语义与实时几何预检目标，避免移动后旧外框在预检阶段误报 `GeometryChanged`，
/// 同时保留未改写的原始 `target` 供后续 `session.bound` 精确绑定核验。
fn precheck_takeover_target(
    session: &WindowSession,
    target: &InputTarget,
    slot: u16,
    generation: u64,
    event: &Event,
) -> Result<(), WindowInputOutcome> {
    let window_id = target.window.window_id;
    if session.bound(window_id, slot, generation) != Some(&target.window) {
        return Err(WindowInputOutcome::Ignored);
    }
    if !claims_input_ownership(event) {
        return Err(WindowInputOutcome::Ignored);
    }
    let mut refreshed = target.clone();
    refreshed.refresh_geometry()?;
    refreshed.check_event(event)?;
    Ok(())
}

/// 应用窗口输入按当前事件窗口原子进入归属；迟到释放绝不得抢走当前前台归属。
///
/// 设计约束（根因）：早期实现在尚未校验事件语义与目标前台状态前就调用 `transition_locked`，
/// 于是旧的 RemoteApp 会话失焦后延迟到达的 `ReleaseAll` / 抬键 / 鼠标抬起，会把自己重新变成
/// 输入归属并释放当前桌面会话按住的 Ctrl，导致后续 `Ctrl+V` 退化为普通 `V`。这里把“取得归属”
/// 与“处理事件”彻底分开。
pub fn inject_window_input(
    owner: InputOwner,
    session: &WindowSession,
    target: InputTarget,
    slot: u16,
    generation: u64,
    input_epoch: u64,
    event: Event,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if inner.owner != owner
        && let Err(outcome) = precheck_takeover_target(session, &target, slot, generation, &event)
    {
        return outcome;
    }
    let inject_event = event.clone();
    inner.dispatch_app_event_with(
        &owner,
        &event,
        true,
        |app| app.release_all_modifiers(),
        |app, keys, buttons| app.release_snapshot(keys, buttons),
        |app| app.inject(session, target, slot, generation, input_epoch, inject_event),
    )
}

/// 仅当当前归属属于该单应用会话时巡检其持键；桌面控制期间不干扰远程桌面。
pub fn inspect_window_input(
    session_id: SessionId,
    target: Option<&InputTarget>,
) -> WindowInputOutcome {
    let mut inner = coordinator();
    if !inner.owner.is_app_window_of(session_id) {
        return WindowInputOutcome::Ignored;
    }
    inner.app.inspect(target)
}

/// 同窗几何/DPI 换代或槽位重绑时改绑持键绑定，HWND 身份变化或非当前归属时返回否由宿主释放。
pub fn rebind_window_input(session_id: SessionId, rebind: WindowInputRebind) -> bool {
    let mut inner = coordinator();
    inner.rebind_app_window(session_id, rebind)
}

/// 返回当前属于该单应用会话的持键绑定三元组，其他归属持键不会泄漏给本会话。
pub fn held_window_input(session_id: SessionId) -> Option<(u64, u16, u64)> {
    let inner = coordinator();
    inner
        .owner
        .is_app_window_of(session_id)
        .then(|| inner.app.held_target())
        .flatten()
}

/// 关闭单应用仅撤销并释放自己的持键归属；若当前正由桌面持有则保持不动。
pub fn release_window_input(session_id: SessionId) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_session_with(session_id, |app| app.release_all_modifiers())
    {
        tracing::error!(%error, %session_id, "窗口持键释放失败，保留归属等待下次切换重试");
    }
}

/// 单窗口暂停或旧协议换代失败时，原子校验 `(session_id, window_id)` 后仅释放该窗口持键，
/// 绝不误清同会话其他活跃窗口或并存桌面的持键。
pub fn release_window_input_for_window(session_id: SessionId, window_id: u64) {
    let mut inner = coordinator();
    if let Err(error) =
        inner.release_app_window_with(session_id, window_id, |app| app.release_all_modifiers())
    {
        tracing::error!(
            %error,
            %session_id,
            window_id,
            "单窗口持键释放失败，保留归属等待下次切换重试"
        );
    }
}
