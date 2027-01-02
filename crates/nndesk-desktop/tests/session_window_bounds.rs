//! 按设备记忆远程会话窗口尺寸、LRU 淘汰、异常 JSON 恢复、工作区夹紧与观测状态机集成测试。
//!
//! @author kongweiguang

use gpui_kit::{Bounds, WindowBounds, point, px, size};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    session_window_bounds::{
        MAX_REMEMBERED_WINDOW_ENTRIES, PersistedScaleMode, PersistedScaleModeUiExt,
        PersistedSessionWindowEntry,
        RememberedWindowSize, SessionWindowBoundsStore, SessionWindowSlot,
        TrackedSessionWindowSize, resolve_session_window_bounds,
    },
    win_window_ops::is_session_window_in_mini_mode,
};
use nndesk_domain::{DeviceId, SessionId};

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui_kit::Pixels> {
    Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    }
}

/// 验证按设备持久化、跨 `DesktopPrefsManager` 实例重载、主/副屏槽位隔离以及 `0.5px` 容差跳过重复落盘。
#[test]
fn prefs_persists_per_device_and_isolates_primary_and_secondary_slots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dev_a = DeviceId::new();
    let dev_b = DeviceId::new();
    let primary = SessionWindowSlot::Primary;
    let sec_1 = SessionWindowSlot::Secondary { display_id: 1 };
    let sec_2 = SessionWindowSlot::Secondary { display_id: 2 };

    let size_a_primary = RememberedWindowSize {
        width_px: 1440.0,
        height_px: 900.0,
        maximized: false,
    };
    let size_a_sec1 = RememberedWindowSize {
        width_px: 1100.0,
        height_px: 720.0,
        maximized: true,
    };
    let size_a_sec2 = RememberedWindowSize {
        width_px: 960.0,
        height_px: 640.0,
        maximized: false,
    };
    let size_b_primary = RememberedWindowSize {
        width_px: 1600.0,
        height_px: 1000.0,
        maximized: false,
    };

    {
        let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
        mgr.save_session_window_size(dev_a, primary, size_a_primary)
            .expect("save dev_a primary");
        mgr.save_session_window_size(dev_a, sec_1, size_a_sec1)
            .expect("save dev_a sec_1");
        mgr.save_session_window_size(dev_a, sec_2, size_a_sec2)
            .expect("save dev_a sec_2");
        mgr.save_session_window_size(dev_b, primary, size_b_primary)
            .expect("save dev_b primary");

        // 0.5px 容差内的抖动不应覆写磁盘值。
        let jittered = RememberedWindowSize {
            width_px: 1440.3,
            height_px: 899.7,
            maximized: false,
        };
        let path = dir.path().join("session_window_bounds.json");
        let before_bytes = std::fs::read(&path).expect("read before jitter");
        mgr.save_session_window_size(dev_a, primary, jittered)
            .expect("jitter save should succeed as no-op");
        let after_bytes = std::fs::read(&path).expect("read after jitter");
        assert_eq!(before_bytes, after_bytes);
    }

    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        reloaded.remembered_session_window_size(dev_a, primary),
        Some(size_a_primary)
    );
    assert_eq!(
        reloaded.remembered_session_window_size(dev_a, sec_1),
        Some(size_a_sec1)
    );
    assert_eq!(
        reloaded.remembered_session_window_size(dev_a, sec_2),
        Some(size_a_sec2)
    );
    assert_eq!(
        reloaded.remembered_session_window_size(dev_b, primary),
        Some(size_b_primary)
    );
    assert_eq!(reloaded.remembered_session_window_size(dev_b, sec_1), None);
}

/// 验证删除设备时会一并清除其主屏与全部副屏记忆且不影响其他设备。
#[test]
fn remove_device_clears_all_slots_without_affecting_other_devices() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dev_a = DeviceId::new();
    let dev_b = DeviceId::new();
    let sample = RememberedWindowSize {
        width_px: 1200.0,
        height_px: 800.0,
        maximized: false,
    };

    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    mgr.save_session_window_size(dev_a, SessionWindowSlot::Primary, sample)
        .unwrap();
    mgr.save_session_window_size(
        dev_a,
        SessionWindowSlot::Secondary { display_id: 1 },
        sample,
    )
    .unwrap();
    mgr.save_session_window_size(dev_b, SessionWindowSlot::Primary, sample)
        .unwrap();

    mgr.remove_session_window_sizes_for_device(dev_a).unwrap();

    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        reloaded.remembered_session_window_size(dev_a, SessionWindowSlot::Primary),
        None
    );
    assert_eq!(
        reloaded
            .remembered_session_window_size(dev_a, SessionWindowSlot::Secondary { display_id: 1 }),
        None
    );
    assert_eq!(
        reloaded.remembered_session_window_size(dev_b, SessionWindowSlot::Primary),
        Some(sample)
    );
}

/// 验证超过 `MAX_REMEMBERED_WINDOW_ENTRIES` 时按 `updated_at_ms` 淘汰最旧条目。
#[test]
fn store_enforces_lru_cap_by_updated_timestamp() {
    let mut store = SessionWindowBoundsStore::default();
    let mut devices = Vec::new();
    for i in 0..(MAX_REMEMBERED_WINDOW_ENTRIES + 5) {
        let id = DeviceId::new();
        devices.push(id);
        let inserted = store.upsert(
            id,
            SessionWindowSlot::Primary,
            RememberedWindowSize {
                width_px: 1000.0 + i as f32,
                height_px: 700.0,
                maximized: false,
            },
            1_000 + i as u64,
        );
        assert!(inserted);
    }
    assert_eq!(store.entries.len(), MAX_REMEMBERED_WINDOW_ENTRIES);
    for old_id in &devices[..5] {
        assert_eq!(store.get(*old_id, SessionWindowSlot::Primary), None);
    }
    for kept_id in &devices[5..] {
        assert!(store.get(*kept_id, SessionWindowSlot::Primary).is_some());
    }
}

/// 验证损坏 JSON、缺 `maximized` 默认值、重复主键以及 `NaN`/`Infinity`/非正值都会被安全清洗或忽略。
#[test]
fn corrupt_json_and_invalid_dimensions_recover_gracefully() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_window_bounds.json");
    std::fs::write(&path, "{not valid json!!!").expect("write corrupt json");
    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        mgr.remembered_session_window_size(DeviceId::new(), SessionWindowSlot::Primary),
        None
    );

    // 缺少 maximized 字段时应默认 false；非正值与 null/非有限值会被过滤。
    let valid_dev = DeviceId::new();
    let zero_dev = DeviceId::new();
    let neg_dev = DeviceId::new();
    let legacy_json = format!(
        r#"{{
            "entries": [
                {{
                    "device_id": "{valid_dev}",
                    "slot": {{ "kind": "primary" }},
                    "size": {{ "width_px": 1300.0, "height_px": 820.0 }},
                    "updated_at_ms": 10
                }},
                {{
                    "device_id": "{valid_dev}",
                    "slot": {{ "kind": "primary" }},
                    "size": {{ "width_px": 1500.0, "height_px": 920.0 }},
                    "updated_at_ms": 20
                }},
                {{
                    "device_id": "{zero_dev}",
                    "slot": {{ "kind": "primary" }},
                    "size": {{ "width_px": 0.0, "height_px": 600.0 }},
                    "updated_at_ms": 30
                }},
                {{
                    "device_id": "{neg_dev}",
                    "slot": {{ "kind": "secondary", "display_id": 2 }},
                    "size": {{ "width_px": 800.0, "height_px": -100.0 }},
                    "updated_at_ms": 40
                }}
            ]
        }}"#
    );
    std::fs::write(&path, legacy_json).expect("write legacy json");
    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        reloaded.remembered_session_window_size(valid_dev, SessionWindowSlot::Primary),
        Some(RememberedWindowSize {
            width_px: 1500.0,
            height_px: 920.0,
            maximized: false,
        })
    );
    assert_eq!(
        reloaded.remembered_session_window_size(zero_dev, SessionWindowSlot::Primary),
        None
    );
    assert_eq!(
        reloaded.remembered_session_window_size(
            neg_dev,
            SessionWindowSlot::Secondary { display_id: 2 }
        ),
        None
    );

    // 内存层直接校验 NaN / Infinity 拒绝写入与 sanitize 清洗。
    let mut store = SessionWindowBoundsStore::default();
    let bad_dev = DeviceId::new();
    for bad in [
        RememberedWindowSize {
            width_px: f32::NAN,
            height_px: 700.0,
            maximized: false,
        },
        RememberedWindowSize {
            width_px: f32::INFINITY,
            height_px: 700.0,
            maximized: false,
        },
        RememberedWindowSize {
            width_px: 900.0,
            height_px: f32::NEG_INFINITY,
            maximized: false,
        },
        RememberedWindowSize {
            width_px: 0.0,
            height_px: 700.0,
            maximized: false,
        },
        RememberedWindowSize {
            width_px: 900.0,
            height_px: -5.0,
            maximized: false,
        },
    ] {
        assert!(!bad.is_valid());
        assert!(!store.upsert(bad_dev, SessionWindowSlot::Primary, bad, 100));
    }
    store.entries.push(PersistedSessionWindowEntry {
        device_id: bad_dev,
        slot: SessionWindowSlot::Primary,
        size: Some(RememberedWindowSize {
            width_px: f32::NAN,
            height_px: 700.0,
            maximized: true,
        }),
        scale_mode: None,
        updated_at_ms: 999,
    });
    assert_eq!(store.get(bad_dev, SessionWindowSlot::Primary), None);
    store.sanitize();
    assert!(store.entries.is_empty());
}

/// 验证几何求解器在常规、超大、过小、小屏、无工作区、损坏尺寸与最大化场景下的夹紧与居中规则。
#[test]
fn resolve_session_window_bounds_clamps_centers_and_restores_maximized() {
    let min_size = size(px(520.0), px(340.0));
    let default_size = size(px(1280.0), px(760.0));
    let work_area = Some(rect(100.0, 40.0, 1600.0, 900.0));

    // 常规尺寸：在带非零原点的 work_area 内精确居中。
    let normal = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 1000.0,
            height_px: 600.0,
            maximized: false,
        }),
        work_area,
        min_size,
        default_size,
    );
    assert_eq!(
        normal,
        WindowBounds::Windowed(rect(400.0, 190.0, 1000.0, 600.0))
    );

    // 超大尺寸：夹紧至 work_area 尺寸并与原点对齐。
    let oversized = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 3840.0,
            height_px: 2160.0,
            maximized: false,
        }),
        work_area,
        min_size,
        default_size,
    );
    assert_eq!(
        oversized,
        WindowBounds::Windowed(rect(100.0, 40.0, 1600.0, 900.0))
    );

    // 过小尺寸：抬升至 min_size 后居中。
    let undersized = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 200.0,
            height_px: 120.0,
            maximized: false,
        }),
        work_area,
        min_size,
        default_size,
    );
    assert_eq!(
        undersized,
        WindowBounds::Windowed(rect(640.0, 320.0, 520.0, 340.0))
    );

    // 显示器工作区小于 min_size：下限退让至工作区尺寸，避免窗口溢出屏幕。
    let tiny_display = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 1280.0,
            height_px: 760.0,
            maximized: false,
        }),
        Some(rect(0.0, 0.0, 400.0, 300.0)),
        min_size,
        default_size,
    );
    assert_eq!(
        tiny_display,
        WindowBounds::Windowed(rect(0.0, 0.0, 400.0, 300.0))
    );

    // 最大化状态：保留夹紧后的还原矩形并返回 Maximized 变体。
    let maximized = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 1200.0,
            height_px: 700.0,
            maximized: true,
        }),
        work_area,
        min_size,
        default_size,
    );
    assert_eq!(
        maximized,
        WindowBounds::Maximized(rect(300.0, 140.0, 1200.0, 700.0))
    );

    // 无效记忆尺寸（即使 maximized=true）：整条丢弃，回退默认尺寸与 Windowed。
    let invalid = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: f32::NAN,
            height_px: 700.0,
            maximized: true,
        }),
        work_area,
        min_size,
        default_size,
    );
    assert_eq!(
        invalid,
        WindowBounds::Windowed(rect(260.0, 110.0, 1280.0, 760.0))
    );

    // work_area = None：返回原点 (0, 0) 与夹紧后的尺寸，交由调用方居中。
    let no_area = resolve_session_window_bounds(
        Some(RememberedWindowSize {
            width_px: 1400.0,
            height_px: 850.0,
            maximized: true,
        }),
        None,
        min_size,
        default_size,
    );
    assert_eq!(
        no_area,
        WindowBounds::Maximized(rect(0.0, 0.0, 1400.0, 850.0))
    );
}

/// 验证观测状态机忽略迷你窗与最小化极小矩形，全屏不污染 `maximized` 与常规尺寸，且往返恢复返回 `None`。
#[test]
fn tracked_session_window_size_filters_transient_states() {
    let default_size = size(px(1280.0), px(760.0));
    let min_size = size(px(520.0), px(340.0));
    let initial = RememberedWindowSize {
        width_px: 1400.0,
        height_px: 900.0,
        maximized: false,
    };

    let mut tracker = TrackedSessionWindowSize::new(Some(initial), default_size);
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 相同尺寸（容差内）不产生脏快照。
    tracker.record_observation(
        WindowBounds::Windowed(rect(0.0, 0.0, 1400.2, 899.8)),
        false,
        min_size,
    );
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 迷你窗观测必须完全忽略。
    tracker.record_observation(
        WindowBounds::Windowed(rect(0.0, 0.0, 520.0, 340.0)),
        true,
        min_size,
    );
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 最小化/极小尺寸矩形必须忽略。
    tracker.record_observation(
        WindowBounds::Windowed(rect(-32000.0, -32000.0, 160.0, 28.0)),
        false,
        min_size,
    );
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 全屏不得置位 maximized，也不得覆盖已记录的常规尺寸。
    tracker.record_observation(
        WindowBounds::Fullscreen(rect(0.0, 0.0, 1920.0, 1080.0)),
        false,
        min_size,
    );
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 最大化记录 maximized=true 与有效还原矩形。
    tracker.record_observation(
        WindowBounds::Maximized(rect(0.0, 0.0, 1400.0, 900.0)),
        false,
        min_size,
    );
    assert_eq!(
        tracker.snapshot_if_changed(),
        Some(RememberedWindowSize {
            width_px: 1400.0,
            height_px: 900.0,
            maximized: true,
        })
    );

    // 从最大化退回初始常规尺寸后，应重新判定为未变化。
    tracker.record_observation(
        WindowBounds::Windowed(rect(0.0, 0.0, 1400.0, 900.0)),
        false,
        min_size,
    );
    assert_eq!(tracker.snapshot_if_changed(), None);

    // 实际缩放后产出新快照。
    tracker.record_observation(
        WindowBounds::Windowed(rect(0.0, 0.0, 1520.0, 940.0)),
        false,
        min_size,
    );
    assert_eq!(
        tracker.snapshot_if_changed(),
        Some(RememberedWindowSize {
            width_px: 1520.0,
            height_px: 940.0,
            maximized: false,
        })
    );

    // 全屏态在用户已缩放后也不得覆盖最新常规尺寸。
    tracker.record_observation(
        WindowBounds::Fullscreen(rect(0.0, 0.0, 2560.0, 1440.0)),
        false,
        min_size,
    );
    assert_eq!(
        tracker.snapshot_if_changed(),
        Some(RememberedWindowSize {
            width_px: 1520.0,
            height_px: 940.0,
            maximized: false,
        })
    );

    // 未进入迷你窗的会话默认返回 false。
    assert!(!is_session_window_in_mini_mode(SessionId::new(), None));

    // 首次打开某设备且未调整默认尺寸/状态时，不应产生无效的脏写盘快照。
    let mut fresh = TrackedSessionWindowSize::new(None, default_size);
    assert_eq!(fresh.snapshot_if_changed(), None);
    fresh.record_observation(
        WindowBounds::Windowed(rect(10.0, 20.0, 1280.3, 759.7)),
        false,
        min_size,
    );
    assert_eq!(fresh.snapshot_if_changed(), None);
    fresh.record_observation(
        WindowBounds::Windowed(rect(10.0, 20.0, 1440.0, 860.0)),
        false,
        min_size,
    );
    assert_eq!(
        fresh.snapshot_if_changed(),
        Some(RememberedWindowSize {
            width_px: 1440.0,
            height_px: 860.0,
            maximized: false,
        })
    );
}

/// 验证窗口尺寸与画布缩放模式的三级回退（设备精确记忆 → 全局最近记忆 → None）及快速协助场景持久化。
#[test]
fn resolve_window_size_and_scale_mode_fallback_across_devices_and_quick_assist() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dev_a = DeviceId::new();
    let dev_b = DeviceId::new();
    let new_dev = DeviceId::new();
    let primary = SessionWindowSlot::Primary;
    let sec_1 = SessionWindowSlot::Secondary { display_id: 1 };

    let size_a = RememberedWindowSize {
        width_px: 1440.0,
        height_px: 900.0,
        maximized: false,
    };
    let size_quick = RememberedWindowSize {
        width_px: 1500.0,
        height_px: 920.0,
        maximized: true,
    };

    {
        let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
        mgr.save_session_window_size_for(Some(dev_a), primary, size_a)
            .expect("save dev_a size");
        mgr.save_session_scale_mode(Some(dev_a), primary, PersistedScaleMode::NativeOneToOne)
            .expect("save dev_a scale");

        // 新设备与快速协助应回退到全局最近值。
        assert_eq!(
            mgr.resolve_session_window_size(Some(new_dev), primary),
            Some(size_a)
        );
        assert_eq!(mgr.resolve_session_window_size(None, primary), Some(size_a));
        assert_eq!(
            mgr.resolve_session_scale_mode(Some(new_dev), sec_1),
            Some(PersistedScaleMode::NativeOneToOne)
        );
        assert_eq!(
            mgr.resolve_session_scale_mode(None, primary),
            Some(PersistedScaleMode::NativeOneToOne)
        );

        // 快速协助写入仅更新全局兜底，不污染 dev_a 精确记录。
        mgr.save_session_window_size_for(None, primary, size_quick)
            .expect("save quick assist size");
        mgr.save_session_scale_mode(None, primary, PersistedScaleMode::Fit)
            .expect("save quick assist scale");
        assert_eq!(
            mgr.resolve_session_window_size(Some(dev_a), primary),
            Some(size_a)
        );
        assert_eq!(
            mgr.resolve_session_scale_mode(Some(dev_a), primary),
            Some(PersistedScaleMode::NativeOneToOne)
        );
        assert_eq!(
            mgr.resolve_session_window_size(Some(dev_b), primary),
            Some(size_quick)
        );
        assert_eq!(
            mgr.resolve_session_scale_mode(Some(dev_b), primary),
            Some(PersistedScaleMode::Fit)
        );
    }

    // 重载后应完整保留精确记录与全局兜底，且枚举与 UI 类型双向转换无损。
    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        reloaded.resolve_session_window_size(Some(dev_a), primary),
        Some(size_a)
    );
    assert_eq!(
        reloaded.resolve_session_window_size(None, primary),
        Some(size_quick)
    );
    assert_eq!(
        reloaded.resolve_session_scale_mode(Some(dev_a), primary),
        Some(PersistedScaleMode::NativeOneToOne)
    );
    assert_eq!(
        reloaded.resolve_session_scale_mode(None, primary),
        Some(PersistedScaleMode::Fit)
    );
    assert_eq!(
        PersistedScaleMode::from_ui(nndesk_ui::ScaleMode::NativeOneToOne).to_ui(),
        nndesk_ui::ScaleMode::NativeOneToOne
    );
    assert_eq!(
        PersistedScaleMode::from_ui(nndesk_ui::ScaleMode::Fit).to_ui(),
        nndesk_ui::ScaleMode::Fit
    );
}

/// 验证切换缩放模式立即落盘时不会覆盖或丢弃已有窗口尺寸记忆，且重复写入同一模式为无副作用操作。
#[test]
fn immediate_scale_mode_save_does_not_clobber_window_bounds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dev = DeviceId::new();
    let slot = SessionWindowSlot::Primary;
    let saved_size = RememberedWindowSize {
        width_px: 1360.0,
        height_px: 840.0,
        maximized: false,
    };

    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    mgr.save_session_window_size_for(Some(dev), slot, saved_size)
        .expect("save bounds");
    mgr.save_session_scale_mode(Some(dev), slot, PersistedScaleMode::NativeOneToOne)
        .expect("save scale mode");

    let path = dir.path().join("session_window_bounds.json");
    let before = std::fs::read(&path).expect("read before noop");
    mgr.save_session_scale_mode(Some(dev), slot, PersistedScaleMode::NativeOneToOne)
        .expect("noop scale save");
    let after = std::fs::read(&path).expect("read after noop");
    assert_eq!(before, after);

    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        reloaded.remembered_session_window_size(dev, slot),
        Some(saved_size)
    );
    assert_eq!(
        reloaded.resolve_session_scale_mode(Some(dev), slot),
        Some(PersistedScaleMode::NativeOneToOne)
    );
}

/// 验证 `remove_device` 同步清理窗口尺寸与缩放模式记录，并验证旧版缺字段 JSON 与 `sanitize` 兼容清洗。
#[test]
fn remove_device_clears_scale_entries_and_legacy_json_defaults_safely() {
    let mut store = SessionWindowBoundsStore::default();
    let dev_a = DeviceId::new();
    let dev_b = DeviceId::new();
    let primary = SessionWindowSlot::Primary;
    let sec_1 = SessionWindowSlot::Secondary { display_id: 1 };

    let size_valid = RememberedWindowSize {
        width_px: 1280.0,
        height_px: 800.0,
        maximized: false,
    };
    assert!(store.upsert_window_size(Some(dev_a), primary, size_valid, 10));
    assert!(store.upsert_scale_mode(Some(dev_a), primary, PersistedScaleMode::NativeOneToOne, 11));
    assert!(store.upsert_scale_mode(Some(dev_a), sec_1, PersistedScaleMode::Fit, 12));
    assert!(store.upsert_scale_mode(Some(dev_b), primary, PersistedScaleMode::NativeOneToOne, 13));

    // dev_a 仅有缩放记录的槽位也应随设备移除，dev_b 完整保留。
    assert!(store.remove_device(dev_a));
    assert_eq!(store.entries.len(), 1);
    assert_eq!(store.entries[0].device_id, dev_b);

    // sanitize 需清理无效 last_window_size 并去重/裁剪合并 entries。
    store.last_window_size = Some(RememberedWindowSize {
        width_px: f32::NAN,
        height_px: 800.0,
        maximized: false,
    });
    store.entries.push(PersistedSessionWindowEntry {
        device_id: dev_b,
        slot: primary,
        size: None,
        scale_mode: Some(PersistedScaleMode::Fit),
        updated_at_ms: 99,
    });
    store.sanitize();
    assert_eq!(store.last_window_size, None);
    assert_eq!(store.entries.len(), 1);
    assert_eq!(store.entries[0].scale_mode, Some(PersistedScaleMode::Fit));

    // 旧版仅含 entries 的 session_window_bounds.json 与缺新字段的 ui_preferences.json 必须安全反序列化。
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_bounds = format!(
        r#"{{
            "entries": [
                {{
                    "device_id": "{dev_b}",
                    "slot": {{ "kind": "primary" }},
                    "size": {{ "width_px": 1400.0, "height_px": 880.0 }},
                    "updated_at_ms": 50
                }}
            ]
        }}"#
    );
    std::fs::write(dir.path().join("session_window_bounds.json"), legacy_bounds)
        .expect("write legacy bounds");
    std::fs::write(
        dir.path().join("ui_preferences.json"),
        r#"{ "prevent_sleep": true }"#,
    )
    .expect("write legacy ui prefs");

    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert_eq!(
        mgr.resolve_session_window_size(Some(dev_b), primary),
        Some(RememberedWindowSize {
            width_px: 1400.0,
            height_px: 880.0,
            maximized: false,
        })
    );
    assert_eq!(mgr.resolve_session_scale_mode(Some(dev_b), primary), None);
    let prefs = mgr.ui_preferences();
    assert!(prefs.prevent_sleep);
    assert!(!prefs.show_telemetry_hud);
    assert!(!prefs.auto_lock_input_in_fullscreen);
}

/// 验证 `show_telemetry_hud` 与 `auto_lock_input_in_fullscreen` 偏好默认值与跨实例原子持久化。
#[test]
fn ui_preferences_persist_telemetry_hud_and_auto_lock_fullscreen() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
        let defaults = mgr.ui_preferences();
        assert!(!defaults.show_telemetry_hud);
        assert!(!defaults.auto_lock_input_in_fullscreen);
        mgr.update_ui_preferences(|prefs| {
            prefs.show_telemetry_hud = true;
            prefs.auto_lock_input_in_fullscreen = true;
        })
        .expect("update ui prefs");
    }
    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    let prefs = reloaded.ui_preferences();
    assert!(prefs.show_telemetry_hud);
    assert!(prefs.auto_lock_input_in_fullscreen);
}
