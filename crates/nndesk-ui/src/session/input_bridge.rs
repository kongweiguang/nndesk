//! 远程桌面键鼠捕获与快捷键拦截桥接：`NndeskRemoteCaptured` 作用域、平台自适应本地保留组合键、
//! USB HID Usage Page 0x07 唯一键盘枢纽、`MacKeyMapping` 双向修饰键闭环、
//! macOS `Cmd` 吞 `KeyUp` 补偿、Windows `AltGr` 伪 `LCtrl` 过滤与失焦防卡键守卫。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton, NavigationDirection};
use nndesk_application::{
    KeyState, MacKeyMapping, ModifierFlags, ModifierMappingPolicy,
    MouseButton as ProtocolMouseButton, NormalizedCoord, ReliableInputEvent, hid,
};
use nndesk_domain::{AccessMode, DeviceOs};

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
    /// `Ctrl+Alt+G` / `⌃⌥G`：切换桌面本地光标与游戏相对锁鼠模式。
    ToggleCursorMode,
    /// `Ctrl+Alt+H` / `⌃⌥H`：显隐右下角性能监控浮窗 (HUD)。
    ToggleTelemetryHud,
    /// `Ctrl+Alt+End/Break` / `⌃⌥⌫/⌦`：向远端安全发送 `Ctrl+Alt+Del`。
    SendCtrlAltDel,
    /// `Ctrl+Alt+U` / `⌃⌥U`：切换小窗悬浮模式。
    ToggleMiniWindow,
    /// `Alt+Shift+V` / `⌥⇧V`：一键切换远程游戏模式（高刷低延迟 / 均衡办公）。
    ToggleGameMode,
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
struct TrackedKey {
    scancode: u32,
    hid_usage: u16,
}

/// 四个修饰键槽位索引常量：用于成对追踪真实发往远端的修饰键 HID。
const MOD_SLOT_CTRL: usize = 0;
const MOD_SLOT_ALT: usize = 1;
const MOD_SLOT_SHIFT: usize = 2;
const MOD_SLOT_META: usize = 3;

/// 返回编译目标对应的本机操作系统，用于驱动默认修饰键策略、AltGr 过滤、Cmd 补偿与快捷键文案。
pub const fn current_local_os() -> DeviceOs {
    #[cfg(target_os = "windows")]
    {
        DeviceOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        DeviceOs::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        DeviceOs::Linux
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        DeviceOs::Unknown
    }
}

/// 按给定本机平台返回控制中心菜单与提示所需的优雅快捷键标注（macOS 显示 `⌃⌥`，其余显示 `Ctrl+Alt`）。
pub const fn format_shortcut_for_os(action: LocalShortcutAction, os: DeviceOs) -> &'static str {
    match (os, action) {
        (DeviceOs::MacOs, LocalShortcutAction::ToggleFullscreen) => "⌃⌥F",
        (DeviceOs::MacOs, LocalShortcutAction::PrevDisplay) => "⌃⌥←",
        (DeviceOs::MacOs, LocalShortcutAction::NextDisplay) => "⌃⌥→",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleControlCenter) => "⌃⌥M",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleCursorMode) => "⌃⌥G",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleTelemetryHud) => "⌃⌥H",
        (DeviceOs::MacOs, LocalShortcutAction::SendCtrlAltDel) => "⌃⌥⌫",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleMiniWindow) => "⌃⌥U",
        (DeviceOs::MacOs, LocalShortcutAction::ToggleGameMode) => "⌥⇧V",
        (DeviceOs::Linux, LocalShortcutAction::PrevDisplay) => "Ctrl+Alt+← / [",
        (DeviceOs::Linux, LocalShortcutAction::NextDisplay) => "Ctrl+Alt+→ / ]",
        (_, LocalShortcutAction::ToggleFullscreen) => "Ctrl+Alt+F",
        (_, LocalShortcutAction::PrevDisplay) => "Ctrl+Alt+←",
        (_, LocalShortcutAction::NextDisplay) => "Ctrl+Alt+→",
        (_, LocalShortcutAction::ToggleControlCenter) => "Ctrl+Alt+M",
        (_, LocalShortcutAction::ToggleCursorMode) => "Ctrl+Alt+G",
        (_, LocalShortcutAction::ToggleTelemetryHud) => "Ctrl+Alt+H",
        (_, LocalShortcutAction::SendCtrlAltDel) => "Ctrl+Alt+End",
        (_, LocalShortcutAction::ToggleMiniWindow) => "Ctrl+Alt+U",
        (_, LocalShortcutAction::ToggleGameMode) => "Alt+Shift+V",
    }
}

/// 返回当前运行平台对应的本地保留快捷键标注。
pub const fn format_local_shortcut(action: LocalShortcutAction) -> &'static str {
    format_shortcut_for_os(action, current_local_os())
}

/// 返回设置页「功能快捷键」一览所需的平台自适应文案列表。
pub const fn settings_shortcut_labels_for_os(os: DeviceOs) -> [(&'static str, &'static str); 6] {
    match os {
        DeviceOs::MacOs => [
            ("切换 / 解锁游戏光标", "⌃⌥G"),
            ("切换上一个 / 下一个屏幕", "⌃⌥← / →"),
            ("向远端发送 Ctrl+Alt+Del", "⌃⌥⌫ / ⌦"),
            ("显隐性能监控浮窗 (HUD)", "⌃⌥H"),
            ("打开 / 关闭控制中心", "⌃⌥M"),
            ("切换独占全屏", "⌃⌥F"),
        ],
        DeviceOs::Linux => [
            ("切换 / 解锁游戏光标", "Ctrl + Alt + G"),
            ("切换上一个 / 下一个屏幕", "Ctrl + Alt + ← / → 或 [ / ]"),
            ("向远端发送 Ctrl+Alt+Del", "Ctrl + Alt + End / Backspace"),
            ("显隐性能监控浮窗 (HUD)", "Ctrl + Alt + H"),
            ("打开 / 关闭控制中心", "Ctrl + Alt + M"),
            ("切换独占全屏", "Ctrl + Alt + F"),
        ],
        DeviceOs::Windows | DeviceOs::Unknown => [
            ("切换 / 解锁游戏光标", "Ctrl + Alt + G"),
            ("切换上一个 / 下一个屏幕", "Ctrl + Alt + ← / →"),
            ("向远端发送 Ctrl+Alt+Del", "Ctrl + Alt + End / Backspace"),
            ("显隐性能监控浮窗 (HUD)", "Ctrl + Alt + H"),
            ("打开 / 关闭控制中心", "Ctrl + Alt + M"),
            ("切换独占全屏", "Ctrl + Alt + F"),
        ],
    }
}

/// 纯状态输入桥接器：维护跨平台修饰键映射、已按下按键表、macOS Cmd 吞键补偿与失焦防卡键守卫。
#[derive(Clone, Debug)]
pub struct InputBridge {
    capturing: bool,
    local_os: DeviceOs,
    remote_os: DeviceOs,
    mac_key_mapping: MacKeyMapping,
    modifiers: Modifiers,
    pressed_modifier_hids: [Option<TrackedKey>; 4],
    pressed_keys: HashMap<String, TrackedKey>,
    cmd_held_keys: Vec<String>,
    pressed_mouse_buttons: HashSet<ProtocolMouseButton>,
    last_pointer: Option<NormalizedCoord>,
    last_window_cursor: Option<(f32, f32)>,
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
                "v" => Some(LocalShortcutAction::ToggleGameMode),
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
            "g" => Some(LocalShortcutAction::ToggleCursorMode),
            "h" => Some(LocalShortcutAction::ToggleTelemetryHud),
            "u" => Some(LocalShortcutAction::ToggleMiniWindow),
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

    /// 计算应用 `ModifierMappingPolicy` 后的有效协议修饰键位图。
    fn effective_mapped_flags(
        &self,
        modifiers: Modifiers,
        policy: ModifierMappingPolicy,
    ) -> ModifierFlags {
        policy.remap_modifier_flags(to_modifier_flags(modifiers))
    }

    /// 向输出序列追加一个修饰键按下事件，并记录其真实映射后的 `(scancode, hid_usage)` 以保证释放严格成对。
    fn push_modifier_press(
        &mut self,
        slot: usize,
        raw_hid: u16,
        policy: ModifierMappingPolicy,
        mapped_flags: ModifierFlags,
        events: &mut Vec<ReliableInputEvent>,
    ) {
        let mapped_hid = policy.remap_hid_usage(raw_hid);
        let scancode = hid_to_wire_scancode(mapped_hid);
        self.pressed_modifier_hids[slot] = Some(TrackedKey {
            scancode,
            hid_usage: mapped_hid,
        });
        events.push(ReliableInputEvent::Key {
            scancode,
            hid_usage: Some(mapped_hid),
            state: KeyState::Pressed,
            modifiers: mapped_flags,
        });
    }

    /// 向输出序列追加一个修饰键释放事件，优先采用按下时记录的映射快照，防止中途改配置导致卡键。
    fn push_modifier_release(
        &mut self,
        slot: usize,
        fallback_raw_hid: u16,
        policy: ModifierMappingPolicy,
        mapped_flags: ModifierFlags,
        events: &mut Vec<ReliableInputEvent>,
    ) {
        let tracked = self.pressed_modifier_hids[slot].take().unwrap_or_else(|| {
            let mapped_hid = policy.remap_hid_usage(fallback_raw_hid);
            TrackedKey {
                scancode: hid_to_wire_scancode(mapped_hid),
                hid_usage: mapped_hid,
            }
        });
        events.push(ReliableInputEvent::Key {
            scancode: tracked.scancode,
            hid_usage: Some(tracked.hid_usage),
            state: KeyState::Released,
            modifiers: mapped_flags,
        });
    }

    /// 清空本地键盘追踪态而不生成远端事件（用于非推流与观看模式）。
    fn clear_local_tracking(&mut self) {
        self.pressed_keys.clear();
        self.cmd_held_keys.clear();
        self.pressed_modifier_hids = [None; 4];
        self.modifiers = Modifiers::none();
    }

    /// 构造释放全部已按下按键（严格先非修饰键、后修饰键）+ `ReleaseAllModifiers` 的防卡键序列并清空本地态。
    fn release_all_for_guard(&mut self) -> Vec<ReliableInputEvent> {
        let mut tracked: Vec<(String, TrackedKey)> = self.pressed_keys.drain().collect();
        // 稳定排序：非修饰键（false）严格排在修饰键（true）之前，彻底杜绝释放修饰键先于普通键的误触发。
        tracked.sort_by(|(name_a, key_a), (name_b, key_b)| {
            is_modifier_hid(key_a.hid_usage)
                .cmp(&is_modifier_hid(key_b.hid_usage))
                .then_with(|| name_a.cmp(name_b))
        });
        let mut events = Vec::with_capacity(tracked.len() + 1);
        for (_, key) in tracked {
            events.push(ReliableInputEvent::Key {
                scancode: key.scancode,
                hid_usage: Some(key.hid_usage),
                state: KeyState::Released,
                modifiers: ModifierFlags::default(),
            });
        }
        self.cmd_held_keys.clear();
        self.pressed_modifier_hids = [None; 4];
        self.modifiers = Modifiers::none();
        events.push(ReliableInputEvent::ReleaseAllModifiers);
        events
    }
}

/// 将 GPUI `Modifiers` 转换为协议层 `ModifierFlags` 位图。
pub fn to_modifier_flags(modifiers: Modifiers) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if modifiers.shift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if modifiers.control {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if modifiers.alt {
        flags = flags.with(ModifierFlags::ALT);
    }
    if modifiers.platform {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 将 GPUI 鼠标按钮（含前进/后退侧键）映射到协议层 `MouseButton`。
pub const fn map_mouse_button(button: GpuiMouseButton) -> ProtocolMouseButton {
    match button {
        GpuiMouseButton::Left => ProtocolMouseButton::Left,
        GpuiMouseButton::Right => ProtocolMouseButton::Right,
        GpuiMouseButton::Middle => ProtocolMouseButton::Middle,
        GpuiMouseButton::Navigate(NavigationDirection::Back) => ProtocolMouseButton::Back,
        GpuiMouseButton::Navigate(NavigationDirection::Forward) => ProtocolMouseButton::Forward,
    }
}

/// 判断 USB HID Usage ID 是否属于左右 8 个修饰键区间（`0xE0..=0xE7`）。
pub const fn is_modifier_hid(hid_usage: u16) -> bool {
    hid_usage >= hid::usage::CONTROL_LEFT && hid_usage <= hid::usage::META_RIGHT
}

/// 将 USB HID Usage ID 解析为协议兼容 Windows PS/2 Set-1 线缆扫描码（无单字节映射时安全归零，由 `hid_usage` 主导）。
pub fn hid_to_wire_scancode(hid_usage: u16) -> u32 {
    hid::hid_to_win_scancode(hid_usage)
        .map(|sc| sc.to_wire_scancode())
        .unwrap_or(0)
}

/// 将 GPUI / W3C 逻辑键名解析为 USB HID Usage Page 0x07 键码，补齐 Numpad、右修饰键、ContextMenu 与 Pause/Break 别名。
pub fn resolve_key_name_to_hid(key_name: &str) -> Option<u16> {
    if let Some(code) = hid::key_name_to_hid(key_name) {
        return Some(code);
    }
    let compact: String = key_name
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-' && !ch.is_ascii_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if let Some(code) = hid::key_name_to_hid(&compact) {
        return Some(code);
    }
    let extra = match compact.as_str() {
        "leftcontrol" | "leftctrl" => hid::usage::CONTROL_LEFT,
        "rightcontrol" | "rightctrl" => hid::usage::CONTROL_RIGHT,
        "leftshift" => hid::usage::SHIFT_LEFT,
        "rightshift" => hid::usage::SHIFT_RIGHT,
        "leftalt" | "leftoption" => hid::usage::ALT_LEFT,
        "rightalt" | "rightoption" => hid::usage::ALT_RIGHT,
        "leftmeta" | "leftwin" | "leftsuper" | "leftcommand" | "leftcmd" => hid::usage::META_LEFT,
        "rightmeta" | "rightwin" | "rightsuper" | "rightcommand" | "rightcmd" => {
            hid::usage::META_RIGHT
        }
        "pausebreak" => hid::usage::PAUSE,
        "numpaddot" => 0x63,
        "numpadplus" => 0x57,
        "numpadminus" => 0x56,
        "numpadstar" => 0x55,
        "numpadslash" => 0x54,
        _ => return None,
    };
    Some(extra)
}

/// 将 GPUI 逻辑键名经由 USB HID 0x07 枢纽映射为 XT Set 1 扫描码（扩展键高字节为 `0xE0`），屏蔽平台差异。
pub fn key_name_to_scancode(key_name: &str) -> Option<u32> {
    let hid_usage = resolve_key_name_to_hid(key_name)?;
    hid::hid_to_win_scancode(hid_usage).map(|sc| sc.to_wire_scancode())
}
