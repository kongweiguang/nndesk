//! 独立窗口快照和呈现门禁，不依赖平台事件循环。
//! @author kongweiguang

use std::{cell::Cell, rc::Rc, sync::Arc};

use super::{AppWindowInputEvent, StandaloneAppWindowBridge};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppWindowCandidate {
    pub window_id: u64,
    pub title: String,
}

/// 软输入阻塞原因，独立于视频流状态，用于保留实时画面并显示紧凑恢复入口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowInputBlock {
    #[default]
    FocusLost,
    Occluded,
    ObstructionPersistent,
}

/// 独立窗口当前的控制资格；Background 为后台预览，Ready 才允许转发输入。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowControlState {
    #[default]
    Background,
    Activating,
    Ready,
    Blocked(AppWindowInputBlock),
}

/// 独立应用捕获观察者策略：区分正常捕获、同 epoch 重绑仅配对释放与彻底失活。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StandaloneCapturePolicy {
    /// `accepts_input() == true`：捕获新按键/快捷键与配对释放。
    Active,
    /// 同 `input_epoch` 重绑等待首帧期间：暂停新捕获，保留 `owned_down` 供物理松开配对。
    ReleaseOnly,
    /// 失焦、菜单打开、软/硬暂停、撤权、断连、epoch 变更或关闭：立即释放全部持键。
    #[default]
    Inactive,
}

/// 画布按下手势的处理结果：正常发送按下、触发一次激活并吞掉整次点击，或静默吞掉。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasPressOutcome {
    Sent,
    Activate,
    Consumed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppWindowQualityPreset {
    #[default]
    Auto,
    Smooth,
    Balanced,
    High,
}

/// 独立窗口本地动作（由底层钩子或 GPUI 回退路径统一派发，不干扰远端应用进程）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandaloneAppLocalAction {
    /// 打开/关闭本地应用菜单（`Ctrl+Alt+M`）。
    ToggleMenu,
    /// 本地解绑并关闭窗口，保留远端应用（`Alt+F4`）。
    DetachWindow,
    /// 切换本地窗口全屏（`Ctrl+Alt+F` / `F11`）。
    ToggleFullscreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppWindowPauseReason {
    Minimized,
    Occluded,
    FocusLost,
    UacOrSecureDesktop,
    Locked,
    BudgetSuspended,
    CaptureError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandaloneAppWindowStatus {
    Connecting {
        stage: String,
    },
    Launching {
        app_name: String,
        can_cancel: bool,
    },
    SelectCandidate {
        app_name: String,
        candidates: Vec<AppWindowCandidate>,
    },
    Streaming,
    Paused {
        reason: AppWindowPauseReason,
        can_restore: bool,
    },
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
    },
    RemoteClosed {
        app_name: String,
    },
    Conflict {
        message: String,
    },
    UpgradeRequired {
        message: String,
    },
    SessionEnded {
        message: String,
    },
    LaunchFailed {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl Default for StandaloneAppWindowStatus {
    /// 初始状态没有窗口绑定和呈现许可，不能提前投递输入。
    fn default() -> Self {
        Self::Connecting {
            stage: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StandaloneAppWindowSnapshot {
    pub status: StandaloneAppWindowStatus,
    pub window_id: u64,
    pub stream_slot: Option<u16>,
    pub generation: u64,
    /// 输入所有权连续代次；与视频 `(stream_slot, generation)` 正交，终止边界必须改变。
    pub input_epoch: u64,
    pub app_name: String,
    pub window_title: String,
    pub device_name: String,
    pub icon_png: Option<Arc<[u8]>>,
    pub quality_preset: AppWindowQualityPreset,
    pub clipboard_enabled: bool,
    pub rtt_ms: Option<u32>,
    pub fps: Option<u32>,
    pub path_label: String,
    pub remote_width: u32,
    pub remote_height: u32,
    pub dpi_scale_percent: u16,
    pub can_restore_original_bounds: bool,
    pub control_state: AppWindowControlState,
}

impl StandaloneAppWindowSnapshot {
    /// 槽位会被复用，帧和输入必须同时匹配窗口、槽位与代次。
    pub fn binding(&self) -> (u64, Option<u16>, u64) {
        (self.window_id, self.stream_slot, self.generation)
    }

    /// 只依据查看端显式分配的 `input_epoch` 判断连续重绑，不再从两次状态差异猜测所有权。
    /// 视频绑定变化仍然独立强制重新呈现首帧。
    pub fn is_same_window_rebind(&self, next: &Self) -> bool {
        let rebindable = |status: &StandaloneAppWindowStatus| {
            matches!(
                status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            )
        };
        self.input_epoch != 0
            && self.input_epoch == next.input_epoch
            && self.window_id != 0
            && self.window_id == next.window_id
            && self.binding() != next.binding()
            && rebindable(&self.status)
            && rebindable(&next.status)
    }
}

#[derive(Clone, Default)]
pub struct Presentation(pub(super) Rc<Cell<bool>>);

impl Presentation {
    /// 只有成功完成画布绘制才置位；旧绘制闭包持有的是旧代次的独立标志。
    pub fn mark_painted(&self) {
        self.0.set(true);
    }

    /// 首帧状态独立于本地焦点，避免未激活窗口一直显示等待遮罩。
    pub fn is_painted(&self) -> bool {
        self.0.get()
    }

    /// 延迟绘制回调只允许影响它所属的代次。
    pub fn same_generation(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// 一次原子快照提交的正交副作用；调用方不得把输入连续性当成首帧许可。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotTransition {
    pub presentation_reset: bool,
    pub input_reset: bool,
    /// 视图层已安装新首帧计时器后才可执行的自动激活，避免同步桥回调抢先请求。
    pub auto_activation: bool,
}

pub struct WindowInteraction {
    pub(super) bridge: Arc<dyn StandaloneAppWindowBridge>,
    pub(super) snapshot: StandaloneAppWindowSnapshot,
    pub(super) menu_open: bool,
    pub(super) focused: bool,
    pub(super) presentation: Presentation,
    pub(super) closed: bool,
    pub(super) capture_observer: Option<Rc<dyn Fn(StandaloneCapturePolicy)>>,
    /// 已建立激活捕获的连续输入代次，用于在同 epoch 重绑等待首帧期间保持 `ReleaseOnly`。
    pub(super) capture_epoch: Cell<Option<u64>>,
    pub(super) auto_activate_on_stream: bool,
    /// 标记本地刚发起且尚未被主导端快照确认的乐观激活，仅用于挡住同焦点的在途旧 Background。
    pub(super) optimistic_activating: bool,
}

impl WindowInteraction {
    /// 旧候选行可能在新请求后才收到点击；必须同时校验桥和当前候选集合。
    pub fn select_candidate_from(
        &self,
        bridge: &Arc<dyn StandaloneAppWindowBridge>,
        window_id: u64,
    ) -> bool {
        if self.closed || !Arc::ptr_eq(&self.bridge, bridge) {
            return false;
        }
        if let StandaloneAppWindowStatus::SelectCandidate { candidates, .. } = &self.snapshot.status
            && candidates
                .iter()
                .any(|candidate| candidate.window_id == window_id)
        {
            bridge.select_candidate(window_id);
            return true;
        }
        false
    }

    /// 计算快照副作用：输入 epoch 负责持键连续性，视频 binding/status 负责首帧许可。
    fn plan_snapshot(
        &self,
        next: &StandaloneAppWindowSnapshot,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        let binding_changed = self.snapshot.binding() != next.binding();
        let status_changed = self.snapshot.status != next.status;
        let rebindable = |status: &StandaloneAppWindowStatus| {
            matches!(
                status,
                StandaloneAppWindowStatus::Streaming | StandaloneAppWindowStatus::Launching { .. }
            )
        };
        let preserve_input = self.snapshot.input_epoch != 0
            && self.snapshot.input_epoch == next.input_epoch
            && self.snapshot.window_id == next.window_id
            && rebindable(&self.snapshot.status)
            && rebindable(&next.status);
        let continuity_changed = binding_changed
            || status_changed
            || self.snapshot.input_epoch != next.input_epoch
            || self.snapshot.window_id != next.window_id;
        let leaving_ready = self.snapshot.control_state == AppWindowControlState::Ready
            && next.control_state != AppWindowControlState::Ready;
        SnapshotTransition {
            presentation_reset: force_presentation_reset || binding_changed || status_changed,
            input_reset: force_input_reset
                || leaving_ready
                || (continuity_changed && !preserve_input),
            auto_activation: false,
        }
    }

    /// 原子提交桥接与快照：先在旧桥完成必要的释放，再安装新桥并触发自动激活。
    /// 同一连续 epoch 可以保留持键，但任何新视频绑定都获得全新 presentation。
    pub fn apply_binding(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        self.apply_binding_impl(
            next,
            bridge,
            force_input_reset,
            force_presentation_reset,
            false,
        )
    }

    /// 视图专用入口：保留自动激活标记，由调用方安装首帧计时后再消费。
    pub(super) fn apply_binding_deferred(
        &mut self,
        next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
    ) -> SnapshotTransition {
        self.apply_binding_impl(
            next,
            bridge,
            force_input_reset,
            force_presentation_reset,
            true,
        )
    }

    /// 原子安装桥和快照；是否立即消费自动激活由调用方按计时器顺序显式选择。
    fn apply_binding_impl(
        &mut self,
        mut next: StandaloneAppWindowSnapshot,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        force_input_reset: bool,
        force_presentation_reset: bool,
        defer_auto_activation: bool,
    ) -> SnapshotTransition {
        let mut transition = self.plan_snapshot(&next, force_input_reset, force_presentation_reset);
        if self.optimistic_activating && !transition.presentation_reset && !transition.input_reset {
            if self.focused
                && next.status == StandaloneAppWindowStatus::Streaming
                && next.control_state == AppWindowControlState::Background
            {
                next.control_state = AppWindowControlState::Activating;
            } else {
                self.optimistic_activating = false;
            }
        }
        let was_streaming = self.streaming();
        let was_accepting = self.accepts_input();
        if !self.closed && was_streaming && transition.input_reset {
            self.bridge
                .send_input(AppWindowInputEvent::ReleaseAllModifiers);
        }
        if transition.input_reset {
            self.capture_epoch.set(None);
        } else if was_accepting && self.snapshot.input_epoch != 0 {
            self.capture_epoch.set(Some(self.snapshot.input_epoch));
        }
        if transition.input_reset || transition.presentation_reset {
            self.optimistic_activating = false;
        }
        if transition.presentation_reset {
            self.presentation = Presentation::default();
            self.menu_open = false;
        }
        self.bridge = bridge;
        self.snapshot = next;
        if transition.input_reset && self.accepts_input() {
            // 极少数 `input_reset` 但 `accepts_input` 仍为真的过渡，先显式发出 Inactive 释放旧 owner 持键。
            if let Some(observer) = &self.capture_observer {
                observer(StandaloneCapturePolicy::Inactive);
            }
        }
        self.notify_capture_observer();
        transition.auto_activation =
            defer_auto_activation && self.auto_activate_on_stream && self.streaming();
        if !defer_auto_activation {
            let _ = self.consume_auto_activation();
        }
        transition
    }

    /// 兼容现有调用方，返回是否重置呈现；需要完整副作用时使用 `apply_snapshot_transition`。
    pub fn apply_snapshot(&mut self, next: StandaloneAppWindowSnapshot) -> bool {
        self.apply_snapshot_transition(next).presentation_reset
    }

    /// 以当前桥原子更新快照，并把输入与呈现副作用显式返回给视图层。
    pub fn apply_snapshot_transition(
        &mut self,
        next: StandaloneAppWindowSnapshot,
    ) -> SnapshotTransition {
        let bridge = self.bridge.clone();
        self.apply_binding(next, bridge, false, false)
    }

    /// 显式换桥表示旧绑定终止；连续重绑应改用携带同一 epoch 的 `apply_binding`。
    pub fn replace_bridge(&mut self, bridge: Arc<dyn StandaloneAppWindowBridge>) -> bool {
        if Arc::ptr_eq(&self.bridge, &bridge) {
            return false;
        }
        let snapshot = self.snapshot.clone();
        self.apply_binding(snapshot, bridge, true, true);
        true
    }

    /// 保留旧入口供兼容调用；`preserve_input` 只影响持键，绝不继承旧首帧许可。
    pub fn replace_bridge_with_flag(
        &mut self,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        preserve_input: bool,
    ) -> bool {
        if Arc::ptr_eq(&self.bridge, &bridge) {
            return false;
        }
        let snapshot = self.snapshot.clone();
        self.apply_binding(snapshot, bridge, !preserve_input, true);
        true
    }

}

