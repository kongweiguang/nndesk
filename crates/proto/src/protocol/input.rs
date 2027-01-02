//! 平台无关可靠输入事件与归一化坐标契约，运行在 Plane 0 最高优可靠流以彻底杜绝卡键。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// 按键与鼠标按钮状态，显式区分按下与抬起。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum KeyState {
    Pressed,
    Released,
}

/// 鼠标物理按键枚举，覆盖常见五键鼠标。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// 修饰键状态位图（Shift / Ctrl / Alt / Meta），用于同步修饰键上下文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ModifierFlags(pub u8);

impl ModifierFlags {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;

    /// 判断指定修饰键位是否已置位。
    pub const fn contains(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    /// 组合额外修饰键位并返回新值。
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | flag)
    }
}

/// 归一化屏幕坐标（`0..=65535` 对应 `[0.0, 1.0]`），屏蔽不同 DPI 与分辨率缩放差异。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NormalizedCoord {
    pub x: u16,
    pub y: u16,
}

impl NormalizedCoord {
    /// 从 `[0.0, 1.0]` 浮点坐标安全夹紧转换；`NaN` 归零避免越界漂移。
    pub fn from_unit_f32(x: f32, y: f32) -> Self {
        let nx = if x.is_finite() {
            (x.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
        } else {
            0
        };
        let ny = if y.is_finite() {
            (y.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
        } else {
            0
        };
        Self { x: nx, y: ny }
    }

    /// 将归一化坐标映射到目标显示器的整数像素坐标，确保不越过 `width - 1` / `height - 1`。
    pub fn to_pixel(self, width: u32, height: u32) -> (u32, u32) {
        if width == 0 || height == 0 {
            return (0, 0);
        }
        let max_x = u64::from(width - 1);
        let max_y = u64::from(height - 1);
        let px = ((u64::from(self.x) * max_x) + (u64::from(u16::MAX) / 2)) / u64::from(u16::MAX);
        let py = ((u64::from(self.y) * max_y) + (u64::from(u16::MAX) / 2)) / u64::from(u16::MAX);
        (px as u32, py as u32)
    }
}

/// Plane 0 可靠输入事件：所有按键 Up/Down、点击、滚轮、Unicode 文本与修饰键全释放均走可靠通道。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReliableInputEvent {
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: KeyState,
        modifiers: ModifierFlags,
    },
    UnicodeText {
        text: String,
    },
    MouseButton {
        button: MouseButton,
        state: KeyState,
        display_id: u16,
        pos: Option<NormalizedCoord>,
    },
    /// 鼠标滚轮与触控板滚动事件：
    /// - `high_resolution == false`：`delta_x` / `delta_y` 表示离散滚轮格数（`±1` 为一个标准刻度，注入 Windows 时需乘以 `WHEEL_DELTA = 120`）；
    /// - `high_resolution == true`：`delta_x` / `delta_y` 表示 `1/120` 精细微步（`±120` 等价于一标准格，供高精度滚轮与触控板平滑滚动）。
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    ReleaseAllModifiers,
}
