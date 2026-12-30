//! 独立测试进程隔离 AppKit 私有剪贴板与进程级防回环序列号环。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

mod ole_async_support;

use std::{
    sync::{Arc, Barrier},
    thread,
};

use nndesk_infrastructure::MacPasteboardPromiseManager;
use ole_async_support::{CountingMemorySource, sample_promise_tree_entries};
use tempfile::tempdir;

/// 只挂载合成文件，绝不访问系统通用剪贴板。
fn offer(manager: &MacPasteboardPromiseManager, id: u64) -> Option<u64> {
    manager
        .offer_virtual_tree(
            id,
            vec!["bundle".to_owned(), "readme.txt".to_owned()],
            sample_promise_tree_entries(2, 3),
            CountingMemorySource::new(vec![vec![1, 2], vec![3, 4, 5]]),
        )
        .expect("private pasteboard offer")
}

/// 无主事件循环时两个后台会话可以同时发出文件供给，桥接层须串行访问 AppKit。
#[test]
fn concurrent_headless_mac_offers_share_only_a_private_pasteboard() {
    assert!(MacPasteboardPromiseManager::use_private_pasteboard_for_tests());
    let dir = tempdir().unwrap();
    let managers = ["a", "b"].map(|name| MacPasteboardPromiseManager::new(dir.path().join(name)));
    let start = Barrier::new(managers.len());
    thread::scope(|scope| {
        for manager in &managers {
            scope.spawn(|| {
                start.wait();
                for id in 1..=8 {
                    assert!(offer(manager, id).is_some());
                    manager.withdraw();
                }
            });
        }
    });
}

/// 主控端的多个会话复用一个管理器，撤回后不能还有悬空的原生提供者占用缓存。
#[test]
fn shared_manager_releases_every_replaced_provider() {
    assert!(MacPasteboardPromiseManager::use_private_pasteboard_for_tests());
    let dir = tempdir().unwrap();
    let manager = MacPasteboardPromiseManager::new(dir.path().join("shared"));
    let start = Barrier::new(2);
    thread::scope(|scope| {
        for offset in [0, 100] {
            let manager = &manager;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for id in 1..=8 {
                    let _ = offer(manager, offset + id);
                }
            });
        }
    });
    assert!(manager.stage_cache().own_change_count() > 0);
    manager.withdraw();
    assert_eq!(Arc::strong_count(manager.stage_cache()), 1);
}

/// 两个会话可使用相同的供给编号。旧会话的晚到清理不得清除新所有者的缓存和句柄。
#[test]
fn stale_owner_cannot_withdraw_a_new_offer_with_the_same_id() {
    assert!(MacPasteboardPromiseManager::use_private_pasteboard_for_tests());
    let dir = tempdir().unwrap();
    let manager = MacPasteboardPromiseManager::new(dir.path().join("owners"));
    let install = |owner| {
        manager
            .offer_for_owner(
                owner,
                7,
                vec!["bundle".to_owned(), "readme.txt".to_owned()],
                sample_promise_tree_entries(2, 3),
                CountingMemorySource::new(vec![vec![1, 2], vec![3, 4, 5]]),
            )
            .unwrap()
            .unwrap()
    };
    let previous = install(1);
    let current = install(2);
    assert_ne!(previous, current);
    manager.shutdown_for_owner(1);
    assert_eq!(manager.stage_cache().own_change_count(), current as i64);
    assert_eq!(manager.stage_cache().fulfill_offer(7).unwrap().len(), 2);
    manager.shutdown_for_owner(2);
    assert_eq!(manager.stage_cache().own_change_count(), -1);
    assert!(!dir.path().join("owners").exists());
    assert_eq!(Arc::strong_count(manager.stage_cache()), 1);
}
