//! Windows 物理键盘捕获的无状态纯函数：扫描码规范化、HID/VK 映射、按键分类与修饰键策略重写。
//!
//! 设计原因：
//! - 将纯映射规则与有状态按键账本 `HookCaptureState` 分离，便于直接阅读并保持模块规模可控；
//! - 确保改写与粘贴抢同步判定共用同一入口 `prepare_hook_event_for_policy`，杜绝跨策略读错位。
//!
//! @author kongweiguang

use nndesk_proto::{
    KeyState, ModifierFlags, ReliableInputEvent,
    protocol::hid::{ModifierMappingPolicy, usage},
};
use nndesk_ui::{InputBridge, LocalShortcutAction};

use super::{
    HookCaptureDecision, HookLocalAction, HookPhysicalModifiers, KeyboardCaptureMode,
    KeyboardCaptureTarget,
};

/// 规范化 Windows 钩子扫描码（E0 扩展前缀、Pause 0xE1 保留）。
pub fn normalize_hook_scancode(scan_code: u32, extended: bool) -> u32 {
    let low = scan_code & 0xFF;
    if low == 0 {
        return 0;
    }
    let prefix = (scan_code >> 8) & 0xFF;
    if prefix == 0xE1 {
        return scan_code & 0xFFFF;
    }
    if extended || prefix == 0xE0 || (scan_code & 0x0100_0000) != 0 {
        0xE000 | low
    } else {
        low
    }
}

/// 依据 USB HID Usage Page 0x07 判断是否左右 8 个修饰键。
pub fn is_modifier_hid(hid_usage: u16) -> bool {
    (0xE0..=0xE7).contains(&hid_usage)
}

/// 判断 HID 是否为左右 Windows 徽标键。
pub fn is_win_modifier(hid_usage: u16) -> bool {
    matches!(hid_usage, usage::META_LEFT | usage::META_RIGHT)
}

/// 将虚拟键码兜底映射为 USB HID Usage ID（扫描码缺失或键盘布局特殊时使用）。
pub fn vk_code_to_hid_usage(vk_code: u32) -> Option<u16> {
    match vk_code {
        0x41..=0x5A => Some(0x04 + (vk_code - 0x41) as u16),
        0x31..=0x39 => Some(0x1E + (vk_code - 0x31) as u16),
        0x30 => Some(0x27),
        0x70..=0x87 => Some(0x3A + (vk_code - 0x70) as u16),
        0xA0 => Some(usage::SHIFT_LEFT),
        0xA1 => Some(usage::SHIFT_RIGHT),
        0xA2 | 0x11 => Some(usage::CONTROL_LEFT),
        0xA3 => Some(usage::CONTROL_RIGHT),
        0xA4 | 0x12 => Some(usage::ALT_LEFT),
        0xA5 => Some(usage::ALT_RIGHT),
        0x10 => Some(usage::SHIFT_LEFT),
        0x5B => Some(usage::META_LEFT),
        0x5C => Some(usage::META_RIGHT),
        0x1B => Some(usage::ESCAPE),
        0x09 => Some(usage::TAB),
        0x0D => Some(usage::ENTER),
        0x20 => Some(usage::SPACE),
        0x08 => Some(0x2A),
        0x2E => Some(0x4C),
        0x2D => Some(0x49),
        0x24 => Some(0x4A),
        0x23 => Some(0x4D),
        0x21 => Some(0x4B),
        0x22 => Some(0x4E),
        0x25 => Some(usage::ARROW_LEFT),
        0x26 => Some(usage::ARROW_UP),
        0x27 => Some(usage::ARROW_RIGHT),
        0x28 => Some(usage::ARROW_DOWN),
        0x2C => Some(0x46),
        0x13 => Some(0x48),
        0x90 => Some(0x53),
        0x91 => Some(0x47),
        0x14 => Some(0x39),
        _ => None,
    }
}

/// 有效修饰键位图（包含 Win/Meta）。
pub fn modifier_flags_from_phys(phys: &HookPhysicalModifiers) -> ModifierFlags {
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
    if phys.lwin || phys.rwin {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 释放按键事件中清除自身对应的修饰位，保证左右修饰键释放对称。
pub(super) fn release_modifier_flags(mut flags: ModifierFlags, hid_usage: u16) -> ModifierFlags {
    let clear = match hid_usage {
        usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
        usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
        usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
        usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
        _ => None,
    };
    if let Some(bit) = clear {
        flags = ModifierFlags(flags.0 & !bit);
    }
    flags
}

/// 纯函数判定物理键在指定查看器模式下应透传、转发远端还是触发本地保留动作。
///
/// 设计约束：`CapsLock` 归入远端捕获（即使无修饰键），但必须排在本地保留动作与
/// Meta/系统组合键放行规则之后，避免破坏既有本地快捷键和未接管系统组合键语义。
pub fn classify_captured_key(
    target: &KeyboardCaptureTarget,
    vk_code: u32,
    hid_usage: u16,
    phys: &HookPhysicalModifiers,
) -> HookCaptureDecision {
    let ctrl = phys.ctrl || phys.lctrl || phys.rctrl;
    let alt = phys.alt || phys.lalt || phys.ralt;
    let shift = phys.shift || phys.lshift || phys.rshift;
    let meta = phys.lwin || phys.rwin;

    match target.mode {
        KeyboardCaptureMode::Desktop => {
            if ctrl
                && alt
                && !shift
                && !meta
                && let Some(action) = InputBridge::ctrl_alt_action_for_hid(hid_usage)
            {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(action));
            }
            if !ctrl && alt && shift && !meta && hid_usage == 0x19 {
                return HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
                    LocalShortcutAction::ToggleViewOnly,
                ));
            }
            if meta {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::TAB && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x3D && alt {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == usage::ESCAPE && (alt || ctrl) {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if hid_usage == 0x46 {
                return if target.capture_system_combos {
                    HookCaptureDecision::Remote
                } else {
                    HookCaptureDecision::PassThrough
                };
            }
            if ctrl || alt {
                return HookCaptureDecision::Remote;
            }
        }
        KeyboardCaptureMode::RemoteApp => {
            if ctrl && alt && !shift && !meta {
                match hid_usage {
                    0x10 => {
                        return HookCaptureDecision::LocalAction(HookLocalAction::ToggleAppMenu);
                    }
                    0x09 | 0x44 => {
                        return HookCaptureDecision::LocalAction(
                            HookLocalAction::ToggleAppFullscreen,
                        );
                    }
                    _ => return HookCaptureDecision::Remote,
                }
            }
            if hid_usage == 0x3D && alt && !ctrl && !meta {
                return HookCaptureDecision::LocalAction(HookLocalAction::DetachWindow);
            }
            if meta {
                return HookCaptureDecision::PassThrough;
            }
            if (hid_usage == usage::TAB || hid_usage == usage::ESCAPE) && alt {
                return HookCaptureDecision::PassThrough;
            }
            if hid_usage == 0x46 {
                return HookCaptureDecision::Remote;
            }
            if ctrl || alt {
                return HookCaptureDecision::Remote;
            }
        }
    }

    // CapsLock 是纯锁键输入，不能依赖 Ctrl/Alt 或功能键范围，否则 GPUI 会将其转成
    // ModifiersChanged 而丢失按下/抬起；放在所有放行/本地动作规则之后保持既有优先级。
    if hid_usage == usage::CAPS_LOCK || vk_code == 0x14 {
        return HookCaptureDecision::Remote;
    }

    // 未修饰时仅拦截功能键，普通文本/编辑/导航键留给 GPUI 以保留中文 IME 与本地组合输入。
    if (0x70..=0x87).contains(&vk_code) {
        HookCaptureDecision::Remote
    } else {
        HookCaptureDecision::PassThrough
    }
}

/// 判断给定 HID 是否代表标准粘贴键 `V`（用于钩子捕获 `Ctrl+V` 时保留粘贴前剪贴板抢同步）。
pub const fn is_paste_key_hid(hid_usage: u16) -> bool {
    hid_usage == 0x19
}

/// 判断可靠输入事件是否为粘贴组合键按下（触发控制器 pre-paste 同步）。
///
/// 保持原签名向后兼容：等价于 `Identity` 映射策略，供尚不知道对端 OS 的调用方使用。
pub fn is_paste_forward_event(event: &ReliableInputEvent) -> bool {
    is_paste_forward_event_for_policy(event, ModifierMappingPolicy::Identity)
}

/// 选择性地按本机→远端修饰键映射重写单个钩子捕获事件（只改写键事件的 HID 与修饰位图）。
///
/// 设计原因：钩子产出的可靠输入直接上行到被控端，如果不在这里应用与 GPUI 同源的
/// `ModifierMappingPolicy`，Windows 主控访问 macOS 时 `Ctrl→Command` 配置会被绕过。
pub fn remap_hook_event_for_policy(
    event: ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> ReliableInputEvent {
    match event {
        ReliableInputEvent::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        } => {
            let mapped_hid = hid_usage.map(|hid| policy.remap_hid_usage(hid));
            ReliableInputEvent::Key {
                // 仅在 HID 真的被改写时才重算线上扫描码：`Identity` 必须是逐字无操作的透传。
                scancode: match (hid_usage, mapped_hid) {
                    (Some(raw), Some(mapped)) if raw != mapped => {
                        nndesk_ui::hid_to_wire_scancode(mapped)
                    }
                    _ => scancode,
                },
                hid_usage: mapped_hid,
                state,
                modifiers: policy.remap_modifier_flags(modifiers),
            }
        }
        other => other,
    }
}

/// 判断事件在指定修饰键映射策略下是否仍是“粘贴”组合键按下。
pub fn is_paste_forward_event_for_policy(
    event: &ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> bool {
    matches!(
        event,
        ReliableInputEvent::Key {
            hid_usage: Some(hid),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if is_paste_key_hid(*hid)
            && {
                let mapped = policy.remap_modifier_flags(*modifiers);
                mapped.contains(ModifierFlags::CTRL) || mapped.contains(ModifierFlags::META)
            }
    )
}

/// 按会话当前 `ModifierMappingPolicy` 预处理钩子捕获事件：一次性返回改写后事件与“是否为粘贴触发键”。
///
/// 设计原因：低级键盘钩子回调必须零锁零分配，策略只能由调用方无锁读一次；
/// 若改写与粘贴判定各自读策略，`Ctrl↔Command` 切换瞬间可能出现
/// “事件已按新策略改写、粘贴抢同步却按旧策略丢失”的错位，故在单一入口内共用同一份策略。
pub fn prepare_hook_event_for_policy(
    event: ReliableInputEvent,
    policy: ModifierMappingPolicy,
) -> (ReliableInputEvent, bool) {
    let pre_paste = is_paste_forward_event_for_policy(&event, policy);
    (remap_hook_event_for_policy(event, policy), pre_paste)
}
