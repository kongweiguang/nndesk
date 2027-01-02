//! Windows 剪贴板隐私标记独立成功值缓存与失败保守阻断跨平台回归测试。
//!
//! 设计目的：通过注入 `register` 与 `is_available` 闭包验证 `resolve_privacy_marked_with`
//! 在首次注册失败、部分失败、越界 ID 与恢复补注册等场景下绝不固化负缓存且未知态保守阻断。
//!
//! @author kongweiguang

use std::sync::OnceLock;

use nndesk_infrastructure::platform::clipboard_privacy::{
    WIN_CLIPBOARD_VIEWER_IGNORE_FORMAT, WIN_EXCLUDE_FROM_MONITOR_FORMAT, clipboard_changed_since,
    resolve_privacy_marked_with,
};

const MARKER_NAMES: [&str; 2] = [
    WIN_EXCLUDE_FROM_MONITOR_FORMAT,
    WIN_CLIPBOARD_VIEWER_IGNORE_FORMAT,
];
const EXCLUDE_ID: u32 = 0xC101;
const IGNORE_ID: u32 = 0xC102;

/// 保证首次两枚标记均注册失败时保守阻断且不写入缓存，下一拍均注册成功且未命中时恢复放行。
#[test]
fn both_registration_failures_block_without_caching_then_recover() {
    let exclude_slot = OnceLock::new();
    let ignore_slot = OnceLock::new();
    let mut first_reg_calls = Vec::new();
    let mut first_avail_calls = 0usize;

    let first = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            first_reg_calls.push(name.to_owned());
            0
        },
        |_| {
            first_avail_calls += 1;
            false
        },
    );
    assert!(first, "两项均注册失败时必须保守返回 true 以防密码外泄");
    assert_eq!(first_reg_calls, MARKER_NAMES);
    assert_eq!(first_avail_calls, 0);
    assert_eq!(exclude_slot.get(), None);
    assert_eq!(ignore_slot.get(), None);

    let mut second_reg_calls = Vec::new();
    let second = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            second_reg_calls.push(name.to_owned());
            if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                EXCLUDE_ID
            } else {
                IGNORE_ID
            }
        },
        |_| false,
    );
    assert!(!second, "两项补注册成功且均未命中时必须恢复返回 false");
    assert_eq!(second_reg_calls, MARKER_NAMES);
    assert_eq!(exclude_slot.get(), Some(&EXCLUDE_ID));
    assert_eq!(ignore_slot.get(), Some(&IGNORE_ID));
}

/// 保证第 1 项注册成功未命中而第 2 项失败时仅缓存第 1 项，下一拍仅补注册第 2 项并恢复放行。
#[test]
fn partial_registration_failure_caches_only_successful_marker_and_retries_missing_one() {
    let exclude_slot = OnceLock::new();
    let ignore_slot = OnceLock::new();

    let first = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                EXCLUDE_ID
            } else {
                0
            }
        },
        |_| false,
    );
    assert!(
        first,
        "存在未就绪隐私标记时即使已注册项未命中也必须保守阻断"
    );
    assert_eq!(exclude_slot.get(), Some(&EXCLUDE_ID));
    assert_eq!(ignore_slot.get(), None);

    let mut second_reg_calls = Vec::new();
    let second = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            second_reg_calls.push(name.to_owned());
            IGNORE_ID
        },
        |_| false,
    );
    assert!(!second);
    assert_eq!(
        second_reg_calls,
        vec![WIN_CLIPBOARD_VIEWER_IGNORE_FORMAT],
        "已成功缓存的第 1 项不得重复注册，仅补注册缺失的第 2 项"
    );
    assert_eq!(ignore_slot.get(), Some(&IGNORE_ID));
}

/// 保证第 1 项命中且第 2 项失败时仍返回 `true`，且下一拍第 1 项不再重复注册而第 2 项成功补注册。
#[test]
fn partial_failure_with_first_marker_hit_returns_true_and_retries_second_next_tick() {
    let exclude_slot = OnceLock::new();
    let ignore_slot = OnceLock::new();

    let first = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                EXCLUDE_ID
            } else {
                0
            }
        },
        |id| id == EXCLUDE_ID,
    );
    assert!(first);
    assert_eq!(exclude_slot.get(), Some(&EXCLUDE_ID));
    assert_eq!(ignore_slot.get(), None);

    let mut second_reg_calls = Vec::new();
    let second = resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            second_reg_calls.push(name.to_owned());
            IGNORE_ID
        },
        |_| false,
    );
    assert!(!second);
    assert_eq!(second_reg_calls, vec![WIN_CLIPBOARD_VIEWER_IGNORE_FORMAT]);
    assert_eq!(ignore_slot.get(), Some(&IGNORE_ID));
}

/// 验证两枚标记均缓存后任一命中均阻断、均消失后立即放行，且全程零额外注册调用。
#[test]
fn cached_markers_block_when_either_is_present_and_allow_when_both_absent() {
    let exclude_slot = OnceLock::new();
    let ignore_slot = OnceLock::new();
    let _ = exclude_slot.set(EXCLUDE_ID);
    let _ = ignore_slot.set(IGNORE_ID);

    for (exclude_hit, ignore_hit, expected) in [
        (true, false, true),
        (false, true, true),
        (true, true, true),
        (false, false, false),
    ] {
        let mut reg_calls = 0usize;
        let marked = resolve_privacy_marked_with(
            [&exclude_slot, &ignore_slot],
            MARKER_NAMES,
            |_| {
                reg_calls += 1;
                0
            },
            |id| (id == EXCLUDE_ID && exclude_hit) || (id == IGNORE_ID && ignore_hit),
        );
        assert_eq!(marked, expected);
        assert_eq!(reg_calls, 0, "两枚格式均已缓存后不得再调用注册接口");
    }
}

/// 结合 `clipboard_changed_since` 验证剪贴板序列变更时隐私标记探测从失败阻断恢复为正常放行与再次命中阻断。
#[test]
fn sequence_changes_pair_with_privacy_cache_recovery_and_detection() {
    let exclude_slot = OnceLock::new();
    let ignore_slot = OnceLock::new();
    let mut last_seen = Some(10);

    // 序列 11：检测到变化，第 2 枚注册失败 -> 保守阻断。
    assert_eq!(clipboard_changed_since(Some(11), last_seen), Some(true));
    assert!(resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |name| {
            if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                EXCLUDE_ID
            } else {
                0
            }
        },
        |_| false,
    ));
    last_seen = Some(11);
    assert_eq!(clipboard_changed_since(Some(11), last_seen), Some(false));

    // 序列 12：再次变化，补注册第 2 枚成功且未命中 -> 恢复放行。
    assert_eq!(clipboard_changed_since(Some(12), last_seen), Some(true));
    assert!(!resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |_| IGNORE_ID,
        |_| false,
    ));
    last_seen = Some(12);

    // 序列 13：再次变化且命中第 2 枚隐私标记 -> 精准阻断。
    assert_eq!(clipboard_changed_since(Some(13), last_seen), Some(true));
    assert!(resolve_privacy_marked_with(
        [&exclude_slot, &ignore_slot],
        MARKER_NAMES,
        |_| panic!("已完成缓存后不得再次触发注册"),
        |id| id == IGNORE_ID,
    ));
}

/// 拒绝 `0`、`u16::MAX + 1`、`u32::MAX` 等非法格式 ID 写入缓存并保守阻断，随后合法边界 ID 可正常缓存并恢复。
#[test]
fn out_of_range_format_ids_are_never_cached_and_block_conservatively() {
    for invalid_id in [0u32, u32::from(u16::MAX) + 1, u32::MAX] {
        let exclude_slot = OnceLock::new();
        let ignore_slot = OnceLock::new();
        let mut avail_calls = 0usize;
        let blocked = resolve_privacy_marked_with(
            [&exclude_slot, &ignore_slot],
            MARKER_NAMES,
            |_| invalid_id,
            |_| {
                avail_calls += 1;
                false
            },
        );
        assert!(blocked, "非法格式 ID {invalid_id} 必须保守阻断");
        assert_eq!(
            avail_calls, 0,
            "非法格式 ID {invalid_id} 不得传给可用性查询"
        );
        assert_eq!(exclude_slot.get(), None);
        assert_eq!(ignore_slot.get(), None);

        // 随后返回合法边界值（`0xC000` 与 `u16::MAX`）必须可写入缓存并恢复放行。
        let recovered = resolve_privacy_marked_with(
            [&exclude_slot, &ignore_slot],
            MARKER_NAMES,
            |name| {
                if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                    0xC000
                } else {
                    u32::from(u16::MAX)
                }
            },
            |_| false,
        );
        assert!(!recovered);
        assert_eq!(exclude_slot.get(), Some(&0xC000));
        assert_eq!(ignore_slot.get(), Some(&u32::from(u16::MAX)));
    }
}

/// 验证多线程同时首次注册竞争时最终缓存值唯一且所有线程的查询均与胜出缓存槽一致。
#[test]
fn concurrent_first_registration_converges_on_single_cached_id() {
    use std::{
        sync::{
            Arc, Barrier,
            atomic::{AtomicU32, Ordering},
        },
        thread,
    };

    let exclude_slot = Arc::new(OnceLock::new());
    let ignore_slot = Arc::new(OnceLock::new());
    let next_exclude = Arc::new(AtomicU32::new(0xC200));
    let next_ignore = Arc::new(AtomicU32::new(0xC300));
    let barrier = Arc::new(Barrier::new(8));

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let ex = Arc::clone(&exclude_slot);
            let ig = Arc::clone(&ignore_slot);
            let ne = Arc::clone(&next_exclude);
            let ni = Arc::clone(&next_ignore);
            let b = Arc::clone(&barrier);
            thread::spawn(move || {
                b.wait();
                let mut queried = Vec::new();
                let marked = resolve_privacy_marked_with(
                    [ex.as_ref(), ig.as_ref()],
                    MARKER_NAMES,
                    |name| {
                        if name == WIN_EXCLUDE_FROM_MONITOR_FORMAT {
                            ne.fetch_add(1, Ordering::Relaxed)
                        } else {
                            ni.fetch_add(1, Ordering::Relaxed)
                        }
                    },
                    |id| {
                        queried.push(id);
                        false
                    },
                );
                assert!(!marked);
                queried
            })
        })
        .collect();

    let results: Vec<Vec<u32>> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    let winner = [
        *exclude_slot.get().expect("ex"),
        *ignore_slot.get().expect("ig"),
    ];
    for queried in results {
        assert_eq!(queried, winner, "所有并发线程必须查询最终胜出的缓存槽 ID");
    }
}
