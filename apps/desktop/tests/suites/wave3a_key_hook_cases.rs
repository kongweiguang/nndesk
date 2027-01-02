//! Wave 3A Windows 低级键盘钩子修饰键保序与外部抬起透传测试子集。
//! @author kongweiguang

use super::*;

/// 回归测试：未由本钩子吞掉 `KeyDown` 的任何 `KeyUp`（如在 NNDesk 外按下 `Win` 后切入释放）绝不能被吞掉，
/// 同时校验被吞 `LWin` 时的 `META` 修饰位保留，以及 `Alt+Tab`/`Alt+F4`/`Alt+Esc`/`Ctrl+Esc` 前置修饰保序。
#[test]
fn win_key_hook_never_swallows_untracked_key_up_and_preserves_meta_and_combo_order() {
    let mut intercepted_down: HashMap<u32, u16> = HashMap::new();

    // 1. 外部按下、切入 NNDesk 后抬起的系统键 KeyUp 严禁被吞掉（返回 None）。
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x5B,
            0x5B,
            false,
            HookPhysicalModifiers::default(),
        ),
        None,
        "未拦截 KeyDown 的 LWin KeyUp 绝不能被吞掉，否则会导致本机 Win 键卡死"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x09,
            0x0F,
            false,
            HookPhysicalModifiers {
                alt: true,
                ..Default::default()
            },
        ),
        None,
        "未拦截 KeyDown 的 Alt+Tab KeyUp 绝不能被吞掉"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x73,
            0x3E,
            false,
            HookPhysicalModifiers {
                alt: true,
                ..Default::default()
            },
        ),
        None,
        "未拦截 KeyDown 的 Alt+F4 KeyUp 绝不能被吞掉"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x2C,
            0x37,
            false,
            HookPhysicalModifiers::default(),
        ),
        None,
        "未拦截 KeyDown 的 PrintScreen KeyUp 绝不能被吞掉"
    );

    // 2. 在 NNDesk 内按下的 LWin 被记录后，即使物理查询 `lwin=false`，后续按键仍必须携带 META 修饰位。
    let lwin_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x5B,
        0x5B,
        true,
        HookPhysicalModifiers::default(),
    )
    .expect("LWin KeyDown must be intercepted");
    assert_eq!(lwin_down.len(), 1);
    assert!(intercepted_down.contains_key(&0x5B));
    let mods_with_swallowed_lwin = build_hook_modifiers(
        0x2C,
        true,
        HookPhysicalModifiers::default(),
        &intercepted_down,
    );
    assert!(
        mods_with_swallowed_lwin.contains(ModifierFlags::META),
        "LWin 被低级钩子吞掉后，intercepted_down 仍必须补齐 META 修饰位"
    );

    // 匹配的一次 LWin KeyUp 被正常拦截并移除，二次重复 KeyUp 不再拦截。
    let lwin_up = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x5B,
        0x5B,
        false,
        HookPhysicalModifiers::default(),
    )
    .expect("matching LWin KeyUp must be intercepted");
    assert_eq!(lwin_up.len(), 1);
    assert!(matches!(
        lwin_up[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE3),
            state: KeyState::Released,
            modifiers,
            ..
        } if !modifiers.contains(ModifierFlags::META)
    ));
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x5B,
            0x5B,
            false,
            HookPhysicalModifiers::default(),
        ),
        None
    );

    // 3. Alt+Tab / Alt+F4 / Alt+Esc / Ctrl+Esc 按下时必须在目标键之前同步前置 LAlt(0xE2) / LCtrl(0xE0) Pressed。
    let alt_tab_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x09,
        0x0F,
        true,
        HookPhysicalModifiers {
            alt: true,
            ..Default::default()
        },
    )
    .expect("Alt+Tab KeyDown must be intercepted");
    assert_eq!(alt_tab_down.len(), 2);
    assert!(matches!(
        alt_tab_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE2),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert!(matches!(
        alt_tab_down[1],
        ReliableInputEvent::Key {
            hid_usage: Some(0x2B),
            state: KeyState::Pressed,
            ..
        }
    ));
    let alt_tab_up = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x09,
        0x0F,
        false,
        HookPhysicalModifiers {
            alt: true,
            ..Default::default()
        },
    )
    .expect("matching Tab KeyUp must be intercepted");
    assert_eq!(alt_tab_up.len(), 1);
    assert!(matches!(
        alt_tab_up[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0x2B),
            state: KeyState::Released,
            ..
        }
    ));

    let ctrl_esc_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x1B,
        0x01,
        true,
        HookPhysicalModifiers {
            ctrl: true,
            ..Default::default()
        },
    )
    .expect("Ctrl+Esc KeyDown must be intercepted");
    assert_eq!(ctrl_esc_down.len(), 2);
    assert!(matches!(
        ctrl_esc_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE0),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert!(matches!(
        ctrl_esc_down[1],
        ReliableInputEvent::Key {
            hid_usage: Some(0x29),
            state: KeyState::Pressed,
            ..
        }
    ));
}

/// 验证迷你窗物理像素尺寸在标准 DPI、高分屏（125%/150%/200%）及 DPI 查询回退（0）下按 520×340 基准准确缩放。
#[test]
fn mini_window_dpi_scaling_matches_standard_and_hidpi_factors() {
    assert_eq!(scale_mini_window_size_for_dpi(0), (520, 340));
    assert_eq!(scale_mini_window_size_for_dpi(96), (520, 340));
    assert_eq!(scale_mini_window_size_for_dpi(120), (650, 425));
    assert_eq!(scale_mini_window_size_for_dpi(144), (780, 510));
    assert_eq!(scale_mini_window_size_for_dpi(192), (1040, 680));
}
