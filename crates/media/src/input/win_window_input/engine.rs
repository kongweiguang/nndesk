//! 单应用窗口输入引擎：持键账本、同窗改绑、失焦巡检与释放补偿重试闭环。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use nndesk_application::{AppError, host::standalone_app::WindowSession};
use nndesk_protocol::{AppWindowInputEvent as Event, KeyState, MouseButton};
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT;

use super::{
    HeldInput, InputBlockReason, InputDispatch, InputTarget, ResolvedWinKey, WinSendInputWorker,
    WindowGuard, WindowInputOutcome, WindowInputRebind, held, outcome_requires_release,
    outcome_to_app_error, release_error_outcome, shared_win_sendinput_worker,
};

pub struct WindowInputEngine {
    pub(super) worker: Arc<WinSendInputWorker>,
    pub(super) keys: HashSet<ResolvedWinKey>,
    pub(super) buttons: HashSet<MouseButton>,
    pub(super) held: Option<HeldInput>,
    pub(super) retry: bool,
    /// 同窗改绑后尚未收到新指针移动或按键事件前抑制旧 `mapped_rect` 比较，避免 83 Hz 假几何重扫风暴。
    pub(super) rebound_pending_pointer: bool,
}

impl Default for WindowInputEngine {
    /// 单应用窗口输入引擎默认绑定进程共享输入线程，与桌面注入及物理输入锁保持同线程契约。
    fn default() -> Self {
        Self::with_worker(shared_win_sendinput_worker())
    }
}

impl WindowInputEngine {
    /// 返回绑定的共享输入线程工作器引用（供契约测试核对与桌面注入/BlockInput 同线程）。
    pub fn worker(&self) -> &WinSendInputWorker {
        self.worker.as_ref()
    }

    /// 显式绑定输入线程工作器，供隔离测试验证持键释放逻辑而不触发真实系统输入。
    pub fn with_worker(worker: Arc<WinSendInputWorker>) -> Self {
        Self {
            worker,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            held: None,
            retry: false,
            rebound_pending_pointer: false,
        }
    }
}


impl WindowInputEngine {
    /// 从独立快照批次释放旧归属持键，部分投递后仍可幂等重试。
    pub(super) fn release_snapshot(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
    ) -> Result<(), AppError> {
        let worker = self.worker.clone();
        self.release_snapshot_with(keys, buttons, |batch| worker.dispatch_inputs(batch))
    }

    /// 可注入发送闭包的快照释放内核，供协调器与隔离测试共用同一重试逻辑。
    pub(super) fn release_snapshot_with(
        &mut self,
        keys: &mut HashSet<ResolvedWinKey>,
        buttons: &mut HashSet<MouseButton>,
        mut send: impl FnMut(Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if keys.is_empty() && buttons.is_empty() {
            return Ok(());
        }
        for attempt in 1..=3 {
            match held::release(keys, buttons, &mut send) {
                Ok(()) => return Ok(()),
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error, "重试释放交接前输入"),
            }
        }
        unreachable!()
    }
    /// 同一原生窗口换代/重槽时只改绑内部账本；旧协议零 epoch（`input_epoch == 0`）、
    /// HWND 身份变化或旧绑定不匹配均拒绝改绑，防止释放包无法路由导致远端永久卡键。
    pub fn rebind_binding(&mut self, rebind: WindowInputRebind) -> bool {
        let Some(held) = self.held.as_mut() else {
            return false;
        };
        if rebind.input_epoch == 0
            || held.input_epoch == 0
            || held.window_id != rebind.window_id
            || held.stream_slot != rebind.old_slot
            || held.generation != rebind.old_generation
            || held.handle != rebind.handle
            || held.input_epoch != rebind.input_epoch
        {
            return false;
        }
        held.stream_slot = rebind.new_slot;
        held.generation = rebind.new_generation;
        self.rebound_pending_pointer = true;
        true
    }

    /// 即使没有后续输入，也必须对拖动和长按进行失焦巡检。
    pub fn held_target(&self) -> Option<(u64, u16, u64)> {
        self.held.map(|held| held.binding())
    }

    /// 先核验绑定，再检测桌面和遮挡；几何变化仅保留持键待重扫，安全失败立即释放。
    pub fn inspect(&mut self, target: Option<&InputTarget>) -> WindowInputOutcome {
        let Some(held) = self.held else {
            return WindowInputOutcome::Ignored;
        };
        let status = match target {
            None => Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            )),
            Some(target) => target.inspect_held(
                held.point,
                (!self.buttons.is_empty() && !self.rebound_pending_pointer)
                    .then_some(held.mapped_rect),
                self.buttons.is_empty(),
            ),
        };
        if status == Err(WindowInputOutcome::GeometryChanged) {
            return WindowInputOutcome::GeometryChanged;
        }
        if status.is_ok() && !self.retry {
            return WindowInputOutcome::Ignored;
        }
        let released = self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        });
        match (status, released) {
            (Ok(()), Ok(())) => WindowInputOutcome::Ignored,
            (Ok(()), Err(error)) => release_error_outcome(error),
            (Err(outcome), Ok(())) => outcome,
            (Err(outcome), Err(error)) => {
                if matches!(outcome, WindowInputOutcome::HardPause(_)) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// 失败保留原集合并锁住后续注入，限定重试次数避免关停卡死。
    pub fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.release_with(|worker, batch| {
            worker
                .guarded(batch, || Ok(()))
                .map_err(outcome_to_app_error)
        })
    }

    /// 允许测试替换系统调用，生产与回归共用同一份原子持键记账。
    pub(super) fn release_with(
        &mut self,
        mut send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        if self.keys.is_empty() && self.buttons.is_empty() {
            self.held = None;
            self.retry = false;
            self.rebound_pending_pointer = false;
            return Ok(());
        }
        self.retry = true;
        for attempt in 1..=3 {
            match held::release(&mut self.keys, &mut self.buttons, |batch| {
                send(&self.worker, batch)
            }) {
                Ok(()) => {
                    self.retry = false;
                    self.held = None;
                    self.rebound_pending_pointer = false;
                    return Ok(());
                }
                Err(error) if attempt == 3 => return Err(error),
                Err(error) => tracing::warn!(%error,"重试释放窗口输入"),
            }
        }
        unreachable!()
    }

    /// worker 最终失败后确定性补偿；失败保留待释放账本，成功才清零并报告释放完成。
    pub(super) fn compensate_release_with(
        &mut self,
        outcome: WindowInputOutcome,
        send: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        match self.release_with(send) {
            Ok(()) => WindowInputOutcome::Injected,
            Err(error) => {
                tracing::warn!(%error, "窗口释放补偿失败，保留账本等待确定性重试");
                if outcome_requires_release(outcome) {
                    outcome
                } else {
                    release_error_outcome(error)
                }
            }
        }
    }

    /// 绑定不符直接丢弃，不能借旧事件释放新窗口的持键。
    ///
    /// 只有精确绑定或同一 input_epoch 的连续别名才能释放；跨连接、暂停和撤权旧事件一律拒绝。
    pub fn inject(
        &mut self,
        session: &WindowSession,
        target: InputTarget,
        slot: u16,
        generation: u64,
        input_epoch: u64,
        event: Event,
    ) -> WindowInputOutcome {
        let worker = self.worker.clone();
        let release_worker = self.worker.clone();
        self.inject_with_hooks(
            session,
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            move |batch, guard| worker.guarded(batch, guard),
            move |_, batch| {
                release_worker
                    .guarded(batch, || Ok(()))
                    .map_err(outcome_to_app_error)
            },
        )
    }

    /// 共用注入校验与账本内核，允许隔离测试替换最终 `SendInput` 派发与释放补偿。
    pub(super) fn inject_with_hooks(
        &mut self,
        session: &WindowSession,
        dispatch: InputDispatch,
        guard: impl FnMut(Vec<INPUT>, WindowGuard) -> Result<(), WindowInputOutcome>,
        mut compensate: impl FnMut(&WinSendInputWorker, Vec<INPUT>) -> Result<(), AppError>,
    ) -> WindowInputOutcome {
        let InputDispatch {
            target,
            slot,
            generation,
            input_epoch,
            event,
        } = dispatch;
        let id = target.window.window_id;
        let handle = target.window.token.handle.0;
        let is_release = matches!(
            event,
            Event::ReleaseAll
                | Event::Key {
                    state: KeyState::Released,
                    ..
                }
                | Event::Button {
                    state: KeyState::Released,
                    ..
                }
        );
        let exact_bound = session.bound(id, slot, generation) == Some(&target.window);
        let release_route = (is_release && input_epoch != 0)
            .then(|| session.resolve_input_route(id, slot, generation, input_epoch, &target.window))
            .flatten();
        let epoch_valid = input_epoch == 0 || session.input_epoch(id) == Some(input_epoch);
        if !epoch_valid || (!exact_bound && release_route.is_none()) {
            return WindowInputOutcome::Ignored;
        }
        if is_release
            && self.held.is_some_and(|held| {
                held.window_id != id || held.handle != handle || held.input_epoch != input_epoch
            })
        {
            return WindowInputOutcome::Ignored;
        }
        let (slot, generation, input_epoch) = release_route
            .map_or((slot, generation, input_epoch), |route| {
                (route.stream_slot, route.generation, route.input_epoch)
            });
        // 合法连续重绑只改写账本绑定，配对抬键仍走专用释放路径而非全释放。
        if is_release
            && let Some(held) = &mut self.held
            && held.window_id == id
            && held.handle == handle
            && held.input_epoch == input_epoch
        {
            held.stream_slot = slot;
            held.generation = generation;
        }
        if event == Event::ReleaseAll {
            // ReleaseAll 不读取几何，但仍执行实例、桌面、权限与归属校验，并保证账本归零。
            let validation = target
                .check_environment()
                .and_then(|()| target.check_foreground());
            return match (
                validation,
                self.release_with(|worker, batch| compensate(worker, batch)),
            ) {
                (Ok(()), Ok(())) => WindowInputOutcome::Injected,
                (Err(outcome), Ok(())) => outcome,
                (_, Err(error)) => release_error_outcome(error),
            };
        }
        let held_epoch_changed = self
            .held
            .is_some_and(|held| held.input_epoch != input_epoch);
        if self.retry
            || held_epoch_changed
            || self
                .held_target()
                .is_some_and(|old| old != (id, slot, generation))
        {
            if let Err(error) = self.release_with(|worker, batch| compensate(worker, batch)) {
                return release_error_outcome(error);
            }
            if is_release && self.keys.is_empty() && self.buttons.is_empty() {
                return WindowInputOutcome::Injected;
            }
        }
        let outcome = self.send_with_hooks(
            InputDispatch {
                target,
                slot,
                generation,
                input_epoch,
                event,
            },
            guard,
            |worker, batch| compensate(worker, batch),
        );
        if outcome_requires_release(outcome)
            && let Err(error) = self.release_with(|worker, batch| compensate(worker, batch))
        {
            tracing::warn!(%error, "窗口输入受阻后释放持键失败");
        }
        outcome
    }

}
