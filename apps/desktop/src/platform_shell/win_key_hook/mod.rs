//! Windows 低级系统键盘钩子（`WH_KEYBOARD_LL`）：统一精确 HWND 绑定的物理键盘捕获模型。
//!
//! 设计原因：
//! - 在桌面远控画布与 RemoteApp 窗口聚焦且满足捕获条件时，统一接管修饰键、`Ctrl/Alt/Win` 组合键与功能键，
//!   经 `win_scancode_to_hid` 规范映射后按物理按下/抬起顺序转发到远端并抑制本地应用/热键/GPUI 重复消费；
//! - 未修饰文本/导航键继续透传给 GPUI，保留中文 IME 与 Unicode 输入链路；
//! - 保留 `classify_system_hook_key` / `resolve_intercepted_hook_events` 等旧纯函数于 `legacy` 子模块供既有回归测试直接复用。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use nndesk_proto::{ReliableInputEvent, SessionId};
use nndesk_ui::app_window::StandaloneCapturePolicy;

#[path = "../win_key_hook_capture/mod.rs"]
mod capture;
mod legacy;

pub use capture::{
    HookCaptureDecision, HookCaptureState, HookKeyDelivery, HookKeyRoute, HookLocalAction,
    KeyboardCaptureMode, KeyboardCaptureTarget, classify_captured_key, is_modifier_hid,
    is_paste_forward_event, is_paste_forward_event_for_policy, is_paste_key_hid, is_win_modifier,
    modifier_flags_from_phys, normalize_hook_scancode, prepare_hook_event_for_policy,
    remap_hook_event_for_policy, vk_code_to_hid_usage,
};
pub use legacy::{
    build_hook_modifiers, build_non_modifier_release_events, classify_system_hook_key,
    is_local_reserved_ctrl_alt_vk, resolve_intercepted_hook_events,
};

/// 供 `win_key_hook` 转发拦截到的可靠键盘事件的回调类型。
type InputSender = Arc<dyn Fn(ReliableInputEvent) + Send + Sync>;

/// 本地保留动作回调（由组合根转换为 GPUI 主线程动作，钩子线程只投递不阻塞）。
type LocalActionHandler = Arc<dyn Fn(HookLocalAction) + Send + Sync>;

/// 单个已注册远控会话/窗口在全局钩子表中的运行状态。
struct HookSessionEntry {
    target: KeyboardCaptureTarget,
    send_input: InputSender,
    local_action: LocalActionHandler,
}

/// 进程级键盘钩子注册表与统一捕获状态机。
struct HookRegistry {
    sessions: HashMap<u64, HookSessionEntry>,
    capture: HookCaptureState,
}

/// 全局单调递增的键盘钩子注册句柄 ID 生成器，确保同 `SessionId` 的主会话窗与拆出副屏窗独立注册、互不覆盖。
static NEXT_HOOK_REGISTRATION_ID: AtomicU64 = AtomicU64::new(1);

/// 全局注册表互斥锁（所有临界区仅做极短内存读写，绝不持锁调用外部回调或阻塞）。
static REGISTRY: OnceLock<Mutex<HookRegistry>> = OnceLock::new();
/// 无锁快速通路标志：无任何启用的捕获目标时钩子回调单次原子读即刻透传。
static ANY_ACTIVE_CAPTURE: AtomicBool = AtomicBool::new(false);
/// 无锁快速通路标志：捕获状态机仍持有待释放/待清理的物理键账本（`owned_down`、
/// `suppressed_until_up` 或 AltGr 伪 Ctrl 标记非空）。
///
/// 设计原因：失焦后 `ANY_ACTIVE_CAPTURE` 变为 `false`，但账本里可能还有待物理抬起的修饰键；
/// 若快路直接透传，失焦期间松开的 Ctrl 永远不会被清除，回到 nnDesk 后第一次 Ctrl 被静默吞掉。
static HAS_PENDING_HOOK_STATE: AtomicBool = AtomicBool::new(false);

/// 物理修饰键瞬时采样状态，由 Windows 低级键盘钩子通过 `GetAsyncKeyState` 采集后传入纯决策逻辑。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HookPhysicalModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub lwin: bool,
    pub rwin: bool,
    pub lctrl: bool,
    pub rctrl: bool,
    pub lalt: bool,
    pub ralt: bool,
    pub lshift: bool,
    pub rshift: bool,
}

/// 获取或初始化进程级钩子注册表。
fn registry() -> &'static Mutex<HookRegistry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(HookRegistry {
            sessions: HashMap::new(),
            capture: HookCaptureState::default(),
        })
    })
}

/// 根据注册表当前条目重新计算无锁快速通路标志（任一启用捕获目标即进入统一路由）。
fn refresh_active_flag(reg: &HookRegistry) {
    let any_active = reg.sessions.values().any(|entry| entry.target.enabled);
    ANY_ACTIVE_CAPTURE.store(any_active, Ordering::Release);
}

/// 重新计算“仍有待物理释放清理的账本”标志，必须与 `refresh_active_flag` 在同一临界区内调用。
fn refresh_pending_flag(reg: &HookRegistry) {
    HAS_PENDING_HOOK_STATE.store(reg.capture.has_pending_hook_state(), Ordering::Release);
}

/// 低级钩子是否需要进入统一路由：任一捕获目标启用，或状态机仍有待物理释放清理的账本。
///
/// 该判定必须无锁且极快（钩子线程每键调用），但结论必须覆盖“失焦后仍需清理”的场景。
pub fn hook_processing_required() -> bool {
    ANY_ACTIVE_CAPTURE.load(Ordering::Acquire) || HAS_PENDING_HOOK_STATE.load(Ordering::Acquire)
}

/// 收集路由结果对应的发送器与本地动作处理器，保证调用外部回调前已释放注册表锁。
struct PendingHookDispatch {
    events: Vec<(InputSender, ReliableInputEvent)>,
    local_action: Option<(LocalActionHandler, HookLocalAction)>,
}

impl PendingHookDispatch {
    /// 在持锁阶段克隆目标发送器与本地动作回调，以便锁释放后再派发外部逻辑。
    fn from_deliveries(
        reg: &HookRegistry,
        deliveries: &[HookKeyDelivery],
        local_action_owner: Option<u64>,
        local_action: Option<HookLocalAction>,
    ) -> Self {
        let mut events = Vec::with_capacity(deliveries.len());
        for delivery in deliveries {
            if let Some(entry) = reg.sessions.get(&delivery.owner) {
                events.push((Arc::clone(&entry.send_input), delivery.event.clone()));
            }
        }
        let local_action = local_action.and_then(|action| {
            local_action_owner
                .and_then(|owner| reg.sessions.get(&owner))
                .map(|entry| (Arc::clone(&entry.local_action), action))
        });
        Self {
            events,
            local_action,
        }
    }

    /// 按 FIFO 顺序派发远端输入事件，并在必要时触发本地保留动作。
    fn dispatch(self) {
        for (sender, event) in self.events {
            sender(event);
        }
        if let Some((handler, action)) = self.local_action {
            handler(action);
        }
    }
}

/// 在注册表锁内执行统一捕获路由，锁外派发远端事件与本地保留动作；返回是否应抑制本地投递。
///
/// 设计原因：低级钩子回调与回归测试必须走**同一条**路径，否则“失焦清理”“精确 HWND 绑定”
/// 这些关键语义只能在真机上碰运气验证。因此把采样后的物理状态与前台窗口作为参数传入，
/// Win32 采样本身留在钩子线程。
pub fn route_physical_key(
    vk_code: u32,
    scan_code: u32,
    extended: bool,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
    foreground_hwnd: Option<isize>,
) -> Option<bool> {
    let mut reg = lock_registry_bounded()?;
    let target = foreground_hwnd.and_then(|hwnd| {
        reg.sessions
            .values()
            .find(|entry| entry.target.matches_foreground(hwnd))
            .map(|entry| entry.target)
    });
    let route = reg.capture.route(
        target.as_ref(),
        vk_code,
        scan_code,
        extended,
        is_key_down,
        phys,
    );
    // 账本发生变化后必须刷新待清理标志，确保下一次物理抬起不会因快路被跳过。
    refresh_pending_flag(&reg);
    if !route.suppress_local && route.deliveries.is_empty() && route.local_action.is_none() {
        return None;
    }
    let dispatch = PendingHookDispatch::from_deliveries(
        &reg,
        &route.deliveries,
        route.local_action_owner,
        route.local_action,
    );
    let suppress_local = route.suppress_local;
    drop(reg);
    dispatch.dispatch();
    Some(suppress_local)
}

/// 有界短重试获取注册表锁：低级钩子绝不能长时间阻塞 Windows 输入，
/// 但键抬起一旦被 `try_lock` 丢弃，钩子账本就会永久卡住（远端卡键）。
/// 注册表临界区只做纯内存读写，因此先自旋/让出若干次，最后才短路到阻塞锁。
fn lock_registry_bounded() -> Option<std::sync::MutexGuard<'static, HookRegistry>> {
    const SPIN_ATTEMPTS: u32 = 64;
    for attempt in 0..SPIN_ATTEMPTS {
        if let Ok(guard) = registry().try_lock() {
            return Some(guard);
        }
        if attempt % 8 == 7 {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
    registry().lock().ok()
}

/// 远控会话窗口持有的系统快捷键钩子句柄；Drop 时仅注销本窗口对应句柄，防止副屏关闭误删主窗钩子。
pub struct KeyboardHookHandle {
    registration_id: u64,
}

impl KeyboardHookHandle {
    /// 兼容入口：仅更新画布激活态与系统组合键接管开关（保留已绑定的前台 HWND / 模式 / 代次）。
    /// 任一时刻最多只允许一个会话处于活跃接管态；停用或抢占时释放其残留按键并补发屏障。
    pub fn update_state(&self, canvas_active: bool, capture_system_combos: bool) {
        let policy = if canvas_active {
            StandaloneCapturePolicy::Active
        } else {
            StandaloneCapturePolicy::Inactive
        };
        self.update_target_internal(None, None, None, policy, capture_system_combos);
    }

    /// 更新精确捕获目标：精确前台 HWND、查看器模式（桌面/RemoteApp）与目标代次，同时同步启用态。
    pub fn update_capture_target(
        &self,
        foreground_hwnd: isize,
        mode: KeyboardCaptureMode,
        generation: u64,
        canvas_active: bool,
        capture_system_combos: bool,
    ) {
        let policy = if canvas_active {
            StandaloneCapturePolicy::Active
        } else {
            StandaloneCapturePolicy::Inactive
        };
        self.update_target_internal(
            Some(foreground_hwnd),
            Some(mode),
            Some(generation),
            policy,
            capture_system_combos,
        );
    }

    /// 以显式三态策略更新捕获目标：同 `input_epoch` 重绑期间传入 `ReleaseOnly` 仅停新捕获、
    /// 不调用 `release_owner`，保留 `owned_down` 让物理松开仍按原 owner 配对转发。
    pub fn update_capture_policy(
        &self,
        foreground_hwnd: isize,
        mode: KeyboardCaptureMode,
        generation: u64,
        policy: StandaloneCapturePolicy,
        capture_system_combos: bool,
    ) {
        self.update_target_internal(
            Some(foreground_hwnd),
            Some(mode),
            Some(generation),
            policy,
            capture_system_combos,
        );
    }

    /// 内部统一更新逻辑：在注册表锁内更新目标并按三态策略决定是否释放持键，解锁后派发远端事件。
    fn update_target_internal(
        &self,
        foreground_hwnd: Option<isize>,
        mode: Option<KeyboardCaptureMode>,
        generation: Option<u64>,
        policy: StandaloneCapturePolicy,
        capture_system_combos: bool,
    ) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            let canvas_active = policy == StandaloneCapturePolicy::Active;
            if canvas_active {
                // 新查看器接管时释放其他会话遗留的按住键，避免旧远端卡键或把后续释放发错会话。
                let drained = reg.capture.release_owners_except(self.registration_id);
                if !drained.is_empty() {
                    pending.push(PendingHookDispatch::from_deliveries(
                        &reg, &drained, None, None,
                    ));
                }
            }
            let release_self = if let Some(entry) = reg.sessions.get_mut(&self.registration_id) {
                if let Some(hwnd) = foreground_hwnd {
                    entry.target.foreground_hwnd = hwnd;
                }
                if let Some(mode) = mode {
                    entry.target.mode = mode;
                }
                if let Some(generation) = generation {
                    entry.target.generation = generation;
                }
                let was_enabled = entry.target.enabled;
                entry.target.enabled = canvas_active;
                entry.target.capture_system_combos = capture_system_combos;
                policy == StandaloneCapturePolicy::Inactive && was_enabled
            } else {
                false
            };
            if policy == StandaloneCapturePolicy::Inactive
                && (release_self || reg.capture.has_owned_for(self.registration_id))
            {
                let drained = reg.capture.release_owner(self.registration_id);
                if !drained.is_empty() {
                    pending.push(PendingHookDispatch::from_deliveries(
                        &reg, &drained, None, None,
                    ));
                }
            }
            refresh_active_flag(&reg);
            refresh_pending_flag(&reg);
        }
        for dispatch in pending {
            dispatch.dispatch();
        }
    }
}

impl Drop for KeyboardHookHandle {
    /// 销毁句柄时立即注销会话并清理活跃标志；释放该会话仍按住的物理键并发送屏障防远端卡键。
    ///
    /// 设计约束：必须**先**释放按键并解析发送器回调、**再**移除会话条目，否则释放事件会因为
    /// 找不到注册而全部被丢弃（异常窗口销毁、实体意外不存在的场景下就再没有保底释放）。
    fn drop(&mut self) {
        let mut pending: Vec<PendingHookDispatch> = Vec::new();
        if let Ok(mut reg) = registry().lock() {
            let drained = reg.capture.release_owner(self.registration_id);
            if !drained.is_empty() {
                pending.push(PendingHookDispatch::from_deliveries(
                    &reg, &drained, None, None,
                ));
            }
            reg.sessions.remove(&self.registration_id);
            refresh_active_flag(&reg);
            refresh_pending_flag(&reg);
        }
        for dispatch in pending {
            dispatch.dispatch();
        }
    }
}

/// 为指定远控会话窗口注册桌面模式的低级钩子句柄（兼容旧入口，使用空本地动作处理器）。
pub fn register_session_keyboard_hook(
    session_id: SessionId,
    send_input: Arc<dyn Fn(ReliableInputEvent) + Send + Sync>,
) -> KeyboardHookHandle {
    register_keyboard_capture_hook(
        session_id,
        KeyboardCaptureMode::Desktop,
        send_input,
        Arc::new(|_| {}),
    )
}

/// 注册支持精确 HWND、桌面/RemoteApp 模式与本地动作回调的统一键盘捕获句柄；Windows 下懒启动消息泵线程。
pub fn register_keyboard_capture_hook(
    session_id: SessionId,
    mode: KeyboardCaptureMode,
    send_input: Arc<dyn Fn(ReliableInputEvent) + Send + Sync>,
    local_action: LocalActionHandler,
) -> KeyboardHookHandle {
    let _ = session_id;
    #[cfg(windows)]
    ensure_windows_hook_thread();

    let registration_id = NEXT_HOOK_REGISTRATION_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut reg) = registry().lock() {
        reg.sessions.insert(
            registration_id,
            HookSessionEntry {
                target: KeyboardCaptureTarget {
                    registration_id,
                    foreground_hwnd: 0,
                    generation: 0,
                    mode,
                    enabled: false,
                    capture_system_combos: false,
                },
                send_input,
                local_action,
            },
        );
        refresh_active_flag(&reg);
        refresh_pending_flag(&reg);
    }

    KeyboardHookHandle { registration_id }
}

#[cfg(windows)]
#[path = "../win_key_hook_ll.rs"]
mod win_impl;

#[cfg(windows)]
use win_impl::ensure_windows_hook_thread;
