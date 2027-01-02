//! 统一 Windows 物理键盘捕获路由（桌面与 RemoteApp 共用一套精确 HWND 绑定的按键序列状态机）。
//!
//! 设计原因：
//! - 旧钩子只拦截 5 类系统键，`Ctrl+1` 等普通应用快捷键会泄漏到本地 GPUI/热键；
//! - 这里在捕获激活且精确前台 HWND 匹配时统一接管修饰键与 Ctrl/Alt/Win 组合键及功能键，
//!   映射为 `win_scancode_to_hid` 后按物理按下/抬起严格保序转发，未修饰文本/输入法键继续走 GPUI 以保留 IME；
//! - 每个按下的物理键记录归属会话，焦点切换不会把 KeyUp 误发给新会话，
//!   本地保留快捷键触发前先释放全部远端按住键与修饰键。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use nndesk_proto::{
    KeyState, ModifierFlags, ReliableInputEvent,
    protocol::hid::{self, usage},
};
use nndesk_ui::LocalShortcutAction;

use super::HookPhysicalModifiers;

mod classify;
mod state_ops;

use classify::release_modifier_flags;
pub use classify::{
    classify_captured_key, is_modifier_hid, is_paste_forward_event,
    is_paste_forward_event_for_policy, is_paste_key_hid, is_win_modifier, modifier_flags_from_phys,
    normalize_hook_scancode, prepare_hook_event_for_policy, remap_hook_event_for_policy,
    vk_code_to_hid_usage,
};

/// 当前物理键盘捕获归属的查看器模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum KeyboardCaptureMode {
    /// 远端桌面会话画布。
    Desktop,
    /// 独立远程应用窗口。
    RemoteApp,
}

/// 单个已注册查看器窗口的精确捕获目标描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardCaptureTarget {
    pub registration_id: u64,
    pub foreground_hwnd: isize,
    pub generation: u64,
    pub mode: KeyboardCaptureMode,
    pub enabled: bool,
    pub capture_system_combos: bool,
}

impl KeyboardCaptureTarget {
    /// 判断该捕获目标是否精确绑定当前前台窗口且已启用（未知 `hwnd=0` 永不匹配）。
    pub const fn matches_foreground(&self, foreground_hwnd: isize) -> bool {
        self.enabled && self.foreground_hwnd != 0 && self.foreground_hwnd == foreground_hwnd
    }
}

/// 本地保留动作（由组合根在主线程派发到对应查看器）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookLocalAction {
    /// 桌面查看器已有本地保留快捷键动作。
    LocalShortcut(LocalShortcutAction),
    /// RemoteApp `Ctrl+Alt+M`：展开/收起本地应用菜单。
    ToggleAppMenu,
    /// RemoteApp `Alt+F4`：本地解绑并关闭窗口，保持远端应用进程存活。
    DetachWindow,
    /// RemoteApp `Ctrl+Alt+F` / `F11`：切换本地窗口全屏。
    ToggleAppFullscreen,
}

/// 单个物理键的捕获策略决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookCaptureDecision {
    /// 放行给本地 OS / GPUI（未修饰文本与 IME、非接管系统组合键等）。
    PassThrough,
    /// 拦截并转发给远端。
    Remote,
    /// 命中本地保留快捷键：先释放远端按键状态再派发本地动作。
    LocalAction(HookLocalAction),
    /// 仅抑制本地投递且不转发（重复修饰键、AltGr 伪 Ctrl 等）。
    Suppress,
}

/// 单条待发送到指定注册查看器的远端事件。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookKeyDelivery {
    pub owner: u64,
    pub event: ReliableInputEvent,
}

/// 单次物理按键事件的完整路由结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HookKeyRoute {
    pub suppress_local: bool,
    pub deliveries: Vec<HookKeyDelivery>,
    pub local_action: Option<HookLocalAction>,
    pub local_action_owner: Option<u64>,
}

impl HookKeyRoute {
    /// 构造仅抑制本地且不产生远端事件的决策结果。
    fn suppressed() -> Self {
        Self {
            suppress_local: true,
            ..Self::default()
        }
    }
}

/// 记录单个已按下的物理键归属、扫描码及原始按下是否被钩子抑制。
#[derive(Clone, Debug)]
struct OwnedPhysicalKey {
    owner: u64,
    hid_usage: u16,
    scancode: u32,
    modifiers: ModifierFlags,
    is_modifier: bool,
    /// 该物理按下是否曾被钩子拦截；捕获开始前合成的修饰键为 false。
    local_down_suppressed: bool,
}

/// 跨事件持久化的物理键盘捕获状态机（只含纯内存状态，可脱离 Windows 钩子做确定性单测）。
#[derive(Debug, Default)]
pub struct HookCaptureState {
    owned_down: HashMap<u32, OwnedPhysicalKey>,
    suppressed_until_up: HashSet<u32>,
    pseudo_altgr_ctrl_vk: Option<u32>,
}

impl HookCaptureState {
    /// 规范化 `KBDLLHOOKSTRUCT` 扫描码：拼入 E0 扩展前缀并保留 Pause 等特殊前缀。
    pub fn normalize_scan_code(scan_code: u32, extended: bool) -> u32 {
        normalize_hook_scancode(scan_code, extended)
    }

    /// 由虚拟键与规范化扫描码解析 USB HID Usage ID（优先物理扫描码，虚拟键兜底）。
    pub fn resolve_hid_usage(vk_code: u32, scan_code: u32, extended: bool) -> Option<u16> {
        let normalized = normalize_hook_scancode(scan_code, extended);
        hid::win_scancode_to_hid(normalized).or_else(|| vk_code_to_hid_usage(vk_code))
    }

    /// 当前仍由本钩子持有（按下未抬起）的物理键数量。
    pub fn owned_count(&self) -> usize {
        self.owned_down.len()
    }

    /// 指定注册查看器是否仍持有尚未物理松开的按键；用于 `ReleaseOnly -> Inactive` 边界补全释放。
    pub fn has_owned_for(&self, owner: u64) -> bool {
        self.owned_down.values().any(|key| key.owner == owner)
    }

    /// 状态机是否仍持有需要物理抬起才能清理的账本（已转发按键、待抬起抑制键或 AltGr 伪 Ctrl 标记）。
    ///
    /// 设计原因：低级钩子的无锁快速通路必须在“无活跃捕获目标但账本未清”时继续处理物理抬起，
    /// 否则失焦期间松开的 Ctrl 会永久留在账本里，回到 nnDesk 后第一次 Ctrl 被静默吞掉。
    pub fn has_pending_hook_state(&self) -> bool {
        !self.owned_down.is_empty()
            || !self.suppressed_until_up.is_empty()
            || self.pseudo_altgr_ctrl_vk.is_some()
    }

    /// 处理单次物理键盘事件并返回是否抑制本地投递、远端事件与本地保留动作。
    ///
    /// 约束：按下路径必须先以 `suppressed_until_up`/`owned_down` 账本判定抑制，再检查目标是否活跃；
    /// 否则失焦、停用或切换 owner 期间 Windows 自动重复的 `KeyDown` 会绕过抑制漏到本地系统。
    /// `CapsLock` 自动重复保持静默，避免远端锁键状态被重复按下打乱；新目标不接管 Win 键时抑制本地自动重复。
    /// 修饰键跨 owner 交接保留原始 Down 的本地抑制来源，捕获前合成的预按键仍放行其真实物理 KeyUp。
    pub fn route(
        &mut self,
        target: Option<&KeyboardCaptureTarget>,
        vk_code: u32,
        scan_code_raw: u32,
        extended: bool,
        is_key_down: bool,
        phys: HookPhysicalModifiers,
    ) -> HookKeyRoute {
        let normalized_scan = normalize_hook_scancode(scan_code_raw, extended);
        let resolved_hid =
            hid::win_scancode_to_hid(normalized_scan).or_else(|| vk_code_to_hid_usage(vk_code));
        if !is_key_down {
            if self.pseudo_altgr_ctrl_vk == Some(vk_code) {
                self.pseudo_altgr_ctrl_vk = None;
                return HookKeyRoute::suppressed();
            }
            if self.suppressed_until_up.remove(&vk_code) {
                return HookKeyRoute::suppressed();
            }
            if let Some(owned) = self.owned_down.remove(&vk_code) {
                let modifiers = release_modifier_flags(owned.modifiers, owned.hid_usage);
                return HookKeyRoute {
                    suppress_local: owned.local_down_suppressed,
                    deliveries: vec![HookKeyDelivery {
                        owner: owned.owner,
                        event: ReliableInputEvent::Key {
                            scancode: owned.scancode,
                            hid_usage: Some(owned.hid_usage),
                            state: KeyState::Released,
                            modifiers,
                        },
                    }],
                    local_action: None,
                    local_action_owner: None,
                };
            }
            return HookKeyRoute::default();
        }

        // 待物理抬起的残留自动重复必须优先于目标活跃检查，失焦/停用期间也不能漏到本地系统。
        if self.suppressed_until_up.contains(&vk_code) {
            return HookKeyRoute::suppressed();
        }
        if let Some(existing) = self.owned_down.get(&vk_code) {
            // 已在账本中的按键无论目标缺失还是停用都只能静默消费，避免自动重复漏到本地。
            let Some(active_target) = target else {
                return HookKeyRoute::suppressed();
            };
            if !active_target.enabled {
                return HookKeyRoute::suppressed();
            }
            if existing.is_modifier {
                // 新目标不允许捕获 Win 键时必须保持抑制，不能放行开始菜单或自动重复。
                if is_win_modifier(existing.hid_usage)
                    && !(active_target.mode == KeyboardCaptureMode::Desktop
                        && active_target.capture_system_combos)
                {
                    return HookKeyRoute::suppressed();
                }
            } else if existing.owner != active_target.registration_id
                || existing.hid_usage == usage::CAPS_LOCK
            {
                // 普通键跨 owner 不得伪造新按下；锁键自动重复始终保持静默直到物理抬起。
                return HookKeyRoute::suppressed();
            }
        }
        let Some(target) = target else {
            return HookKeyRoute::default();
        };
        if !target.enabled {
            return HookKeyRoute::default();
        }
        let Some(hid_usage) = resolved_hid else {
            return HookKeyRoute::default();
        };

        if is_modifier_hid(hid_usage) {
            if is_win_modifier(hid_usage)
                && !(target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos)
            {
                return HookKeyRoute::default();
            }
            // 修饰键按下也必须使用账本权威状态：被本钩子抑制的右 Alt 在异步采样里可能已经失真。
            let effective_phys = self.effective_modifiers_input(phys);
            // AltGr 驱动常在右 Alt 按下后注入伪左 Ctrl；若左 Ctrl 尚未由物理先按持有则抑制伪事件。
            if hid_usage == usage::CONTROL_LEFT
                && effective_phys.ralt
                && !self.owned_has_hid(usage::CONTROL_LEFT)
            {
                self.pseudo_altgr_ctrl_vk = Some(vk_code);
                return HookKeyRoute::suppressed();
            }
            if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
                if existing.owner == target.registration_id {
                    // 修饰键自动重复不得重复发送按住。
                    return HookKeyRoute::suppressed();
                }
                // 修饰键跨 owner 交接：先向旧归属发送 Released，再向新目标补发缺失修饰键与本次按下。
                let local_down_suppressed = existing.local_down_suppressed;
                let mut route = self.release_single_owned(vk_code, existing);
                let mut fresh =
                    self.synthesize_missing_modifiers(target, effective_phys, Some(hid_usage));
                route.deliveries.append(&mut fresh.deliveries);
                route.suppress_local = true;
                self.push_modifier_press(
                    &mut route,
                    target,
                    (vk_code, normalized_scan),
                    hid_usage,
                    effective_phys,
                    local_down_suppressed,
                );
                return route;
            }
            let mut route =
                self.synthesize_missing_modifiers(target, effective_phys, Some(hid_usage));
            route.suppress_local = true;
            self.push_modifier_press(
                &mut route,
                target,
                (vk_code, normalized_scan),
                hid_usage,
                effective_phys,
                true,
            );
            return route;
        }

        if let Some(existing) = self.owned_down.get(&vk_code).cloned() {
            if existing.owner != target.registration_id {
                return HookKeyRoute::suppressed();
            }
            // 非活跃目标、跨 owner 与锁键重复已在入口拦截，此处仅保留同 owner 激活态普通键重复转发。
            let modifiers = self.effective_modifiers(phys);
            return HookKeyRoute {
                suppress_local: true,
                deliveries: vec![HookKeyDelivery {
                    owner: existing.owner,
                    event: ReliableInputEvent::Key {
                        scancode: existing.scancode,
                        hid_usage: Some(existing.hid_usage),
                        state: KeyState::Pressed,
                        modifiers,
                    },
                }],
                local_action: None,
                local_action_owner: None,
            };
        }

        let effective_phys = self.effective_modifiers_input(phys);
        let decision = classify_captured_key(target, vk_code, hid_usage, &effective_phys);
        match decision {
            HookCaptureDecision::PassThrough => HookKeyRoute::default(),
            HookCaptureDecision::Suppress => HookKeyRoute::suppressed(),
            HookCaptureDecision::Remote => {
                let mut route = self.synthesize_missing_modifiers(target, effective_phys, None);
                let flags = modifier_flags_from_phys(&effective_phys);
                self.owned_down.insert(
                    vk_code,
                    OwnedPhysicalKey {
                        owner: target.registration_id,
                        hid_usage,
                        scancode: normalized_scan,
                        modifiers: flags,
                        is_modifier: false,
                        local_down_suppressed: true,
                    },
                );
                route.suppress_local = true;
                route.deliveries.push(HookKeyDelivery {
                    owner: target.registration_id,
                    event: ReliableInputEvent::Key {
                        scancode: normalized_scan,
                        hid_usage: Some(hid_usage),
                        state: KeyState::Pressed,
                        modifiers: flags,
                    },
                });
                route
            }
            HookCaptureDecision::LocalAction(action) => {
                let mut route = self.release_owned_for_local_action(target.registration_id);
                // 当前快捷键按下本身由此分支拦截，故它的真实物理抬起也必须继续抑制。
                self.suppressed_until_up.insert(vk_code);
                route.suppress_local = true;
                route.local_action = Some(action);
                route.local_action_owner = Some(target.registration_id);
                route
            }
        }
    }
}
