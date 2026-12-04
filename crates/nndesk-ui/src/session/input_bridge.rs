//! 远程桌面键鼠捕获与快捷键拦截桥接：`NndeskRemoteCaptured` 作用域、平台自适应本地保留组合键、
//! USB HID Usage Page 0x07 唯一键盘枢纽、`MacKeyMapping` 双向修饰键闭环、
//! macOS `Cmd` 吞 `KeyUp` 补偿、Windows `AltGr` 伪 `LCtrl` 过滤与失焦防卡键守卫。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton};
use nndesk_application::{
    KeyState, MacKeyMapping, ModifierMappingPolicy, MouseButton as ProtocolMouseButton,
    NormalizedCoord, ReliableInputEvent, hid,
};
use nndesk_domain::{AccessMode, DeviceOs};

#[path = "input_keymap.rs"]
mod keymap;
pub use keymap::{
    current_local_os, format_local_shortcut, format_shortcut_for_os, hid_to_wire_scancode,
    is_modifier_hid, key_name_to_scancode, map_mouse_button, resolve_key_name_to_hid,
    settings_shortcut_labels_for_os, to_modifier_flags,
};

/// 会话画布获焦且处于完全控制态时的 GPUI 按键上下文标识符（严格对齐 `design.md` §5）。
pub const LOCAL_CAPTURE_KEY_CONTEXT: &str = "NndeskRemoteCaptured";

/// 最高优先级本地保留组合键动作，命中后绝不向远端透传按键并强制先释放已按下键与修饰键。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalShortcutAction {
    /// `Ctrl+Alt+F` / `⌃⌥F`：切换独占全屏。
    ToggleFullscreen,
    /// `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`：切换上一个远端显示器。
    PrevDisplay,
    /// `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`：切换下一个远端显示器。
    NextDisplay,
    /// `Ctrl+Alt+M` / `⌃⌥M`：打开或关闭控制中心弹出菜单。
    ToggleControlCenter,
    /// `Ctrl+Alt+Enter` / `⌃⌥↩`：切换锁定游戏鼠标（相对锁鼠模式）。
    ToggleCursorMode,
    /// `Ctrl+Alt+G` / `⌃⌥G`：全屏状态隐藏/显示顶部悬浮球。
    ToggleHideFullscreenStrip,
    /// `Ctrl+Alt+H` / `⌃⌥H`：显隐右下角网络状态监控浮窗 (HUD)。
    ToggleTelemetryHud,
    /// `Ctrl+Alt+End/Break` / `⌃⌥⌫/⌦`：向远端安全发送 `Ctrl+Alt+Del`。
    SendCtrlAltDel,
    /// `Ctrl+Alt+U` / `⌃⌥U`：切换小窗悬浮模式。
    ToggleMiniWindow,
    /// `Ctrl+Alt+T` / `⌃⌥T`：打开远程持久化终端窗口。
    OpenRemoteTerminal,
    /// `Alt+Shift+V` / `⌥⇧V`：启用或退出观看模式。
    ToggleViewOnly,
}

/// 按键决策结果：区分本地拦截（带防卡键释放）、远端可靠输入或忽略（如观看模式）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyDispatchOutcome {
    /// 命中本地保留组合键；`pre_events` 包含在执行本地动作前必须发往远端的防卡键事件。
    LocalShortcut {
        action: LocalShortcutAction,
        pre_events: Vec<ReliableInputEvent>,
    },
    /// 允许透传到远端的可靠键盘事件序列。
    RemoteEvents(Vec<ReliableInputEvent>),
    /// 观看模式、未映射按键或无需处理的事件，静默忽略。
    Ignored,
}

/// 已按下按键的线缆编码快照，保证释放时与按下时的 `(scancode, hid_usage)` 严格成对。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TrackedKey {
    pub(super) scancode: u32,
    pub(super) hid_usage: u16,
}

/// 四个修饰键槽位索引常量：用于成对追踪真实发往远端的修饰键 HID。
const MOD_SLOT_CTRL: usize = 0;
const MOD_SLOT_ALT: usize = 1;
const MOD_SLOT_SHIFT: usize = 2;
const MOD_SLOT_META: usize = 3;

/// 纯状态输入桥接器：维护跨平台修饰键映射、已按下按键表、macOS Cmd 吞键补偿与失焦防卡键守卫。
#[derive(Clone, Debug)]
pub struct InputBridge {
    pub(super) capturing: bool,
    pub(super) local_os: DeviceOs,
    pub(super) remote_os: DeviceOs,
    pub(super) mac_key_mapping: MacKeyMapping,
    pub(super) modifiers: Modifiers,
    pub(super) pressed_modifier_hids: [Option<TrackedKey>; 4],
    pub(super) pressed_keys: HashMap<String, TrackedKey>,
    pub(super) cmd_held_keys: Vec<String>,
    pub(super) pressed_mouse_buttons: HashSet<ProtocolMouseButton>,
    pub(super) last_pointer: Option<NormalizedCoord>,
    pub(super) last_window_cursor: Option<(f32, f32)>,
}

impl Default for InputBridge {
    /// 以当前运行平台为 `local_os`、未知远端系统与默认 `MacKeyMapping` 构造未捕获桥接器。
    fn default() -> Self {
        Self::with_local_os(current_local_os())
    }
}

impl InputBridge {
    /// 创建处于未捕获初始态的输入桥接器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以显式本机操作系统构造输入桥接器，便于在任意宿主机上确定性测试 macOS / Linux / Windows 逻辑。
    pub fn with_local_os(local_os: DeviceOs) -> Self {
        Self {
            capturing: false,
            local_os,
            remote_os: DeviceOs::Unknown,
            mac_key_mapping: MacKeyMapping::default(),
            modifiers: Modifiers::none(),
            pressed_modifier_hids: [None; 4],
            pressed_keys: HashMap::new(),
            cmd_held_keys: Vec::new(),
            pressed_mouse_buttons: HashSet::new(),
            last_pointer: None,
            last_window_cursor: None,
        }
    }

    /// 设置当前是否处于远端键鼠捕获状态。
    pub fn set_capturing(&mut self, capturing: bool) {
        self.capturing = capturing;
    }

    /// 返回当前是否正在捕获远端键鼠输入。
    pub const fn is_capturing(&self) -> bool {
        self.capturing
    }

    /// 返回当前是否应将系统级组合键（如 Win / Alt+Tab）透传给被控端。
    pub const fn should_forward_system_shortcuts(&self) -> bool {
        self.capturing
    }

    /// 返回桥接器当前的本机操作系统。
    pub const fn local_os(&self) -> DeviceOs {
        self.local_os
    }

    /// 更新远端被控主机操作系统（由 `ViewerSessionSnapshot.remote_os` 驱动）。
    pub fn set_remote_os(&mut self, remote_os: Option<DeviceOs>) {
        self.remote_os = remote_os.unwrap_or(DeviceOs::Unknown);
    }

    /// 返回当前已知的远端操作系统。
    pub const fn remote_os(&self) -> DeviceOs {
        self.remote_os
    }

    /// 更新用户配置的 `MacKeyMapping`（Win/Alt/Ctrl ↔ Command/Option/Control）。
    pub fn set_mac_key_mapping(&mut self, mapping: MacKeyMapping) {
        self.mac_key_mapping = mapping;
    }

    /// 返回当前生效的 `MacKeyMapping`。
    pub const fn mac_key_mapping(&self) -> MacKeyMapping {
        self.mac_key_mapping
    }

    /// 根据本机与远端操作系统组合及用户映射配置推导当前修饰键转换策略。
    pub const fn modifier_policy(&self) -> ModifierMappingPolicy {
        ModifierMappingPolicy::for_os_pair(self.local_os, self.remote_os, self.mac_key_mapping)
    }

    /// 返回当前已记录的本地修饰键状态。
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// 返回当前仍被追踪为按下状态的远端普通键数量，用于验证非推流态及失焦后零幽灵按键。
    pub fn tracked_key_count(&self) -> usize {
        self.pressed_keys.len()
    }

    /// 返回最近一次有效的画布归一化指针位置。
    pub const fn last_pointer(&self) -> Option<NormalizedCoord> {
        self.last_pointer
    }

    /// 识别严格 `Ctrl+Alt+<Key>`（macOS 即 `⌃⌥<Key>`）与 `Alt+Shift+V` 本地保留组合键；
    /// 存在无关额外修饰键时不误拦。
    ///
    /// - 兼容 MacBook 无物理 `End`/`Break`：额外支持 `Backspace` / `Delete` 发送 `Ctrl+Alt+Del`；
    /// - 兼容 Linux 桌面占用 `Ctrl+Alt+←/→` 切工作区：额外支持 `[` / `]` 切换上一个 / 下一个屏幕；
    /// - 支持 `Ctrl+Alt+U` 切换小窗模式、`Alt+Shift+V` 切换远程游戏模式。
    pub fn match_local_shortcut(keystroke: &Keystroke) -> Option<LocalShortcutAction> {
        let m = keystroke.modifiers;
        let key = keystroke.key.to_ascii_lowercase();
        if !m.control && m.alt && m.shift && !m.platform && !m.function {
            return match key.as_str() {
                "v" => Some(LocalShortcutAction::ToggleViewOnly),
                _ => None,
            };
        }
        if !(m.control && m.alt && !m.shift && !m.platform && !m.function) {
            return None;
        }
        match key.as_str() {
            "f" => Some(LocalShortcutAction::ToggleFullscreen),
            "left" | "arrowleft" | "[" | "bracketleft" => Some(LocalShortcutAction::PrevDisplay),
            "right" | "arrowright" | "]" | "bracketright" => Some(LocalShortcutAction::NextDisplay),
            "m" => Some(LocalShortcutAction::ToggleControlCenter),
            "enter" | "return" | "kp_enter" | "numpadenter" => {
                Some(LocalShortcutAction::ToggleCursorMode)
            }
            "g" => Some(LocalShortcutAction::ToggleHideFullscreenStrip),
            "h" => Some(LocalShortcutAction::ToggleTelemetryHud),
            "u" => Some(LocalShortcutAction::ToggleMiniWindow),
            "t" => Some(LocalShortcutAction::OpenRemoteTerminal),
            "end" | "break" | "pause" | "backspace" | "delete" | "del" | "forwarddelete" => {
                Some(LocalShortcutAction::SendCtrlAltDel)
            }
            _ => None,
        }
    }

    /// 处理按键按下事件：
    /// 1. 最高优先级检查本地保留组合键（**严格先于 `MacKeyMapping` 映射**）；
    /// 2. 非推流或观看模式绝不污染 `pressed_keys`；
    /// 3. 统一经 USB HID Usage Page 0x07 解析键码并按 `ModifierMappingPolicy` 映射后发送。
    pub fn on_key_down(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
        streaming: bool,
        prefer_character_input: bool,
    ) -> KeyDispatchOutcome {
        if let Some(action) = Self::match_local_shortcut(keystroke) {
            let pre_events = if streaming && access_mode == AccessMode::FullControl {
                self.release_all_for_guard()
            } else {
                self.clear_local_tracking();
                Vec::new()
            };
            return KeyDispatchOutcome::LocalShortcut { action, pre_events };
        }

        if !streaming || access_mode == AccessMode::ViewOnly {
            return KeyDispatchOutcome::Ignored;
        }

        if prefer_character_input
            && let Some(text) = keystroke.key_char.as_deref()
            && !text.is_empty()
        {
            return KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
                text: text.to_owned(),
            }]);
        }

        let Some(raw_hid) = resolve_key_name_to_hid(&keystroke.key) else {
            return KeyDispatchOutcome::Ignored;
        };
        let policy = self.modifier_policy();
        let mapped_hid = policy.remap_hid_usage(raw_hid);
        let scancode = hid_to_wire_scancode(mapped_hid);
        let mapped_flags = self.effective_mapped_flags(keystroke.modifiers, policy);

        let normalized_key = keystroke.key.to_ascii_lowercase();
        self.pressed_keys.insert(
            normalized_key.clone(),
            TrackedKey {
                scancode,
                hid_usage: mapped_hid,
            },
        );

        // macOS 控制端在按住 Command 期间常吞掉普通键的 KeyUp，预先登记以便松开 Command 时自动补发释放。
        if self.local_os == DeviceOs::MacOs
            && (keystroke.modifiers.platform || self.modifiers.platform)
            && !is_modifier_hid(raw_hid)
            && !self.cmd_held_keys.iter().any(|k| k == &normalized_key)
        {
            self.cmd_held_keys.push(normalized_key);
        }

        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
            scancode,
            hid_usage: Some(mapped_hid),
            state: KeyState::Pressed,
            modifiers: mapped_flags,
        }])
    }

    /// 处理按键抬起事件；严格按按下时记录的 `(scancode, hid_usage)` 成对释放，观看模式直接忽略。
    pub fn on_key_up(
        &mut self,
        keystroke: &Keystroke,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        let normalized_key = keystroke.key.to_ascii_lowercase();
        self.cmd_held_keys.retain(|k| k != &normalized_key);
        let tracked = self.pressed_keys.remove(&normalized_key)?;
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        let policy = self.modifier_policy();
        let mapped_flags = self.effective_mapped_flags(keystroke.modifiers, policy);
        Some(ReliableInputEvent::Key {
            scancode: tracked.scancode,
            hid_usage: Some(tracked.hid_usage),
            state: KeyState::Released,
            modifiers: mapped_flags,
        })
    }

    /// 按修饰键位图差分输出释放与按下序列：
    /// - macOS 松开 `Command` 时先补发期间被吞 `KeyUp` 的非修饰键释放，再释放 `Command`；
    /// - Windows 上快速同时按下 `Ctrl+Alt` 属于高频组合键，绝不凭单一 `ModifiersChangedEvent` 误判为 `AltGr` 而吞掉 `LCtrl`；
    /// - 严格遵循「先释放非修饰键、再释放修饰键、最后按下新修饰键」顺序，彻底杜绝粘滞与误触发。
    pub fn on_modifiers_changed(
        &mut self,
        next: Modifiers,
        access_mode: AccessMode,
    ) -> Vec<ReliableInputEvent> {
        let old = self.modifiers;
        self.modifiers = next;

        if access_mode == AccessMode::ViewOnly {
            if !next.platform {
                self.cmd_held_keys.clear();
            }
            return Vec::new();
        }

        let policy = self.modifier_policy();
        let mut events = Vec::new();

        // 1. macOS Command 吞 KeyUp 补偿：必须先释放所有受影响的非修饰键，再释放 Command 本身。
        if self.local_os == DeviceOs::MacOs
            && old.platform
            && !next.platform
            && !self.cmd_held_keys.is_empty()
        {
            let release_flags = self.effective_mapped_flags(next, policy);
            let pending: Vec<String> = self.cmd_held_keys.drain(..).rev().collect();
            for key_name in pending {
                if let Some(tracked) = self.pressed_keys.remove(&key_name) {
                    events.push(ReliableInputEvent::Key {
                        scancode: tracked.scancode,
                        hid_usage: Some(tracked.hid_usage),
                        state: KeyState::Released,
                        modifiers: release_flags,
                    });
                }
            }
        }

        let mapped_flags = self.effective_mapped_flags(next, policy);

        // 2. 先按逆序释放已松开的修饰键（Meta -> Shift -> Alt -> Ctrl）
        let release_slots = [
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
        ];
        for (slot, was, is, raw_hid) in release_slots {
            if was && !is {
                self.push_modifier_release(slot, raw_hid, policy, mapped_flags, &mut events);
            }
        }

        // 3. 再按正序按下新按下的修饰键（Ctrl -> Alt -> Shift -> Meta）
        let press_slots = [
            (
                MOD_SLOT_CTRL,
                old.control,
                next.control,
                hid::usage::CONTROL_LEFT,
            ),
            (MOD_SLOT_ALT, old.alt, next.alt, hid::usage::ALT_LEFT),
            (
                MOD_SLOT_SHIFT,
                old.shift,
                next.shift,
                hid::usage::SHIFT_LEFT,
            ),
            (
                MOD_SLOT_META,
                old.platform,
                next.platform,
                hid::usage::META_LEFT,
            ),
        ];
        for (slot, was, is, raw_hid) in press_slots {
            if !was && is {
                self.push_modifier_press(slot, raw_hid, policy, mapped_flags, &mut events);
            }
        }

        events
    }

    /// 处理归一化鼠标移动；观看模式静默屏蔽，正常模式下记录最新有效指针。
    pub fn on_mouse_move(
        &mut self,
        coord: NormalizedCoord,
        access_mode: AccessMode,
    ) -> Option<NormalizedCoord> {
        self.last_pointer = Some(coord);
        if access_mode == AccessMode::ViewOnly {
            return None;
        }
        Some(coord)
    }

    /// 重置游戏相对锁鼠模式锚点，避免切换模式、失焦或重连后的首帧位移跳变。
    pub fn reset_relative_anchor(&mut self) {
        self.last_window_cursor = None;
    }

    /// 计算游戏相对锁鼠模式的相对鼠标位移动量 `(dx, dy)`；观看模式屏蔽，首个采样仅建立锚点不跳变。
    pub fn on_relative_mouse_move(
        &mut self,
        x: f32,
        y: f32,
        access_mode: AccessMode,
    ) -> Option<(i16, i16)> {
        if access_mode == AccessMode::ViewOnly || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let Some((prev_x, prev_y)) = self.last_window_cursor else {
            self.last_window_cursor = Some((x, y));
            return None;
        };
        self.last_window_cursor = Some((x, y));
        let dx = (x - prev_x)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let dy = (y - prev_y)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        if dx == 0 && dy == 0 {
            return None;
        }
        Some((dx, dy))
    }

    /// 处理鼠标按键事件；仅释放曾经在远端画布按下的按钮，避免画布外（如顶栏按钮）点击触发幽灵抬起或吞掉 UI 事件。
    pub fn on_mouse_button(
        &mut self,
        button: GpuiMouseButton,
        state: KeyState,
        display_id: u16,
        coord: Option<NormalizedCoord>,
        access_mode: AccessMode,
    ) -> Option<ReliableInputEvent> {
        if let Some(pos) = coord {
            self.last_pointer = Some(pos);
        }
        let proto_button = map_mouse_button(button);
        if access_mode == AccessMode::ViewOnly {
            if state == KeyState::Released {
                self.pressed_mouse_buttons.remove(&proto_button);
            }
            return None;
        }
        let effective_pos = match state {
            KeyState::Pressed => {
                let pos = coord?;
                self.pressed_mouse_buttons.insert(proto_button);
                pos
            }
            KeyState::Released => {
                if !self.pressed_mouse_buttons.remove(&proto_button) {
                    return None;
                }
                coord.or(self.last_pointer)?
            }
        };
        Some(ReliableInputEvent::MouseButton {
            button: proto_button,
            state,
            display_id,
            pos: Some(effective_pos),
        })
    }

    /// 窗口失焦、弹出本地菜单、进入断线/重连或代次变化时调用：先释放非修饰键，再释放修饰键并附加 `ReleaseAllModifiers`。
    pub fn on_focus_lost(&mut self, access_mode: AccessMode) -> Vec<ReliableInputEvent> {
        self.capturing = false;
        self.last_window_cursor = None;
        self.pressed_mouse_buttons.clear();
        if access_mode == AccessMode::ViewOnly {
            self.clear_local_tracking();
            return Vec::new();
        }
        self.release_all_for_guard()
    }
}
