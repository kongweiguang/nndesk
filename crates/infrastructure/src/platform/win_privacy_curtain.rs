//! Windows 零闪烁 `WDA_EXCLUDEFROMCAPTURE` 防窥保护幕与物理 `Ctrl+Alt+P` 紧急退出锁屏模块。
//!
//! 根因治本说明：
//! - 彻底修复旧版 `MonitorPowerOff` 发送 `SC_MONITORPOWER` 后一遇远端 `SendInput` 立即点亮物理屏泄密的缺陷：
//!   `BlackoutCurtain`（隐私屏保提示幕）与 `MonitorPowerOff`（纯黑 0 亮度防窥幕）统一采用 `WDA_EXCLUDEFROMCAPTURE`
//!   全屏置顶防捕获窗口，远端高频键鼠注入绝不唤醒泄密，且 DXGI 抓屏零闪烁；
//! - 专用低级键盘钩子仅识别非注入（`(flags & LLKHF_INJECTED) == 0`）的被控端物理按键 `Ctrl+Alt+P`：
//!   触发瞬间**先执行 `LockWorkStation` 锁屏，再撤销防窥幕布**，杜绝撤幕瞬间泄露未锁桌面，同时免疫远端 `SendInput` 误触。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex, OnceLock};

use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;

/// 隐私防窥屏保幕居中显示的主提示文案。
pub const PRIVACY_CURTAIN_NOTICE_TEXT: &str = "隐私防窥模式已开启 · 屏幕已被远程安全保护";

/// 隐私防窥屏保幕副标题：告知被控端现场用户紧急解除并安全锁屏的物理组合键。
pub const PRIVACY_EMERGENCY_EXIT_HINT_TEXT: &str =
    "本机物理键盘按 Ctrl + Alt + P 可紧急退出防窥并立即锁定屏幕";

/// Win32 `KBDLLHOOKSTRUCT::flags` 中标识合成输入（`SendInput` / `keybd_event`）的标志位。
pub const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

/// Win32 键盘虚拟键码常量（供纯逻辑物理热键状态机与测试共享）。
pub const VK_P_CODE: u32 = 0x50;
pub const VK_CONTROL_CODE: u32 = 0x11;
pub const VK_LCONTROL_CODE: u32 = 0xA2;
pub const VK_RCONTROL_CODE: u32 = 0xA3;
pub const VK_MENU_CODE: u32 = 0x12;
pub const VK_LMENU_CODE: u32 = 0xA4;
pub const VK_RMENU_CODE: u32 = 0xA5;

/// 纯逻辑物理键盘 `Ctrl+Alt+P` 检测状态机：严格过滤 `LLKHF_INJECTED` 远端合成按键，仅响应真实物理键盘触发。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalEmergencyHotkeyTracker {
    ctrl_down: bool,
    alt_down: bool,
    armed_latch: bool,
}

impl PhysicalEmergencyHotkeyTracker {
    /// 构造初始空闲的物理紧急退出热键状态机。
    pub const fn new() -> Self {
        Self {
            ctrl_down: false,
            alt_down: false,
            armed_latch: false,
        }
    }

    /// 输入一次低级键盘事件 `(vk_code, is_key_down, flags)`，若刚达成物理 `Ctrl+Alt+P` 按下边沿则返回 `true`。
    ///
    /// 安全约束：任何带 `LLKHF_INJECTED_FLAG (0x10)` 的远端注入事件一律忽略并返回 `false`，
    /// 保证主控端在远端编辑器按 `Ctrl+Alt+P` 绝不误关防窥或误锁被控端。
    pub fn on_key_event(&mut self, vk_code: u32, is_key_down: bool, flags: u32) -> bool {
        if (flags & LLKHF_INJECTED_FLAG) != 0 {
            return false;
        }
        match vk_code {
            VK_CONTROL_CODE | VK_LCONTROL_CODE | VK_RCONTROL_CODE => {
                self.ctrl_down = is_key_down;
                if !is_key_down {
                    self.armed_latch = false;
                }
                false
            }
            VK_MENU_CODE | VK_LMENU_CODE | VK_RMENU_CODE => {
                self.alt_down = is_key_down;
                if !is_key_down {
                    self.armed_latch = false;
                }
                false
            }
            VK_P_CODE => {
                if is_key_down && self.ctrl_down && self.alt_down && !self.armed_latch {
                    self.armed_latch = true;
                    true
                } else {
                    if !is_key_down {
                        self.armed_latch = false;
                    }
                    false
                }
            }
            _ => false,
        }
    }

    /// 重置内部修饰键状态（在防窥模式关闭或切换时调用）。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// 物理紧急退出发生时的回调类型（负责立即调用 `LockWorkStation` 并同步清理适配器防窥状态）。
pub type EmergencyPrivacyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

static EMERGENCY_CALLBACK: OnceLock<Mutex<Option<EmergencyPrivacyExitCallback>>> = OnceLock::new();

/// 注册或替换物理 `Ctrl+Alt+P` 紧急退出后的上层同步回调（供 `SystemControlAdapter` 同步状态与解锁键鼠）。
pub fn register_privacy_emergency_exit_callback(cb: Option<EmergencyPrivacyExitCallback>) {
    let slot = EMERGENCY_CALLBACK.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
}

/// 取出当前登记的紧急退出回调克隆引用。
#[cfg(windows)]
pub(crate) fn current_emergency_callback() -> Option<EmergencyPrivacyExitCallback> {
    EMERGENCY_CALLBACK
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
}

/// 应用指定的 Windows 隐私防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
pub fn set_windows_privacy_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::set_mode(mode)
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "当前非 Windows 平台，不支持 Windows 防捕获隐私黑幕".to_owned(),
        })
    }
}

/// 查询底层防窥幕布 GUI 运行时当前实际生效的模式（物理 `Ctrl+Alt+P` 紧急退出后自动变为 `Off`）。
pub fn current_windows_privacy_mode() -> PrivacyScreenMode {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::active_mode()
    }
    #[cfg(not(windows))]
    {
        PrivacyScreenMode::Off
    }
}

/// 主动关闭并回收隐私防窥后台 GUI 线程。
pub fn shutdown_windows_privacy_curtain() {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::shutdown();
    }
}
