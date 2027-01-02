//! 会话命令桥接共享值对象（自 `bridge/session.rs` 拆离）。
//!
//! @author kongweiguang

use nndesk_application::CursorBitmap;
use std::sync::Arc;

use nndesk_domain::{
    CursorCaptureMode, CursorFallbackReason, CursorPresentation,
};



/// 查看方单显示器光标状态快照：由桌面端 `LiveViewerSession` 的 `ViewerCursorCoordinator`
/// 聚合后通过桥接推送给 UI 层，替换旧有的会话级 `latest_cursor_shape`，
/// 实现按显示器、按连接代次隔离的单光标渲染裁决。
#[derive(Clone, Debug, Default)]
pub struct ViewerCursorSnapshot {
    /// 已确认的采集形态（现代协议确认值或旧后端推断值）。
    pub capture_mode: CursorCaptureMode,
    /// 已确认的呈现方式。
    pub confirmed_presentation: CursorPresentation,
    /// 同 epoch 的远端光标可见性；未知时为 `None`。
    pub remote_visible: Option<bool>,
    /// 同 epoch 的远端归一化坐标（`0..=65535`）。
    pub remote_position_norm: Option<(u16, u16)>,
    /// 同 epoch 的当前光标位图；无有效形状时为 `None`。
    pub active_shape: Option<Arc<CursorBitmap>>,
    /// 当前呈现降级原因。
    pub fallback_reason: Option<CursorFallbackReason>,
    /// 协调器当前连接代次，供 UI 核对异步回调归属。
    pub generation: u64,
}

/// 远端会话窗口在主控端 OS 层的光标限制模式。
///
/// 设计原因：将 FPS 游戏所需的「隐藏光标 + `RAWINPUT` 相对位移回中」与桌面办公防误控所需的
/// 「保留绝对坐标 + 精确客户区围栏」解耦，避免单布尔开关无法表达过渡态并误触发相对锁鼠副作用。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionPointerLockMode {
    /// 不限制本地光标，也不注册原始鼠标输入。
    #[default]
    Off,
    /// 桌面窗口光标围栏：保留绝对坐标与正常光标，仅通过 OS 客户区围栏防误控本地主机。
    ConfineToWindow,
    /// 游戏相对锁鼠：`RAWINPUT` 原始相对位移 + 隐藏系统光标 + 中心回中。
    RelativeRaw,
}

/// 控制中心「声音 / 外设」子菜单展示的音频输出（扬声器）或输入（麦克风）设备摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceItem {
    /// 设备唯一标识符（`""` 或 `"default"` 代表跟随系统默认设备）。
    pub id: String,
    /// 面向用户展示的可读设备名称。
    pub name: String,
    /// 是否为操作系统当前默认音频端点。
    pub is_default: bool,
}

impl AudioDeviceItem {
    /// 构造默认的「跟随系统默认设备」选项。
    pub fn system_default(label: impl Into<String>) -> Self {
        Self {
            id: String::new(),
            name: label.into(),
            is_default: true,
        }
    }
}

