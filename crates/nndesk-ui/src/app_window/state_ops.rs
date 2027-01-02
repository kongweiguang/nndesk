//! 独立应用窗交互状态查询、激活与按键处理（自 `app_window/state.rs` 拆离）。
//!
//! @author kongweiguang

use super::state::{CanvasPressOutcome, StandaloneCapturePolicy};
use super::{
    AppWindowControlState, AppWindowInputBlock, StandaloneAppWindowSnapshot,
    StandaloneAppWindowStatus,
};
use std::{cell::Cell, rc::Rc, sync::Arc};

use super::state::{Presentation, WindowInteraction};
use super::{AppWindowInputEvent, StandaloneAppWindowBridge};

impl WindowInteraction {
    pub fn new(
        snapshot: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
    ) -> Self {
        Self {
            snapshot,
            bridge,
            menu_open: false,
            focused: false,
            presentation: Presentation::default(),
            closed: false,
            capture_observer: None,
            capture_epoch: Cell::new(None),
            auto_activate_on_stream: true,
            optimistic_activating: false,
        }
    }

    /// 计算当前原生键盘钩子应执行的捕获策略，避免同 epoch 重绑期间误触发 `release_owner`。
    pub fn capture_policy(&self) -> StandaloneCapturePolicy {
        if self.accepts_input() {
            if self.snapshot.input_epoch != 0 {
                self.capture_epoch.set(Some(self.snapshot.input_epoch));
            }
            return StandaloneCapturePolicy::Active;
        }
        let same_epoch_rebind = !self.closed
            && self.focused
            && !self.menu_open
            && self.snapshot.input_epoch != 0
            && self.capture_epoch.get() == Some(self.snapshot.input_epoch)
            && self.snapshot.control_state == AppWindowControlState::Ready
            && matches!(
                self.snapshot.status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            );
        if same_epoch_rebind {
            StandaloneCapturePolicy::ReleaseOnly
        } else {
            StandaloneCapturePolicy::Inactive
        }
    }

    /// 注册三态捕获策略观察者并立即同步当前策略；组合根据此区分重绑空档与真实失活。
    pub fn set_capture_policy_observer(&mut self, observer: Rc<dyn Fn(StandaloneCapturePolicy)>) {
        let policy = self.capture_policy();
        observer(policy);
        self.capture_observer = Some(observer);
    }

    /// 向后兼容布尔观察者：仅在 `Active` 时报告允许新捕获，重绑期与失活均报告 `false`。
    pub fn set_capture_observer(&mut self, observer: Rc<dyn Fn(bool)>) {
        self.set_capture_policy_observer(Rc::new(move |policy| {
            observer(policy == StandaloneCapturePolicy::Active);
        }));
    }

    /// 在任何可能改变 `accepts_input` 的状态迁移后同步观察者，避免钩子目标过期。
    pub fn sync_capture_observer(&self) {
        self.notify_capture_observer();
    }

    /// 将当前三态捕获策略同步给已注册的原生键盘钩子观察者。
    pub(super) fn notify_capture_observer(&self) {
        let policy = self.capture_policy();
        if let Some(observer) = &self.capture_observer {
            observer(policy);
        }
    }

    /// 仅新壳或显式恢复动作重新武装一次首流自动激活，常规换代/DPI 重绑不得抢回焦点。
    pub fn arm_auto_activation(&mut self) {
        self.auto_activate_on_stream = true;
    }

    /// 当前壳到达首次可推流状态时消费一次性自动激活标记，且只在本地活跃后台态真正请求焦点。
    pub fn consume_auto_activation(&mut self) -> bool {
        if !self.auto_activate_on_stream || !self.streaming() {
            return false;
        }
        self.auto_activate_on_stream = false;
        self.focused
            && self.snapshot.control_state == AppWindowControlState::Background
            && self.begin_activation()
    }

    /// 本地活跃且已呈现画面时的软恢复胶囊状态；后台非活跃窗口保持纯实时预览无提示。
    pub fn soft_recovery_block(
        &self,
        waiting_for_frame: bool,
        activation_hint_visible: bool,
    ) -> Option<Option<AppWindowInputBlock>> {
        if !self.streaming() || waiting_for_frame || !self.focused {
            return None;
        }
        match self.snapshot.control_state {
            AppWindowControlState::Activating if activation_hint_visible => Some(None),
            AppWindowControlState::Background => Some(Some(AppWindowInputBlock::FocusLost)),
            AppWindowControlState::Blocked(block) => Some(Some(block)),
            _ => None,
        }
    }

    /// 当前控制态是否允许自动激活或恢复（后台或软阻塞）。
    pub fn can_request_activation(&self) -> bool {
        self.streaming()
            && matches!(
                self.snapshot.control_state,
                AppWindowControlState::Background | AppWindowControlState::Blocked(_)
            )
    }

    /// 本地显式激活只发一次意图并立即置为激活态，避免连续点击重复请求。
    pub fn begin_activation(&mut self) -> bool {
        if !self.can_request_activation() {
            return false;
        }
        self.snapshot.control_state = AppWindowControlState::Activating;
        self.optimistic_activating = true;
        self.capture_epoch.set(None);
        self.bridge.request_focus();
        self.notify_capture_observer();
        true
    }

    /// 是否处于本地激活进行态，供 UI 消费点击手势而不重复请求。
    pub fn activating(&self) -> bool {
        self.snapshot.control_state == AppWindowControlState::Activating
    }

    /// 当前控制资格快照，供状态测试与渲染门禁读取。
    pub fn control_state(&self) -> AppWindowControlState {
        self.snapshot.control_state
    }

    /// 画布按下统一决策：仅远端画面内的点击才可发送按下或触发激活；留白/黑边始终静默消费。
    pub fn canvas_press(
        &mut self,
        pos: Option<nndesk_session_core::NormalizedCoord>,
        button: nndesk_session_core::MouseButton,
        painted: bool,
        local_active: bool,
    ) -> CanvasPressOutcome {
        let Some(pos) = pos else {
            return CanvasPressOutcome::Consumed;
        };
        if self.accepts_input() {
            if self.press_button(pos, button) {
                return CanvasPressOutcome::Sent;
            }
            return CanvasPressOutcome::Consumed;
        }
        if self.streaming() && painted && local_active && self.focused && self.begin_activation() {
            return CanvasPressOutcome::Activate;
        }
        CanvasPressOutcome::Consumed
    }

    /// 本地系统窗口是否已激活并拥有输入资格观察者。
    pub fn focused(&self) -> bool {
        self.focused
    }

    /// 只为活跃推流提供当前绘制许可，暂停期的迟到帧不能开启输入。
    pub fn presentation(&self) -> Option<Presentation> {
        self.streaming().then(|| self.presentation.clone())
    }

    /// 关闭后拒绝所有滞留的异步任务。
    pub fn streaming(&self) -> bool {
        !self.closed && self.snapshot.status == StandaloneAppWindowStatus::Streaming
    }

    /// 焦点、遮罩、首帧与控制就绪缺一不可，窗口激活本身不等于画面就绪。
    pub fn accepts_input(&self) -> bool {
        self.streaming()
            && self.focused
            && !self.menu_open
            && self.presentation.0.get()
            && self.snapshot.control_state == AppWindowControlState::Ready
    }

    /// 普通按下只投递当前绑定，主动申请焦点会触发换代并丢失这次按键。
    pub fn press_button(
        &self,
        pos: nndesk_session_core::NormalizedCoord,
        button: nndesk_session_core::MouseButton,
    ) -> bool {
        if !self.accepts_input() {
            return false;
        }
        self.bridge.send_input(AppWindowInputEvent::Button {
            pos,
            button,
            state: nndesk_session_core::KeyState::Pressed,
        });
        true
    }

    /// 所有普通键鼠输入走同一出口，拒绝黑屏期和遮罩后的迟到事件。
    pub fn send_input(&self, event: AppWindowInputEvent) {
        if self.accepts_input() {
            self.bridge.send_input(event);
        }
    }

    /// 已登记持键的配对抬起不受首帧/Launching 普通输入门禁拦截，但仍必须属于当前连续 epoch。
    pub fn send_paired_release(&self, event: AppWindowInputEvent) {
        let paired = matches!(
            event,
            AppWindowInputEvent::Key {
                state: nndesk_session_core::KeyState::Released,
                ..
            } | AppWindowInputEvent::Button {
                state: nndesk_session_core::KeyState::Released,
                ..
            }
        );
        if paired && !self.closed && self.snapshot.input_epoch != 0 {
            self.bridge.send_input(event);
        }
    }

    /// 系统失活和 GPUI 失焦可能连续到达，按边沿释放一次。
    pub fn set_focused(&mut self, focused: bool) {
        if self.focused && !focused {
            self.release();
            self.menu_open = false;
        }
        if !focused {
            self.optimistic_activating = false;
            self.capture_epoch.set(None);
        }
        self.focused = focused;
        self.notify_capture_observer();
    }

    /// 菜单不转移系统焦点，因此显式切断修饰键序列。
    pub fn set_menu_open(&mut self, open: bool) {
        if open && !self.menu_open {
            self.release();
        }
        if open {
            self.capture_epoch.set(None);
        }
        self.menu_open = open;
        self.notify_capture_observer();
    }

    /// 清理是唯一可以越过门禁的控制事件，避免远端卡键。
    pub(super) fn release(&self) {
        if !self.closed {
            self.bridge
                .send_input(AppWindowInputEvent::ReleaseAllModifiers);
        }
    }

    /// 原生关闭、快捷键和实体析构共享幂等的解绑路径。
    pub fn close(&mut self) {
        if !self.closed {
            self.release();
            self.closed = true;
            self.optimistic_activating = false;
            self.capture_epoch.set(None);
            self.bridge.detach_and_close();
            self.notify_capture_observer();
        }
    }
}

impl super::StandaloneAppWindowView {
    /// 将原生键盘钩子目标与三态捕获策略观察者绑定，区分同 epoch 重绑等待与真实失活释放。
    pub fn set_capture_policy_observer(
        &mut self,
        observer: impl Fn(StandaloneCapturePolicy) + 'static,
    ) {
        self.interaction
            .set_capture_policy_observer(Rc::new(observer));
    }
}
