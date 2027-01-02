//! Linux `/dev/uinput` 可选零弹窗内核级键鼠输入注入器（基于 `evdev 0.13`）。
//!
//! 当进程具备 `/dev/uinput` 读写权限（如已配置 udev 规则或加入 `input` 组）时可启用，
//! 全程无需 XDG Portal 弹窗：
//! - 绝对指针虚拟设备的 `ABS_X`/`ABS_Y` 范围精确覆盖全桌面多屏联合包围盒，防止多屏偏移；
//! - 键盘事件经 `nndesk_proto::protocol::hid::hid_to_linux_evdev` 直接注入裸 `evdev` 键码（**不加 8**）；
//! - 支持五键鼠标、高精度/离散滚轮、`update_displays` 拓扑热重建及 `release_all_modifiers` 防卡键。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Write,
    process::{Command, Stdio},
};

use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode,
    UinputAbsSetup, uinput::VirtualDevice,
};
use nndesk_proto::{
    KeyState, MouseButton, ReliableInputEvent,
    protocol::hid::{hid_to_linux_evdev, resolve_hid_usage, usage},
};
use nndesk_session_core::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use tracing::{debug, info, warn};

use crate::{
    capture::linux_session::{WheelStepAccumulator, compute_virtual_desktop_union},
    input::DesktopRect,
};

/// 全部 8 个标准修饰键的裸 Linux `evdev` 键码集合。
const ALL_MODIFIER_EVDEV_CODES: [u16; 8] = [42, 54, 29, 97, 56, 100, 125, 126];

/// 检测当前进程是否对 `/dev/uinput` 具备可读可写权限，用于决定是否可启用零弹窗 uinput 后端。
pub fn is_uinput_accessible() -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

/// 基于 Linux `/dev/uinput` 内核虚拟设备的零弹窗键鼠输入注入器。
pub struct LinuxUinputInjector {
    keyboard: VirtualDevice,
    rel_mouse: VirtualDevice,
    abs_mouse: VirtualDevice,
    displays: HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    desktop_union: (i32, i32, u32, u32),
    pressed_keys: HashSet<u16>,
    pressed_mouse_buttons: HashSet<u16>,
    wheel_acc: WheelStepAccumulator,
}

impl LinuxUinputInjector {
    /// 检测 `/dev/uinput` 权限并创建虚拟键盘、相对鼠标与覆盖全桌面联合包围盒的绝对指针设备。
    pub fn new(displays: Vec<DisplayInfo>) -> Result<Self, AppError> {
        if !is_uinput_accessible() {
            return Err(AppError::PermissionDenied(
                "当前进程无 `/dev/uinput` 读写权限，无法启用零弹窗 uinput 输入后端".to_owned(),
            ));
        }

        let desktop_union = compute_virtual_desktop_union(&displays).unwrap_or((0, 0, 1920, 1080));
        let keyboard = build_virtual_keyboard()?;
        let rel_mouse = build_virtual_relative_mouse()?;
        let abs_mouse = build_virtual_absolute_mouse(desktop_union)?;

        let mut injector = Self {
            keyboard,
            rel_mouse,
            abs_mouse,
            displays: HashMap::new(),
            primary_display_id: None,
            desktop_union,
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            wheel_acc: WheelStepAccumulator::new(),
        };
        injector.apply_display_map(&displays);

        info!(
            union_left = desktop_union.0,
            union_top = desktop_union.1,
            union_width = desktop_union.2,
            union_height = desktop_union.3,
            "Linux /dev/uinput 零弹窗虚拟键鼠注入器已就绪"
        );
        Ok(injector)
    }

    /// 刷新显示器映射表，若全桌面联合包围盒变化则同步重建绝对指针虚拟设备以维持 1:1 映射。
    pub fn refresh_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.apply_display_map(&displays);
        let next_union = compute_virtual_desktop_union(&displays).unwrap_or((0, 0, 1920, 1080));
        if next_union != self.desktop_union {
            match build_virtual_absolute_mouse(next_union) {
                Ok(new_abs) => {
                    self.abs_mouse = new_abs;
                    self.desktop_union = next_union;
                    info!(
                        union_left = next_union.0,
                        union_top = next_union.1,
                        union_width = next_union.2,
                        union_height = next_union.3,
                        "uinput 绝对指针包围盒已随显示器拓扑热更新"
                    );
                }
                Err(err) => {
                    warn!("热重建 uinput 绝对指针设备失败，保留旧范围：{err}");
                }
            }
        }
    }

    /// 内部刷新 `displays` 与 `primary_display_id` 索引。
    fn apply_display_map(&mut self, displays: &[DisplayInfo]) {
        self.displays.clear();
        self.primary_display_id = None;
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.displays
                .insert(info.id, DesktopRect::from_display(info));
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.displays.keys().copied().min();
        }
    }

    /// 解析目标显示器桌面矩形，未命中时回退主显示器或全桌面联合包围盒。
    fn resolve_display_rect(&self, display_id: u16) -> DesktopRect {
        if let Some(rect) = self.displays.get(&display_id) {
            return *rect;
        }
        if let Some(primary) = self
            .primary_display_id
            .and_then(|id| self.displays.get(&id))
        {
            return *primary;
        }
        DesktopRect {
            left: self.desktop_union.0,
            top: self.desktop_union.1,
            width: self.desktop_union.2,
            height: self.desktop_union.3,
        }
    }

    /// 向虚拟键盘发送单个裸 Linux `evdev` 按键事件（`1` 按下 / `0` 抬起）。
    fn emit_key(&mut self, evdev_code: u16, pressed: bool) -> Result<(), AppError> {
        let ev = InputEvent::new(EventType::KEY.0, evdev_code, i32::from(pressed));
        self.keyboard
            .emit(&[ev])
            .map_err(|err| AppError::Media(format!("uinput 发送按键 {evdev_code} 失败：{err}")))
    }

    /// 注入 Unicode 文本：借助剪贴板 + `Shift+Insert` 实现跨 Wayland/X11 应用通用粘贴。
    fn send_unicode_text(&mut self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        if !write_linux_clipboard_text(text) {
            warn!("未检测到 wl-copy/xclip/xsel，uinput 跳过 Unicode 文本注入");
            return Ok(());
        }
        let Some(shift_evdev) = hid_to_linux_evdev(usage::SHIFT_LEFT) else {
            return Ok(());
        };
        let Some(insert_evdev) = hid_to_linux_evdev(usage::INSERT) else {
            return Ok(());
        };
        self.emit_key(shift_evdev, true)?;
        let down_ins = self.emit_key(insert_evdev, true);
        let up_ins = self.emit_key(insert_evdev, false);
        let up_shift = self.emit_key(shift_evdev, false);
        down_ins?;
        up_ins?;
        up_shift
    }
}

impl InputInjector for LinuxUinputInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    debug!(scancode, ?hid_usage, "uinput 忽略无法映射到 USB HID 的键码");
                    return Ok(());
                };
                let Some(evdev_code) = hid_to_linux_evdev(hid) else {
                    debug!(hid, "uinput 忽略无对应 evdev 键码的 HID 键");
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.emit_key(evdev_code, true)?;
                    self.pressed_keys.insert(evdev_code);
                } else {
                    self.pressed_keys.remove(&evdev_code);
                    self.emit_key(evdev_code, false)?;
                }
                Ok(())
            }
            ReliableInputEvent::UnicodeText { text } => self.send_unicode_text(text),
            ReliableInputEvent::MouseButton {
                button,
                state,
                display_id,
                pos,
            } => {
                if let Some(coord) = pos {
                    self.inject_mouse_move(*display_id, coord.x, coord.y)?;
                }
                let code = match button {
                    MouseButton::Left => KeyCode::BTN_LEFT.code(),
                    MouseButton::Right => KeyCode::BTN_RIGHT.code(),
                    MouseButton::Middle => KeyCode::BTN_MIDDLE.code(),
                    MouseButton::Back => KeyCode::BTN_SIDE.code(),
                    MouseButton::Forward => KeyCode::BTN_EXTRA.code(),
                };
                let pressed = *state == KeyState::Pressed;
                let ev = InputEvent::new(EventType::KEY.0, code, i32::from(pressed));
                if pressed {
                    self.pressed_mouse_buttons.insert(code);
                } else {
                    self.pressed_mouse_buttons.remove(&code);
                }
                self.rel_mouse
                    .emit(&[ev])
                    .map_err(|err| AppError::Media(format!("uinput 发送鼠标按钮失败：{err}")))
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let mut events = Vec::with_capacity(4);
                if *high_resolution {
                    if *delta_y != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE.0,
                            RelativeAxisCode::REL_WHEEL_HI_RES.0,
                            i32::from(*delta_y),
                        ));
                    }
                    if *delta_x != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE.0,
                            RelativeAxisCode::REL_HWHEEL_HI_RES.0,
                            i32::from(*delta_x),
                        ));
                    }
                }
                let (steps_x, steps_y) =
                    self.wheel_acc.consume(*delta_x, *delta_y, *high_resolution);
                if steps_y != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL.0,
                        steps_y,
                    ));
                }
                if steps_x != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_HWHEEL.0,
                        steps_x,
                    ));
                }
                if !events.is_empty() {
                    self.rel_mouse.emit(&events).map_err(|err| {
                        AppError::Media(format!("uinput 发送滚轮事件失败：{err}"))
                    })?;
                }
                Ok(())
            }
            ReliableInputEvent::ReleaseAllModifiers => self.release_all_modifiers(),
        }
    }

    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        let rect = self.resolve_display_rect(display_id);
        let max_x = rect.width.saturating_sub(1);
        let max_y = rect.height.saturating_sub(1);
        let rel_x = ((u64::from(x_norm) * u64::from(max_x) + u64::from(u16::MAX) / 2)
            / u64::from(u16::MAX)) as i32;
        let rel_y = ((u64::from(y_norm) * u64::from(max_y) + u64::from(u16::MAX) / 2)
            / u64::from(u16::MAX)) as i32;

        let min_x = self.desktop_union.0;
        let min_y = self.desktop_union.1;
        let max_union_x = min_x.saturating_add(self.desktop_union.2.saturating_sub(1) as i32);
        let max_union_y = min_y.saturating_add(self.desktop_union.3.saturating_sub(1) as i32);

        let abs_x = rect.left.saturating_add(rel_x).clamp(min_x, max_union_x);
        let abs_y = rect.top.saturating_add(rel_y).clamp(min_y, max_union_y);

        let events = [
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, abs_x),
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, abs_y),
        ];
        self.abs_mouse
            .emit(&events)
            .map_err(|err| AppError::Media(format!("uinput 绝对指针移动失败：{err}")))
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let mut events = Vec::with_capacity(2);
        if dx != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_X.0,
                i32::from(dx),
            ));
        }
        if dy != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_Y.0,
                i32::from(dy),
            ));
        }
        self.rel_mouse
            .emit(&events)
            .map_err(|err| AppError::Media(format!("uinput 相对指针移动失败：{err}")))
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_acc.reset();
        let held_buttons: Vec<u16> = self.pressed_mouse_buttons.drain().collect();
        if !held_buttons.is_empty() {
            let btn_events: Vec<InputEvent> = held_buttons
                .into_iter()
                .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
                .collect();
            let _ = self.rel_mouse.emit(&btn_events);
        }
        let held: Vec<u16> = self.pressed_keys.drain().collect();
        let mut events = Vec::with_capacity(held.len() + ALL_MODIFIER_EVDEV_CODES.len());
        for code in held {
            if !ALL_MODIFIER_EVDEV_CODES.contains(&code) {
                events.push(InputEvent::new(EventType::KEY.0, code, 0));
            }
        }
        for code in ALL_MODIFIER_EVDEV_CODES {
            events.push(InputEvent::new(EventType::KEY.0, code, 0));
        }
        if !events.is_empty() {
            self.keyboard
                .emit(&events)
                .map_err(|err| AppError::Media(format!("uinput 释放修饰键失败：{err}")))?;
        }
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.refresh_displays(displays);
    }
}

/// 构造支持全部标准 Linux `evdev` 按键（`1..=248`）的 uinput 虚拟键盘设备。
fn build_virtual_keyboard() -> Result<VirtualDevice, AppError> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in 1u16..=248u16 {
        keys.insert(KeyCode::new(code));
    }
    VirtualDevice::builder()
        .map_err(|err| AppError::Media(format!("初始化 uinput 虚拟键盘构建器失败：{err}")))?
        .name("NNDesk Virtual Keyboard")
        .with_keys(&keys)
        .map_err(|err| AppError::Media(format!("注册 uinput 键盘按键集合失败：{err}")))?
        .build()
        .map_err(|err| AppError::Media(format!("创建 uinput 虚拟键盘设备失败：{err}")))
}

/// 构造支持相对位移、五键点击与高精度/离散滚轮的 uinput 虚拟鼠标设备。
fn build_virtual_relative_mouse() -> Result<VirtualDevice, AppError> {
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);
    keys.insert(KeyCode::BTN_RIGHT);
    keys.insert(KeyCode::BTN_MIDDLE);
    keys.insert(KeyCode::BTN_SIDE);
    keys.insert(KeyCode::BTN_EXTRA);

    let mut rel_axes = AttributeSet::<RelativeAxisCode>::new();
    rel_axes.insert(RelativeAxisCode::REL_X);
    rel_axes.insert(RelativeAxisCode::REL_Y);
    rel_axes.insert(RelativeAxisCode::REL_WHEEL);
    rel_axes.insert(RelativeAxisCode::REL_HWHEEL);
    rel_axes.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
    rel_axes.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);

    VirtualDevice::builder()
        .map_err(|err| AppError::Media(format!("初始化 uinput 相对鼠标构建器失败：{err}")))?
        .name("NNDesk Virtual Relative Mouse")
        .with_keys(&keys)
        .map_err(|err| AppError::Media(format!("注册 uinput 鼠标按键失败：{err}")))?
        .with_relative_axes(&rel_axes)
        .map_err(|err| AppError::Media(format!("注册 uinput 相对轴失败：{err}")))?
        .build()
        .map_err(|err| AppError::Media(format!("创建 uinput 相对鼠标设备失败：{err}")))
}

/// 构造 `ABS_X`/`ABS_Y` 严格覆盖全桌面多屏联合包围盒 `(left, top, width, height)` 的绝对指针设备。
fn build_virtual_absolute_mouse(union: (i32, i32, u32, u32)) -> Result<VirtualDevice, AppError> {
    let (left, top, width, height) = union;
    let max_x = left.saturating_add(width.max(1).saturating_sub(1) as i32);
    let max_y = top.saturating_add(height.max(1).saturating_sub(1) as i32);

    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(KeyCode::BTN_LEFT);

    let abs_x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_X,
        AbsInfo::new(left, left, max_x, 0, 0, 1),
    );
    let abs_y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_Y,
        AbsInfo::new(top, top, max_y, 0, 0, 1),
    );

    VirtualDevice::builder()
        .map_err(|err| AppError::Media(format!("初始化 uinput 绝对指针构建器失败：{err}")))?
        .name("NNDesk Virtual Absolute Pointer")
        .with_keys(&keys)
        .map_err(|err| AppError::Media(format!("注册 uinput 绝对指针按钮失败：{err}")))?
        .with_absolute_axis(&abs_x)
        .map_err(|err| AppError::Media(format!("注册 uinput ABS_X 范围失败：{err}")))?
        .with_absolute_axis(&abs_y)
        .map_err(|err| AppError::Media(format!("注册 uinput ABS_Y 范围失败：{err}")))?
        .build()
        .map_err(|err| AppError::Media(format!("创建 uinput 绝对指针设备失败：{err}")))
}

/// 通过 `wl-copy` / `xclip` / `xsel` 将 UTF-8 文本写入当前会话剪贴板。
fn write_linux_clipboard_text(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "text/plain;charset=utf-8"]),
        ("xclip", &["-selection", "clipboard", "-in"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}
