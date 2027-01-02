//! 指针锁定与窗口光标围栏状态机及引用计数单元测试（外置）。
//!
//! @author kongweiguang

use super::{LockCounts, PointerLockMode};

#[test]
fn full_mode_cycle_separates_raw_and_clip_releases() {
    let mut counts = LockCounts::default();

    // Off -> ConfineToWindow: 仅增加 clip 计数，不占用 raw。
    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

    // ConfineToWindow -> RelativeRaw: 增加 raw，clip 保持 1。
    assert_eq!(
        counts.transition_mode(
            PointerLockMode::ConfineToWindow,
            PointerLockMode::RelativeRaw
        ),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 1, clip: 1 });

    // RelativeRaw -> ConfineToWindow: 仅释放 raw，必须保留 clip 围栏不断开。
    assert_eq!(
        counts.transition_mode(
            PointerLockMode::RelativeRaw,
            PointerLockMode::ConfineToWindow
        ),
        (true, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

    // ConfineToWindow -> Off: 仅释放 clip，不得重复触发 raw 卸载。
    assert_eq!(
        counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
        (false, true)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
}

#[test]
fn relative_raw_to_off_releases_both_resources() {
    let mut counts = LockCounts::default();
    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::RelativeRaw),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 1, clip: 1 });

    assert_eq!(
        counts.transition_mode(PointerLockMode::RelativeRaw, PointerLockMode::Off),
        (true, true)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
}

#[test]
fn duplicate_transitions_are_idempotent() {
    let mut counts = LockCounts::default();
    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::Off),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 0 });

    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
        (false, false)
    );
    assert_eq!(
        counts.transition_mode(
            PointerLockMode::ConfineToWindow,
            PointerLockMode::ConfineToWindow
        ),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

    assert_eq!(
        counts.transition_mode(
            PointerLockMode::ConfineToWindow,
            PointerLockMode::RelativeRaw
        ),
        (false, false)
    );
    assert_eq!(
        counts.transition_mode(PointerLockMode::RelativeRaw, PointerLockMode::RelativeRaw),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 1, clip: 1 });
}

#[test]
fn multi_window_refcounts_only_release_when_last_holder_exits() {
    let mut counts = LockCounts::default();

    // 窗口 A 开启 ConfineToWindow，窗口 B 开启 RelativeRaw。
    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::ConfineToWindow),
        (false, false)
    );
    assert_eq!(
        counts.transition_mode(PointerLockMode::Off, PointerLockMode::RelativeRaw),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 1, clip: 2 });

    // 窗口 B 降级为 ConfineToWindow：raw 归零可释放，但 clip 仍有 2 个持有者。
    assert_eq!(
        counts.transition_mode(
            PointerLockMode::RelativeRaw,
            PointerLockMode::ConfineToWindow
        ),
        (true, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 2 });

    // 窗口 A 退出：clip 仍为 1，不得释放全局围栏。
    assert_eq!(
        counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
        (false, false)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 1 });

    // 窗口 B 退出：最后一个围栏持有者归零，才释放 ClipCursor。
    assert_eq!(
        counts.transition_mode(PointerLockMode::ConfineToWindow, PointerLockMode::Off),
        (false, true)
    );
    assert_eq!(counts, LockCounts { raw: 0, clip: 0 });
}

#[test]
fn set_mode_reports_actual_applied_state() {
    let handle = super::new_pointer_lock_handle();
    assert!(handle.set_mode(PointerLockMode::Off));
    // 未绑定真实前台 HWND 且无 raw 回调时，开启围栏或相对锁鼠必须诚实返回 false 并保持 Off。
    assert!(!handle.set_mode(PointerLockMode::ConfineToWindow));
    assert_eq!(handle.current_mode(), PointerLockMode::Off);
    assert!(!handle.set_mode(PointerLockMode::RelativeRaw));
    assert_eq!(handle.current_mode(), PointerLockMode::Off);
}
