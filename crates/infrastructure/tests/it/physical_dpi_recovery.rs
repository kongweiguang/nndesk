//! Windows 物理屏系统 DPI 缩放 Write-Ahead 持久化与硬崩溃重启自愈恢复测试。
//!
//! 全部基于 `tempfile::tempdir()` 与纯逻辑回调，绝不修改宿主机真实显示器缩放。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

use nndesk_infrastructure::{
    DataDirLayout, InfraError, PHYSICAL_DPI_STATE_FILENAME, PHYSICAL_DPI_STATE_SCHEMA_VERSION,
    PersistedPhysicalDpiState, PhysicalDpiRecoveryStore, physical_display_dpi_state_path,
    virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证物理屏 DPI 状态文件与 `virtual_display_state.json` 位于同一配置根目录。
#[test]
fn physical_dpi_state_file_is_sibling_of_virtual_display_state() -> TestResult {
    let dir = tempfile::tempdir()?;
    let layout = DataDirLayout::from_root(dir.path())?;
    let vdd_path = virtual_display_state_path(dir.path());
    let dpi_path = physical_display_dpi_state_path(dir.path());

    assert_eq!(vdd_path.parent(), dpi_path.parent());
    assert_eq!(layout.physical_display_dpi_state_path(), dpi_path);
    assert_eq!(
        dpi_path.file_name().and_then(|n| n.to_str()),
        Some(PHYSICAL_DPI_STATE_FILENAME)
    );
    Ok(())
}

/// 验证 Write-Ahead 语义：调用 `apply` 修改系统 DPI 之前，原始缩放值已原子落盘；
/// 多次连续修改保持首次原始值不变，且更新磁盘记录的实际生效值；
/// 模拟硬崩溃后新建 `PhysicalDpiRecoveryStore` 实例即可自动还原至原始 DPI 并删除状态文件。
#[test]
fn physical_dpi_write_ahead_persists_before_apply_and_recovers_after_crash() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = PhysicalDpiRecoveryStore::in_config_root(dir.path());

    // 1. 首次从 100% 切至 150%：断言在 apply 闭包执行瞬间，状态文件已落盘且包含 original=100%。
    let seen_on_disk_before_apply = AtomicBool::new(false);
    let effective = store.apply_dpi_scale_with_recovery(r"\\.\DISPLAY1", 100, 150, || {
        let on_disk = store.load()?;
        let entry = on_disk
            .get(r"\\.\DISPLAY1")
            .ok_or_else(|| InfraError::SystemControl {
                action: "test",
                reason: "Write-Ahead 未在 apply 前落盘".to_owned(),
            })?;
        assert_eq!(entry.original_scale_percent, 100);
        assert_eq!(entry.applied_scale_percent, 150);
        seen_on_disk_before_apply.store(true, Ordering::SeqCst);
        // 模拟硬件上限裁剪为 125%
        Ok(125)
    })?;
    assert!(seen_on_disk_before_apply.load(Ordering::SeqCst));
    assert_eq!(effective, 125);

    // 修改后磁盘应已更新为实际生效值 125%，同时保持 original=100%。
    let after_first = store.load()?;
    let entry = after_first
        .get(r"\\.\display1")
        .ok_or("应支持大小写不敏感查询")?;
    assert_eq!(entry.original_scale_percent, 100);
    assert_eq!(entry.applied_scale_percent, 125);

    // 2. 二次修改至 200%（设备名大小写不同）：严禁覆盖首次原始值 100%。
    store.apply_dpi_scale_with_recovery(r"\\.\display1", 125, 200, || Ok(200))?;
    let after_second = store.load()?;
    assert_eq!(after_second.entries.len(), 1);
    let entry2 = after_second.get(r"\\.\DISPLAY1").ok_or("缺少条目")?;
    assert_eq!(entry2.original_scale_percent, 100);
    assert_eq!(entry2.applied_scale_percent, 200);

    // 3. 模拟被控端硬崩溃重启：重新构造全新 store（零内存态）执行冷启动自愈还原。
    let rebooted_store = PhysicalDpiRecoveryStore::in_config_root(dir.path());
    let restored_calls: RefCell<Vec<(String, u16)>> = RefCell::new(Vec::new());
    let report = rebooted_store.restore_persisted_with(
        |_dev| true,
        |dev, pct| {
            restored_calls.borrow_mut().push((dev.to_owned(), pct));
            Ok(())
        },
    )?;

    assert!(report.is_clean());
    assert_eq!(report.restored_devices, vec![r"\\.\DISPLAY1".to_owned()]);
    assert_eq!(
        restored_calls.into_inner(),
        vec![(r"\\.\DISPLAY1".to_owned(), 100)]
    );
    // 全部还原完毕后状态文件必须自动清理。
    assert!(!rebooted_store.path().exists());
    Ok(())
}

/// 验证 Write-Ahead 写盘失败时必须直接拒绝执行 `apply`（绝不在无恢复保障时篡改物理屏 DPI）；
/// 以及 `apply` 失败时首次预写条目自动回滚清理。
#[test]
fn physical_dpi_refuses_apply_when_write_ahead_fails_and_rolls_back_on_apply_error() -> TestResult {
    let dir = tempfile::tempdir()?;
    // 1. 将目标路径故意设为目录，迫使原子写盘失败，验证 apply 绝不被调用。
    let blocked_path = dir.path().join(PHYSICAL_DPI_STATE_FILENAME);
    fs::create_dir(&blocked_path)?;
    let blocked_store = PhysicalDpiRecoveryStore::new(blocked_path);
    let apply_invoked = AtomicBool::new(false);
    let err = blocked_store
        .apply_dpi_scale_with_recovery(r"\\.\DISPLAY1", 100, 150, || {
            apply_invoked.store(true, Ordering::SeqCst);
            Ok(150)
        })
        .err()
        .ok_or("写盘失败必须拒绝修改 DPI")?;
    assert!(
        !apply_invoked.load(Ordering::SeqCst),
        "写盘失败绝不能执行 apply"
    );
    assert!(!err.to_string().is_empty());

    // 2. 正常目录中 apply 返回错误时，首次预写条目自动回滚删除状态文件。
    let clean_dir = tempfile::tempdir()?;
    let store = PhysicalDpiRecoveryStore::in_config_root(clean_dir.path());
    let apply_err = store
        .apply_dpi_scale_with_recovery(r"\\.\DISPLAY1", 100, 150, || {
            Err(InfraError::SystemControl {
                action: "set_display_scale",
                reason: "CCD 驱动拒绝".to_owned(),
            })
        })
        .err()
        .ok_or("apply 失败必须向上透传错误")?;
    assert!(apply_err.to_string().contains("CCD 驱动拒绝"));
    assert!(!store.path().exists(), "首次修改失败后不应遗留空脏状态文件");
    Ok(())
}

/// 验证部分设备还原失败时仅保留失败条目供下次重试，已拔出物理屏自动清理；
/// 以及损坏 JSON / 未知 schema 版本返回可读配置错误。
#[test]
fn physical_dpi_recovery_retains_failed_entries_prunes_inactive_and_rejects_corrupt_state()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let store = PhysicalDpiRecoveryStore::in_config_root(dir.path());

    store.apply_dpi_scale_with_recovery(r"\\.\DISPLAY1", 100, 150, || Ok(150))?;
    store.apply_dpi_scale_with_recovery(r"\\.\DISPLAY2", 125, 175, || Ok(175))?;
    store.apply_dpi_scale_with_recovery(r"\\.\DISPLAY3", 100, 200, || Ok(200))?;

    // DISPLAY1 正常还原、DISPLAY2 暂时失败保留、DISPLAY3 已拔出自动清理。
    let restored: RefCell<BTreeMap<String, u16>> = RefCell::new(BTreeMap::new());
    let report = store.restore_persisted_with(
        |dev| !dev.eq_ignore_ascii_case(r"\\.\DISPLAY3"),
        |dev, pct| {
            if dev.eq_ignore_ascii_case(r"\\.\DISPLAY2") {
                return Err(InfraError::SystemControl {
                    action: "restore",
                    reason: "临时忙".to_owned(),
                });
            }
            restored.borrow_mut().insert(dev.to_owned(), pct);
            Ok(())
        },
    )?;

    assert!(!report.is_clean());
    assert_eq!(report.restored_devices, vec![r"\\.\DISPLAY1".to_owned()]);
    assert_eq!(
        report.pruned_inactive_devices,
        vec![r"\\.\DISPLAY3".to_owned()]
    );
    assert_eq!(report.failures.len(), 1);

    let remaining = store.load()?;
    assert_eq!(remaining.entries.len(), 1);
    assert!(remaining.get(r"\\.\DISPLAY2").is_some());

    // 重试还原 DISPLAY2 成功后彻底清理文件。
    let retry_report = store.restore_persisted_with(|_| true, |_, _| Ok(()))?;
    assert!(retry_report.is_clean());
    assert_eq!(
        retry_report.restored_devices,
        vec![r"\\.\DISPLAY2".to_owned()]
    );
    assert!(!store.path().exists());

    // 未知 schema 版本必须报错拒绝。
    let bad_state = PersistedPhysicalDpiState {
        schema_version: PHYSICAL_DPI_STATE_SCHEMA_VERSION + 99,
        entries: BTreeMap::new(),
    };
    fs::write(store.path(), serde_json::to_vec(&bad_state)?)?;
    assert!(store.load().is_err());

    // 损坏 JSON 必须报错拒绝。
    fs::write(store.path(), b"{invalid-json")?;
    assert!(store.load().is_err());
    Ok(())
}
