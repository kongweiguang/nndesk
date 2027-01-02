//! Windows 低级系统键盘钩子的旧版纯函数分类与释放辅助（回归测试兼容路径）。
//!
//! 设计原因：
//! - 统一精确 HWND 捕获状态机上线后，仍需保留 `classify_system_hook_key`、
//!   `resolve_intercepted_hook_events` 等无副作用纯函数，供既有系统热键回归测试直接复用；
//! - 将其与全局注册表及窗口句柄生命周期解耦，避免单文件膨胀并保持兼容接口语义稳定。
//!
//! @author kongweiguang

use std::collections::HashMap;

use nndesk_proto::{KeyState, ModifierFlags, ReliableInputEvent};

use super::HookPhysicalModifiers;

/// 将钩子停用、切换会话或销毁前残留的已拦截按键列表转换为远端非修饰键释放事件：
/// 自动跳过修饰键区间（`0xE0..=0xE7`，由会话统一的 `release_all_modifiers` 负责释放），
/// 仅为 `Tab`/`Esc`/`F4`/`PrintScreen` 等非修饰键生成 `KeyState::Released` 补偿事件以防远端卡键。
pub fn build_non_modifier_release_events(
    intercepted_down: &[(u32, u16)],
) -> Vec<ReliableInputEvent> {
    intercepted_down
        .iter()
        .copied()
        .filter(|&(_vk_code, hid_usage)| !(0xE0..=0xE7).contains(&hid_usage))
        .map(|(_vk_code, hid_usage)| ReliableInputEvent::Key {
            scancode: 0,
            hid_usage: Some(hid_usage),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
        .collect()
}

/// 纯函数判定指定虚拟键码与修饰键组合是否应由低级钩子拦截并映射为远端 HID Usage ID：
/// - 将本地保留组合交给 GPUI，保留动作与窗口输入共用 HID 分类；
/// - 拦截会被 Windows Shell/DWM 抢占的系统热键：`LWin`/`RWin`、`Alt(+Shift)+Tab`、`Alt/Ctrl+Esc`、`Alt+F4`、`PrintScreen`；
/// - 返回 `Some(hid_usage)` 表示拦截并转发到远端，返回 `None` 表示原样透传给本地窗口与操作系统。
pub fn classify_system_hook_key(vk_code: u32, ctrl: bool, alt: bool, shift: bool) -> Option<u16> {
    let _ = shift;

    // 1. 严格放行 NNDesk 本地保留控制快捷键（Ctrl+Alt 组合），避免远端截走全屏/退出/切屏/菜单热键。
    if ctrl && alt && is_local_reserved_ctrl_alt_vk(vk_code) {
        return None;
    }

    // 2. 拦截会被 Windows Shell / DWM 截获的系统级组合键并转换为 USB HID Usage ID。
    match vk_code {
        // VK_LWIN -> HID Keyboard Left GUI (0xE3)
        0x5B => Some(0xE3),
        // VK_RWIN -> HID Keyboard Right GUI (0xE7)
        0x5C => Some(0xE7),
        // VK_TAB while Alt is held (Alt+Tab / Alt+Shift+Tab) -> HID Tab (0x2B)
        0x09 if alt => Some(0x2B),
        // VK_ESCAPE while Alt or Ctrl is held (Alt+Esc / Ctrl+Esc / Ctrl+Shift+Esc) -> HID Escape (0x29)
        0x1B if alt || ctrl => Some(0x29),
        // VK_F4 while Alt is held (Alt+F4) -> HID F4 (0x3D)
        0x73 if alt => Some(0x3D),
        // VK_SNAPSHOT (PrintScreen) -> HID PrintScreen (0x46)
        0x2C => Some(0x46),
        _ => None,
    }
}

/// 将 Windows 字母、功能键和控制键转换为 HID 后查询 UI 的动作表，避免重复维护快捷键语义。
pub fn is_local_reserved_ctrl_alt_vk(vk_code: u32) -> bool {
    let usage = match vk_code {
        0x41..=0x5A => 0x04 + (vk_code - 0x41) as u16,
        0x70..=0x7B => 0x3A + (vk_code - 0x70) as u16,
        0x0D => 0x28, // Enter
        0x13 => 0x48, // Pause
        0x23 => 0x4D, // End
        0x2E => 0x4C, // Delete
        0x08 => 0x2A, // Backspace
        0x25 => 0x50, // Left
        0x27 => 0x4F, // Right
        0xDB => 0x2F, // [
        0xDD => 0x30, // ]
        _ => return false,
    };
    nndesk_ui::InputBridge::ctrl_alt_action_for_hid(usage).is_some()
}

/// 纯函数构造与当前拦截按键同步的 `ModifierFlags` 位图：
/// 除实时物理采样外，额外核对 `intercepted_down` 中已拦截的 `LWin`/`RWin`，
/// 避免 `Win` 被低级钩子吞掉后 `GetAsyncKeyState` 报告失真导致远端缺少 `META` 修饰位。
pub fn build_hook_modifiers(
    vk_code: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
    intercepted_down: &HashMap<u32, u16>,
) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if phys.shift || phys.lshift || phys.rshift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if phys.ctrl || phys.lctrl || phys.rctrl {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if phys.alt || phys.lalt || phys.ralt {
        flags = flags.with(ModifierFlags::ALT);
    }
    let meta_down = match vk_code {
        0x5B => is_key_down || phys.rwin || intercepted_down.contains_key(&0x5C),
        0x5C => is_key_down || phys.lwin || intercepted_down.contains_key(&0x5B),
        _ => {
            phys.lwin
                || phys.rwin
                || intercepted_down.contains_key(&0x5B)
                || intercepted_down.contains_key(&0x5C)
        }
    };
    if meta_down {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 纯函数执行单次低级键盘钩子拦截判定并生成待发送的 FIFO 可靠输入事件序列（旧系统键回归兼容路径）：
/// - `KeyDown`：命中系统组合键时记录至 `intercepted_down`；若为依赖 `Alt`/`Ctrl` 的组合键
///   （`Alt+Tab`/`Alt+F4`/`Alt+Esc`/`Ctrl+Esc`），在目标键之前同步前置幂等 `LCtrl(0xE0)`/`LAlt(0xE2)` 按下事件，
///   确保即使 GPUI UI 线程滞后半帧，远端也严格先看到修饰键再看到目标键；
/// - `KeyUp`：严格仅当 `intercepted_down` 中存在成对记录时才拦截并移除，绝不吞掉外部切入或未拦截按键的 `KeyUp`。
pub fn resolve_intercepted_hook_events(
    intercepted_down: &mut HashMap<u32, u16>,
    vk_code: u32,
    scancode: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
) -> Option<Vec<ReliableInputEvent>> {
    let hid_usage = if is_key_down {
        let hid = classify_system_hook_key(vk_code, phys.ctrl, phys.alt, phys.shift)?;
        intercepted_down.insert(vk_code, hid);
        hid
    } else {
        intercepted_down.remove(&vk_code)?
    };

    let modifiers = build_hook_modifiers(vk_code, is_key_down, phys, intercepted_down);
    let mut events = Vec::with_capacity(3);

    if is_key_down {
        let requires_ctrl = vk_code == 0x1B && phys.ctrl;
        let requires_alt = matches!(vk_code, 0x09 | 0x73 | 0x1B) && phys.alt;
        if requires_ctrl {
            events.push(ReliableInputEvent::Key {
                scancode: 0x1D,
                hid_usage: Some(0xE0),
                state: KeyState::Pressed,
                modifiers,
            });
        }
        if requires_alt {
            events.push(ReliableInputEvent::Key {
                scancode: 0x38,
                hid_usage: Some(0xE2),
                state: KeyState::Pressed,
                modifiers,
            });
        }
    }

    events.push(ReliableInputEvent::Key {
        scancode,
        hid_usage: Some(hid_usage),
        state: if is_key_down {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        modifiers,
    });
    Some(events)
}
