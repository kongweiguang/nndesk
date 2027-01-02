//! 单应用窗口输入重绑、释放检查点与几何降级补偿回归测试。
//!
//! @author kongweiguang

use super::{fixtures::*, *};

/// 同窗换代/换槽只改绑持键账本，HWND 身份变化或旧绑定不符必须拒绝改绑。
#[test]
fn held_drag_rebinds_only_for_same_window_identity_and_binding() {
    let mut engine = WindowInputEngine::default();
    let key = match resolve_win_key(30, None) {
        Some(v) => v,
        None => panic!("valid scancode 30"),
    };
    engine.keys.insert(key);
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 9,
        point: Some((120, 240)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    let rebind = |handle, input_epoch| WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle,
        input_epoch,
    };
    assert!(!engine.rebind_binding(rebind(2002, 9)));
    assert_eq!(engine.held_target(), Some((7, 2, 3)));
    assert!(!engine.rebind_binding(WindowInputRebind {
        old_slot: 1,
        ..rebind(1001, 9)
    }));
    assert!(!engine.rebind_binding(rebind(1001, 8)));
    assert!(engine.rebind_binding(rebind(1001, 9)));
    assert_eq!(engine.held_target(), Some((7, 4, 5)));
    assert_eq!(
        match engine.held {
            Some(h) => h.handle,
            None => panic!("expected held"),
        },
        1001
    );
    assert!(engine.keys.contains(&key) && engine.buttons.contains(&MouseButton::Left));
}

/// 归属改名只接受当前会话同窗旧绑定，拒绝跨会话或身份变化的偷带持键。
#[test]
fn coordinator_rebind_preserves_held_input_without_transition_release() {
    let session = SessionId::new();
    let owner = InputOwner::AppWindow {
        session_id: session,
        window_id: 7,
        generation: 3,
    };
    let mut coord = InputCoordinator {
        owner: owner.clone(),
        app: WindowInputEngine::default(),
        desktop_held: None,
        epoch: 0,
    };
    coord.app.buttons.insert(MouseButton::Left);
    coord.app.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 9,
        point: Some((10, 20)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    let rebind = |handle| WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle,
        input_epoch: 9,
    };
    assert!(!coord.rebind_app_window(SessionId::new(), rebind(1001)));
    assert!(!coord.rebind_app_window(session, rebind(2002)));
    assert_eq!(coord.owner, owner);
    assert_eq!(coord.app.held_target(), Some((7, 2, 3)));
    assert!(coord.rebind_app_window(session, rebind(1001)));
    assert_eq!(coord.app.held_target(), Some((7, 4, 5)));
    assert_eq!(
        coord.owner,
        InputOwner::AppWindow {
            session_id: session,
            window_id: 7,
            generation: 5
        }
    );
    assert!(coord.app.buttons.contains(&MouseButton::Left));
    assert_eq!(coord.epoch, 1);
}

/// 失败释放保留原账本供重试，成功后清空，不产生虚假抬起或遗漏。
#[test]
fn failed_release_preserves_ledger_until_retry_succeeds() {
    let mut engine = WindowInputEngine::default();
    engine.keys.insert(match resolve_win_key(30, None) {
        Some(v) => v,
        None => panic!("valid scancode 30"),
    });
    engine.buttons.insert(MouseButton::Left);
    assert!(
        engine
            .release_with(|_, _| Err(AppError::Media("UIPI".into())))
            .is_err()
    );
    assert_eq!(engine.keys.len(), 1);
    assert_eq!(engine.buttons.len(), 1);
    assert!(engine.retry);
    engine
        .release_with(|_, batch| {
            assert_eq!(batch.len(), 10);
            Ok(())
        })
        .unwrap_or_else(|err| panic!("unexpected test error: {err:?}"));
    assert!(engine.keys.is_empty() && engine.buttons.is_empty());
    assert!(!engine.retry);
}

/// 首次、二次和 worker 最终校验的几何变化都不得丢释放；瞬时失败必须补偿到账本归零。
#[test]
fn geometry_changed_at_every_release_check_still_releases_and_zeroes_ledger() {
    let checkpoints = [
        ("initial refresh_geometry", 0),
        ("secondary check_keyboard/check_positional", 1),
        ("worker verify_kind", 2),
    ];
    for (name, _) in checkpoints {
        let mut engine = release_ledger();
        assert_eq!(
            release_validation(Err(WindowInputOutcome::GeometryChanged), true),
            Ok(()),
            "{name} 不得把 GeometryChanged 变成丢释放"
        );
        let mut attempts = 0;
        let outcome = engine.compensate_release_with(
            WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied),
            |_, batch| {
                attempts += 1;
                assert_eq!(
                    batch.len(),
                    9,
                    "{name} 补偿必须包含去重后的 8 个修饰键与左键释放"
                );
                if attempts == 1 {
                    Err(AppError::Media("transient boundary".into()))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(outcome, WindowInputOutcome::Injected, "{name}");
        assert_eq!(attempts, 2, "{name} 应确定性重试一次后成功");
        assert!(engine.keys.is_empty(), "{name} 键盘账本必须归零");
        assert!(engine.buttons.is_empty(), "{name} 鼠标账本必须归零");
        assert!(engine.held.is_none(), "{name} held 记录必须归零");
        assert!(!engine.retry, "{name} 成功后不得残留重试态");
    }
}

/// 键盘和鼠标释放必须实际经过初始、二次及 worker 三个检查点，失败后确定性补偿到账本归零。
#[test]
fn send_checkpoints_preserve_releases_coordinates_and_compensation() {
    let rect = Rect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    let pos = NormalizedCoord::from_unit_f32(0.75, 0.25);
    for failure_at in 1..=3 {
        for mouse in [false, true] {
            let checkpoint = match failure_at {
                1 => "initial refresh_geometry",
                2 => "secondary check_keyboard/check_positional",
                _ => "worker verify_kind",
            };
            let system = Arc::new(ScriptedSystem::new(rect, failure_at));
            let desktop = system.desktop;
            let expected_mouse = if mouse && failure_at < 3 {
                match absolute_from_pixel((120, 240), desktop) {
                    Some(v) => v,
                    None => panic!("valid pixel"),
                }
            } else {
                match map_point(rect, pos, desktop) {
                    Some((_, abs)) => abs,
                    None => panic!("valid map_point"),
                }
            };
            let event = if mouse {
                Event::Button {
                    pos,
                    button: MouseButton::Left,
                    state: KeyState::Released,
                }
            } else {
                Event::Key {
                    scancode: 0x1d,
                    hid_usage: None,
                    state: KeyState::Released,
                    modifiers: Mods(0),
                }
            };
            let mut engine = release_ledger();
            let mut guard_calls = 0;
            let mut compensate_calls = 0;
            let outcome = engine.send_with_hooks(
                InputDispatch {
                    target: scripted_target(system.clone(), rect),
                    slot: 2,
                    generation: 3,
                    input_epoch: 41,
                    event,
                },
                |batch, verify| {
                    guard_calls += 1;
                    assert_eq!(batch.len(), if mouse { 2 } else { 1 }, "{checkpoint}");
                    if mouse {
                        assert_eq!(batch[0].r#type, INPUT_MOUSE);
                        // SAFETY: 已断言第一个 INPUT 是鼠标分支。
                        let input = unsafe { batch[0].Anonymous.mi };
                        assert_eq!(
                            (input.dx, input.dy),
                            expected_mouse,
                            "{checkpoint} 鼠标释放坐标来源错误"
                        );
                    }
                    assert_eq!(verify(), Ok(()), "{checkpoint} 必须豁免几何变化");
                    Err(WindowInputOutcome::InputBlocked(
                        InputBlockReason::IntegrityDenied,
                    ))
                },
                |_, batch| {
                    compensate_calls += 1;
                    assert_eq!(batch.len(), 9, "{checkpoint} 补偿批次必须去重且完整");
                    if compensate_calls == 1 {
                        Err(AppError::Media("transient boundary".into()))
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(outcome, WindowInputOutcome::Injected, "{checkpoint}");
            assert_eq!(system.calls(), 3, "{checkpoint} 不得跳过任何后续校验");
            assert_eq!(guard_calls, 1, "{checkpoint}");
            assert_eq!(compensate_calls, 2, "{checkpoint} 应瞬时失败后重试一次");
            assert!(engine.keys.is_empty(), "{checkpoint} 键盘账本必须归零");
            assert!(engine.buttons.is_empty(), "{checkpoint} 鼠标账本必须归零");
            assert!(engine.held.is_none(), "{checkpoint} held 记录必须归零");
            assert!(!engine.retry, "{checkpoint} 成功后不得残留重试态");
            assert!(!engine.worker.is_spawned(), "测试不得启动真实输入线程");
        }
    }
}

/// 几何豁免不覆盖安全失败；持久失败保留账本，后续补偿成功才清零。
#[test]
fn release_geometry_waiver_preserves_security_and_retry_ledger() {
    assert_eq!(
        release_validation(Err(WindowInputOutcome::HardPause(Pause::Locked)), true),
        Err(WindowInputOutcome::HardPause(Pause::Locked))
    );
    let mut engine = release_ledger();
    let outcome = engine.compensate_release_with(WindowInputOutcome::GeometryChanged, |_, _| {
        Err(AppError::PermissionDenied("UIPI".into()))
    });
    assert_eq!(
        outcome,
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
    );
    assert!(engine.retry && engine.held.is_some());
    assert_eq!(engine.keys.len(), 1);
    assert_eq!(engine.buttons.len(), 1);
    let outcome =
        engine.compensate_release_with(WindowInputOutcome::GeometryChanged, |_, batch| {
            assert_eq!(batch.len(), 9);
            Ok(())
        });
    assert_eq!(outcome, WindowInputOutcome::Injected);
    assert!(engine.keys.is_empty() && engine.buttons.is_empty());
    assert!(engine.held.is_none() && !engine.retry);
}

/// 持键降级点与普通映射使用同一虚拟桌面换算，负坐标副屏不会被夹到其他窗口。
#[test]
fn degraded_mouse_point_uses_the_same_absolute_mapping() {
    let desktop = VirtualDesktopBounds {
        left: -1920,
        top: -100,
        width: 3840,
        height: 1080,
    };
    let point = (-1200, 300);
    assert_eq!(
        absolute_from_pixel(point, desktop),
        map_point(
            Rect {
                x: point.0,
                y: point.1,
                width: 800,
                height: 600,
            },
            nndesk_protocol::NormalizedCoord::default(),
            desktop,
        )
        .map(|(_, absolute)| absolute)
    );
}

/// 窗口按住鼠标左键期间发生重绑后，在下一帧/指针移动抵达前执行 `inspect` 绝不得因旧 `mapped_rect` 反复报 `GeometryChanged`。
#[test]
fn inspect_after_rebind_suppresses_stale_mapped_rect_storm() {
    let mut engine = release_ledger();
    let rebind = WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle: 1001,
        input_epoch: 41,
    };
    assert!(engine.rebind_binding(rebind));
    assert!(engine.rebound_pending_pointer);

    let new_rect = Rect {
        x: 100,
        y: 50,
        width: 1280,
        height: 720,
    };
    let target = scripted_target(
        std::sync::Arc::new(ScriptedSystem::new(new_rect, usize::MAX)),
        new_rect,
    );
    // `bounds()` 调用 #1（`geometry_changed`）与 #2（`check_positional`）均匹配 `new_rect`，不得被旧 `800x600` 触发 `GeometryChanged`。
    assert_eq!(engine.inspect(Some(&target)), WindowInputOutcome::Ignored);
}
