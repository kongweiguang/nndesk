//! Linux Wayland XDG Desktop Portal (`org.freedesktop.portal.RemoteDesktop`) 键鼠输入注入器。
//!
//! 关键工程契约：
//! - 复用 `WaylandPortalCapturer` 建立的同一 `RemoteDesktop` 联合会话句柄，避免二次授权；
//! - `NotifyKeyboardKeycode` 严格发送裸 Linux `evdev` 键码（**不加 8**）；
//! - `NotifyPointerMotionAbsolute` 针对目标流逻辑尺寸与 KDE/Niri 分数缩放精确换算；
//! - `NotifyPointerButton` 使用标准 Linux `BTN_LEFT=272..BTN_EXTRA=276`；
//! - `NotifyPointerAxisDiscrete` 适配 KWin `< 6.8.80` 的 10× 滚轮倍率差异；
//! - 自维护 `ModifierState`（Portal 无查询键态接口）防卡键，并通过纯 ASCII keysym + 非 ASCII `Shift+Insert` 完整支持 Unicode。
//!
//! @author kongweiguang

mod state;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use nndesk_proto::{
    KeyState, ModifierFlags, MouseButton, ReliableInputEvent,
    protocol::hid::{hid_to_linux_evdev, resolve_hid_usage, usage},
};
use nndesk_session_core::{
    AppError,
    ports::media::{DisplayInfo, InputInjector},
};
use tracing::{debug, info, warn};
use zbus::zvariant::Value;

use self::state::{
    ALL_MODIFIER_EVDEV_CODES, EVDEV_BTN_EXTRA, EVDEV_BTN_LEFT, EVDEV_BTN_MIDDLE, EVDEV_BTN_RIGHT,
    EVDEV_BTN_SIDE, PORTAL_AXIS_HORIZONTAL, PORTAL_AXIS_VERTICAL, PORTAL_BUS_NAME,
    PORTAL_KEY_PRESSED, PORTAL_KEY_RELEASED, PORTAL_OBJECT_PATH, PortalModifierState,
    REMOTE_DESKTOP_IFACE, write_wayland_clipboard_text,
};
use crate::capture::{
    linux_session::{
        WheelStepAccumulator, compute_wayland_pointer_scale, map_normalized_to_wayland_stream,
        map_relative_wayland_delta, scale_portal_discrete_scroll,
    },
    linux_wayland::{
        WaylandPortalSharedSession, WaylandPortalStreamInfo, active_wayland_portal_session,
    },
};

/// 基于 `zbus 5` 的 Wayland `RemoteDesktop` Portal 键鼠注入器。
pub struct WaylandPortalInjector {
    rt: tokio::runtime::Runtime,
    session: Arc<WaylandPortalSharedSession>,
    streams_by_id: HashMap<u16, WaylandPortalStreamInfo>,
    display_overrides: HashMap<u16, (u32, u32)>,
    primary_display_id: Option<u16>,
    modifier_state: PortalModifierState,
    pressed_evdev_keys: HashSet<u16>,
    pressed_mouse_buttons: HashSet<i32>,
    wheel_acc: WheelStepAccumulator,
}

impl WaylandPortalInjector {
    /// 基于给定共享 Portal 会话构造注入器；若该会话未启用 `RemoteDesktop` 则返回清晰错误。
    pub fn from_shared_session(
        session: Arc<WaylandPortalSharedSession>,
        displays: Vec<DisplayInfo>,
    ) -> Result<Self, AppError> {
        if !session.remote_desktop_enabled {
            return Err(AppError::PermissionDenied(
                "当前 Wayland Portal 会话未授予 RemoteDesktop 输入权限（仅启用 ScreenCast）"
                    .to_owned(),
            ));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| AppError::Media(format!("创建 Portal 输入运行时失败：{err}")))?;

        let mut streams_by_id = HashMap::new();
        for stream in &session.streams {
            streams_by_id.insert(stream.display_id, stream.clone());
        }
        let primary_display_id = session.streams.first().map(|s| s.display_id);

        let mut injector = Self {
            rt,
            session,
            streams_by_id,
            display_overrides: HashMap::new(),
            primary_display_id,
            modifier_state: PortalModifierState::default(),
            pressed_evdev_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            wheel_acc: WheelStepAccumulator::new(),
        };
        injector.refresh_displays(displays);
        info!(
            stream_count = injector.streams_by_id.len(),
            desktop = ?injector.session.xdg_current_desktop,
            kwin_version = ?injector.session.kwin_version,
            "Linux Wayland RemoteDesktop Portal 键鼠注入器已就绪"
        );
        Ok(injector)
    }

    /// 绑定当前进程活跃的共享 Wayland Portal 会话构造注入器。
    pub fn from_active_session(displays: Vec<DisplayInfo>) -> Result<Self, AppError> {
        let session = active_wayland_portal_session().ok_or_else(|| {
            AppError::Media(
                "尚未建立 Wayland RemoteDesktop Portal 采屏会话，无法初始化 Portal 输入注入器"
                    .to_owned(),
            )
        })?;
        Self::from_shared_session(session, displays)
    }

    /// 返回当前自维护的修饰键状态位图（Portal 不提供查询接口时的权威状态视图）。
    pub fn modifier_flags(&self) -> ModifierFlags {
        self.modifier_state.to_flags()
    }

    /// 刷新显示器逻辑尺寸覆盖表（供多屏分辨率热变更后修正坐标缩放）。
    pub fn refresh_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.display_overrides.clear();
        for info in displays {
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.display_overrides
                .insert(info.id, (info.width, info.height));
        }
    }

    /// 解析目标显示器对应的 Portal 流元数据，未命中时回退主显示器流。
    fn resolve_stream(&self, display_id: u16) -> Option<&WaylandPortalStreamInfo> {
        self.streams_by_id.get(&display_id).or_else(|| {
            self.primary_display_id
                .and_then(|id| self.streams_by_id.get(&id))
                .or_else(|| self.session.streams.first())
        })
    }

    /// 计算当前目标流的指针缩放因子（仅 KDE / Niri 在物理与逻辑尺寸不同时缩放）。
    fn active_pointer_scale(&self, stream: &WaylandPortalStreamInfo) -> f64 {
        let physical_w = self
            .display_overrides
            .get(&stream.display_id)
            .map_or(stream.logical_width, |(w, _)| *w);
        compute_wayland_pointer_scale(
            physical_w,
            stream.logical_width,
            self.session.xdg_current_desktop.as_deref(),
        )
    }

    /// 调用 `RemoteDesktop.NotifyKeyboardKeycode` 发送裸 Linux `evdev` 键码（**严禁 +8**）。
    fn notify_keycode(&self, evdev_code: u16, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyKeyboardKeycode",
                &(&path, opts, i32::from(evdev_code), state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyKeyboardKeycode(evdev={evdev_code}, pressed={pressed}) 失败：{err}"
                ))
            })?;
            Ok(())
        })
    }

    /// 调用 `RemoteDesktop.NotifyKeyboardKeysym` 发送单个可打印 ASCII XKB keysym。
    fn notify_keysym(&self, keysym: i32, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyKeyboardKeysym",
                &(&path, opts, keysym, state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyKeyboardKeysym(keysym={keysym:#x}) 失败：{err}"
                ))
            })?;
            Ok(())
        })
    }

    /// 调用 `RemoteDesktop.NotifyPointerButton` 发送标准 `evdev` 鼠标按钮事件。
    fn notify_pointer_button(&self, btn_code: i32, pressed: bool) -> Result<(), AppError> {
        let state = if pressed {
            PORTAL_KEY_PRESSED
        } else {
            PORTAL_KEY_RELEASED
        };
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerButton",
                &(&path, opts, btn_code, state),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerButton(btn={btn_code}) 失败：{err}"
                ))
            })?;
            Ok(())
        })
    }

    /// 调用 `RemoteDesktop.NotifyPointerAxisDiscrete` 发送离散滚轮事件（已适配 KWin `< 6.8.80` 倍率）。
    fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> Result<(), AppError> {
        if steps == 0 {
            return Ok(());
        }
        let scaled = scale_portal_discrete_scroll(
            steps,
            self.session.xdg_current_desktop.as_deref(),
            self.session.kwin_version.as_deref(),
        );
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();
        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerAxisDiscrete",
                &(&path, opts, axis, scaled),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerAxisDiscrete(axis={axis}, steps={scaled}) 失败：{err}"
                ))
            })?;
            Ok(())
        })
    }

    /// 注入 Unicode 文本：纯可打印 ASCII 走 `NotifyKeyboardKeysym`，含中文/Emoji 等非 ASCII 走剪贴板 + `Shift+Insert`。
    fn send_unicode_text(&self, text: &str) -> Result<(), AppError> {
        if text.is_empty() {
            return Ok(());
        }
        let all_printable_ascii = text.bytes().all(|b| (0x20..=0x7E).contains(&b));
        if all_printable_ascii {
            for b in text.bytes() {
                let keysym = i32::from(b);
                self.notify_keysym(keysym, true)?;
                self.notify_keysym(keysym, false)?;
            }
            return Ok(());
        }

        if !write_wayland_clipboard_text(text) {
            warn!("Wayland 剪贴板工具（wl-copy/xclip）不可用，跳过非 ASCII Unicode 注入");
            return Ok(());
        }
        let Some(shift_evdev) = hid_to_linux_evdev(usage::SHIFT_LEFT) else {
            return Ok(());
        };
        let Some(insert_evdev) = hid_to_linux_evdev(usage::INSERT) else {
            return Ok(());
        };

        // 严格保证即使 Insert 失败也释放 LeftShift，杜绝卡键。
        self.notify_keycode(shift_evdev, true)?;
        let down_ins = self.notify_keycode(insert_evdev, true);
        let up_ins = self.notify_keycode(insert_evdev, false);
        let up_shift = self.notify_keycode(shift_evdev, false);
        down_ins?;
        up_ins?;
        up_shift
    }
}

impl InputInjector for WaylandPortalInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        match event {
            ReliableInputEvent::Key {
                scancode,
                hid_usage,
                state,
                ..
            } => {
                let Some(hid) = resolve_hid_usage(*scancode, *hid_usage) else {
                    debug!(scancode, ?hid_usage, "Portal 忽略无法映射到 USB HID 的键码");
                    return Ok(());
                };
                let Some(evdev_code) = hid_to_linux_evdev(hid) else {
                    debug!(hid, "Portal 忽略无对应 evdev 键码的 HID 键");
                    return Ok(());
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.notify_keycode(evdev_code, true)?;
                    self.modifier_state.update(evdev_code, true);
                    self.pressed_evdev_keys.insert(evdev_code);
                } else {
                    // 抬起时先清本地状态再发 D-Bus，避免偶发失败造成自维护修饰键永久卡死。
                    self.modifier_state.update(evdev_code, false);
                    self.pressed_evdev_keys.remove(&evdev_code);
                    self.notify_keycode(evdev_code, false)?;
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
                let btn_code = match button {
                    MouseButton::Left => EVDEV_BTN_LEFT,
                    MouseButton::Right => EVDEV_BTN_RIGHT,
                    MouseButton::Middle => EVDEV_BTN_MIDDLE,
                    MouseButton::Back => EVDEV_BTN_SIDE,
                    MouseButton::Forward => EVDEV_BTN_EXTRA,
                };
                let pressed = *state == KeyState::Pressed;
                if pressed {
                    self.pressed_mouse_buttons.insert(btn_code);
                } else {
                    self.pressed_mouse_buttons.remove(&btn_code);
                }
                self.notify_pointer_button(btn_code, pressed)
            }
            ReliableInputEvent::MouseWheel {
                delta_x,
                delta_y,
                high_resolution,
            } => {
                let (steps_x, steps_y) =
                    self.wheel_acc.consume(*delta_x, *delta_y, *high_resolution);
                // Wayland 垂直轴正值向下，协议层正值向上，故对 Y 轴取反。
                if steps_y != 0 {
                    self.notify_pointer_axis_discrete(PORTAL_AXIS_VERTICAL, -steps_y)?;
                }
                if steps_x != 0 {
                    self.notify_pointer_axis_discrete(PORTAL_AXIS_HORIZONTAL, steps_x)?;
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
        let Some(stream) = self.resolve_stream(display_id) else {
            return Ok(());
        };
        let (x, y) = map_normalized_to_wayland_stream(
            x_norm,
            y_norm,
            stream.logical_width,
            stream.logical_height,
        );
        let node_id = stream.pipewire_node_id;
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();

        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerMotionAbsolute",
                &(&path, opts, node_id, x, y),
            )
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Portal NotifyPointerMotionAbsolute(node={node_id}, x={x:.1}, y={y:.1}) 失败：{err}"
                ))
            })?;
            Ok(())
        })
    }

    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let scale = self
            .primary_display_id
            .and_then(|id| self.resolve_stream(id))
            .map_or(1.0, |stream| self.active_pointer_scale(stream));
        let (fx, fy) = map_relative_wayland_delta(dx, dy, scale);
        let conn = self.session.conn.clone();
        let path = self.session.session_path.clone();

        self.rt.block_on(async move {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            conn.call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some(REMOTE_DESKTOP_IFACE),
                "NotifyPointerMotion",
                &(&path, opts, fx, fy),
            )
            .await
            .map_err(|err| AppError::Media(format!("Portal NotifyPointerMotion 失败：{err}")))?;
            Ok(())
        })
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.wheel_acc.reset();
        self.modifier_state.clear();

        let held_buttons: Vec<i32> = self.pressed_mouse_buttons.drain().collect();
        for btn_code in held_buttons {
            let _ = self.notify_pointer_button(btn_code, false);
        }
        let held: Vec<u16> = self.pressed_evdev_keys.drain().collect();
        for code in held {
            if !ALL_MODIFIER_EVDEV_CODES.contains(&code) {
                let _ = self.notify_keycode(code, false);
            }
        }
        for code in ALL_MODIFIER_EVDEV_CODES {
            let _ = self.notify_keycode(code, false);
        }
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.refresh_displays(displays);
    }
}
