//! 键鼠输入映射、本地保留快捷键拦截、观看模式静默屏蔽与失焦防卡键测试。
//!
//! @author kongweiguang

use nndesk_application::{
    KeyState, ModifierFlags, MouseButton as ProtocolMouseButton, NormalizedCoord,
    ReliableInputEvent,
};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, LocalShortcutAction,
    gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton, NavigationDirection},
    key_name_to_scancode, map_mouse_button, to_modifier_flags,
};

/// 构造仅开启 Ctrl+Alt 的按键事件，用于验证最高优先级本地保留组合键。
fn ctrl_alt_key(key: &str) -> Keystroke {
    Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: key.to_owned(),
        key_char: None,
    }
}

#[test]
fn local_reserved_shortcuts_match_strictly_and_never_leak_to_remote() {
    assert_eq!(LOCAL_CAPTURE_KEY_CONTEXT, "NndeskRemoteCaptured");

    let cases = [
        ("f", LocalShortcutAction::ToggleFullscreen),
        ("F", LocalShortcutAction::ToggleFullscreen),
        ("left", LocalShortcutAction::PrevDisplay),
        ("ArrowLeft", LocalShortcutAction::PrevDisplay),
        ("right", LocalShortcutAction::NextDisplay),
        ("ArrowRight", LocalShortcutAction::NextDisplay),
        ("m", LocalShortcutAction::ToggleControlCenter),
        ("enter", LocalShortcutAction::ToggleCursorMode),
        ("g", LocalShortcutAction::ToggleHideFullscreenStrip),
        ("h", LocalShortcutAction::ToggleTelemetryHud),
        ("u", LocalShortcutAction::ToggleMiniWindow),
        ("t", LocalShortcutAction::OpenRemoteTerminal),
        ("end", LocalShortcutAction::SendCtrlAltDel),
        ("break", LocalShortcutAction::SendCtrlAltDel),
    ];

    for (key, expected) in cases {
        let mut bridge = InputBridge::new();
        // 先按下一个普通键，确保触发本地快捷键时预先释放并发送 ReleaseAllModifiers
        let normal = Keystroke {
            modifiers: Modifiers::none(),
            key: "a".to_owned(),
            key_char: Some("a".to_owned()),
        };
        assert!(matches!(
            bridge.on_key_down(&normal, AccessMode::FullControl, true, false),
            KeyDispatchOutcome::RemoteEvents(_)
        ));

        let outcome = bridge.on_key_down(&ctrl_alt_key(key), AccessMode::FullControl, true, false);
        match outcome {
            KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
                assert_eq!(action, expected);
                assert!(
                    pre_events.contains(&ReliableInputEvent::ReleaseAllModifiers),
                    "触发本地保留组合键前必须释放所有远端修饰键"
                );
            }
            other => panic!("期望拦截本地保留快捷键 {key}，却得到 {other:?}"),
        }
    }

    // 附加 Shift 或 Platform 修饰键的组合不应被误拦为本地快捷键
    let ctrl_alt_shift_f = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "f".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_f), None);

    // Alt+Shift+V 精准命中观看模式切换，带额外 Ctrl 时不误拦
    let alt_shift_v = Keystroke {
        modifiers: Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(
        InputBridge::match_local_shortcut(&alt_shift_v),
        Some(LocalShortcutAction::ToggleViewOnly)
    );
    let ctrl_alt_shift_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_v), None);
}

#[test]
fn view_only_mode_blocks_all_remote_inputs_but_allows_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::ViewOnly), None);
    assert!(
        bridge
            .on_modifiers_changed(
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
                AccessMode::ViewOnly
            )
            .is_empty()
    );
    assert_eq!(
        bridge.on_mouse_move(
            NormalizedCoord::from_unit_f32(0.5, 0.5),
            AccessMode::ViewOnly
        ),
        None
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Pressed,
            0,
            Some(NormalizedCoord::from_unit_f32(0.5, 0.5)),
            AccessMode::ViewOnly
        ),
        None
    );

    // 观看模式下仍允许本地快捷键显隐 HUD 或切全屏，且不发送远端释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("h"), AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleTelemetryHud,
            pre_events: Vec::new(),
        }
    );
}

#[test]
fn non_streaming_keys_never_pollute_tracked_keys_and_keep_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::FullControl, false, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.tracked_key_count(), 0);
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::FullControl), None);

    // 非推流阶段本地保留组合键仍应生效，且不产生远端预释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("f"), AccessMode::FullControl, false, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleFullscreen,
            pre_events: Vec::new(),
        }
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}

#[test]
fn focus_loss_releases_tracked_keys_and_emits_release_all_modifiers() {
    let mut bridge = InputBridge::new();
    bridge.set_capturing(true);

    let key_w = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        key: "w".to_owned(),
        key_char: Some("W".to_owned()),
    };
    assert!(matches!(
        bridge.on_key_down(&key_w, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(_)
    ));
    assert_eq!(bridge.tracked_key_count(), 1);

    let released = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(!bridge.is_capturing());
    assert_eq!(bridge.tracked_key_count(), 0);
    assert!(released.iter().any(|ev| matches!(
        ev,
        ReliableInputEvent::Key {
            scancode: 0x0011,
            state: KeyState::Released,
            ..
        }
    )));
    let release_all_count = released
        .iter()
        .filter(|ev| matches!(ev, ReliableInputEvent::ReleaseAllModifiers))
        .count();
    assert_eq!(release_all_count, 1);
    assert_eq!(
        released.last(),
        Some(&ReliableInputEvent::ReleaseAllModifiers)
    );
}

#[test]
fn scancode_modifier_flags_and_mouse_button_mappings_are_accurate() {
    assert_eq!(key_name_to_scancode("escape"), Some(0x0001));
    assert_eq!(key_name_to_scancode("enter"), Some(0x001C));
    assert_eq!(key_name_to_scancode("delete"), Some(0xE053));
    assert_eq!(key_name_to_scancode("ArrowRight"), Some(0xE04D));

    let flags = to_modifier_flags(Modifiers {
        control: true,
        shift: true,
        alt: false,
        platform: true,
        function: false,
    });
    assert!(flags.contains(ModifierFlags::CTRL));
    assert!(flags.contains(ModifierFlags::SHIFT));
    assert!(!flags.contains(ModifierFlags::ALT));
    assert!(flags.contains(ModifierFlags::META));

    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Back)),
        ProtocolMouseButton::Back
    );
    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Forward)),
        ProtocolMouseButton::Forward
    );
}

#[test]
fn game_relative_mouse_computes_deltas_blocks_view_only_and_resets_on_focus_loss() {
    let mut bridge = InputBridge::new();

    // 首个采样建立锚点不跳变
    assert_eq!(
        bridge.on_relative_mouse_move(100.0, 200.0, AccessMode::FullControl),
        None
    );
    // 后续位移准确计算相对 (dx, dy)
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        Some((18, -13))
    );
    // 零位移不产生无效包
    assert_eq!(
        bridge.on_relative_mouse_move(118.4, 187.2, AccessMode::FullControl),
        None
    );
    // 观看模式严格屏蔽相对位移
    assert_eq!(
        bridge.on_relative_mouse_move(160.0, 240.0, AccessMode::ViewOnly),
        None
    );
    // 失焦后重置相对锚点，重新获焦的首帧绝不产生大跨度跳变
    let _ = bridge.on_focus_lost(AccessMode::FullControl);
    assert_eq!(
        bridge.on_relative_mouse_move(500.0, 400.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(505.0, 392.0, AccessMode::FullControl),
        Some((5, -8))
    );
    // 极端大位移安全钳制在 i16 范围内且拒绝 NaN
    assert_eq!(
        bridge.on_relative_mouse_move(f32::NAN, 10.0, AccessMode::FullControl),
        None
    );
    assert_eq!(
        bridge.on_relative_mouse_move(100_000.0, -100_000.0, AccessMode::FullControl),
        Some((i16::MAX, i16::MIN))
    );

    // 未在画布内按下的鼠标按钮在画布外（如顶栏按钮）抬起时绝不产生幽灵释放事件
    let coord = nndesk_application::NormalizedCoord::from_unit_f32(0.25, 0.5);
    assert_eq!(
        bridge.on_mouse_move(coord, AccessMode::FullControl),
        Some(coord)
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
    // 画布内按下后拖出画布外抬起仍正常成对释放，避免远端拖拽卡死
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Pressed,
                0,
                Some(coord),
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert!(
        bridge
            .on_mouse_button(
                GpuiMouseButton::Left,
                KeyState::Released,
                0,
                None,
                AccessMode::FullControl,
            )
            .is_some()
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Released,
            0,
            None,
            AccessMode::FullControl,
        ),
        None
    );
}
