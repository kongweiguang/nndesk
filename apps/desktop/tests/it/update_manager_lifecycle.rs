//! `UpdateManager` 生命周期、取消令牌与后台周期静默检查外置回归测试：
//! 验证 `DownloadCancelHandle` 电平触发绝不丢唤醒、`install_and_restart` 阶段守卫、
//! 后台静默检查版本去重与平滑升级，以及 `shutdown()` 终止常驻定时轮询。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_core::UpdatePhase;
use nndesk_desktop::{
    runtime::WindowCommand,
    update_manager::{
        DownloadCancelHandle, PERIODIC_SILENT_CHECK_INTERVAL, STARTUP_SILENT_CHECK_DELAY,
        UpdateManager, apply_silent_check_release, is_silent_check_eligible,
    },
};
use nndesk_platform::updater::{
    LAST_UPDATE_ERROR_FILE_NAME, UpdateArchiveFormat, VerifiedUpdateRelease,
};

/// 构造指定版本号的已验签更新候选夹具。
fn sample_release(version: &str) -> VerifiedUpdateRelease {
    VerifiedUpdateRelease {
        version: version.to_owned(),
        release_tag: format!("v{version}"),
        published_at: "2026-12-08".to_owned(),
        notes: format!("Release {version}"),
        platform_key: "windows-x86_64".to_owned(),
        download_url: format!(
            "https://github.com/kongweiguang/nndesk/releases/download/v{version}/nnDesk-v{version}-windows-x86_64-setup.exe"
        ),
        sha256: "a".repeat(64),
        size_bytes: 24 * 1024 * 1024,
        archive_format: UpdateArchiveFormat::WindowsSetupExe,
        signed_envelope: Vec::new(),
    }
}

/// 返回标准 RFC 8032 测试向量对应的 32 字节 Base64 Ed25519 公钥常量。
const VALID_TEST_PUBLIC_KEY_BASE64: &str = "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";

#[tokio::test]
async fn download_cancel_handle_is_level_triggered_without_lost_wakeup() {
    // 先触发取消再进入 await，必须立即就绪而绝不挂起等待。
    let pre_triggered = DownloadCancelHandle::new();
    pre_triggered.trigger();
    assert!(pre_triggered.is_cancelled());
    tokio::time::timeout(Duration::from_millis(200), pre_triggered.cancelled())
        .await
        .expect("pre-triggered cancel handle must resolve immediately");

    // 先进入 await 再从另一任务触发取消，同样必须立即唤醒。
    let live = DownloadCancelHandle::new();
    let live_clone = live.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let waker = tokio::spawn(async move {
        let _ = ready_rx.await;
        live_clone.trigger();
    });
    let _ = ready_tx.send(());
    tokio::time::timeout(Duration::from_secs(1), live.cancelled())
        .await
        .expect("live cancel handle must wake on trigger");
    waker.await.expect("waker join");
    assert!(live.is_cancelled());
}

#[tokio::test]
async fn update_manager_guards_install_before_ready_and_keeps_cancel_idempotent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (tx, rx) = unbounded();
    let manager = UpdateManager::new(
        temp.path().join("updates"),
        tokio::runtime::Handle::current(),
        tx,
    );

    // 未进入 ReadyToInstall 前严禁触发安装或发送退出指令。
    assert!(manager.install_and_restart().is_err());
    assert!(
        rx.try_recv().is_err(),
        "拒绝安装时不得发送 QuitApplication 或无关窗口指令"
    );

    // 空闲态调用取消下载必须安全幂等。
    manager
        .cancel_download()
        .expect("idle cancel_download must be idempotent");
}

#[test]
fn silent_check_state_policy_covers_up_to_date_deduplicates_same_version_and_protects_active_work()
{
    assert_eq!(STARTUP_SILENT_CHECK_DELAY, Duration::from_secs(5));
    assert_eq!(
        PERIODIC_SILENT_CHECK_INTERVAL,
        Duration::from_secs(6 * 60 * 60)
    );

    assert!(is_silent_check_eligible(&UpdatePhase::Idle));
    assert!(is_silent_check_eligible(&UpdatePhase::UpToDate {
        checked_at: "12:00:00".to_owned(),
    }));
    assert!(is_silent_check_eligible(&UpdatePhase::Error {
        message: "offline".to_owned(),
    }));
    assert!(!is_silent_check_eligible(&UpdatePhase::Checking));
    assert!(!is_silent_check_eligible(&UpdatePhase::Downloading {
        version: "0.1.9".to_owned(),
        received_bytes: 10,
        total_bytes: 100,
    }));
    assert!(!is_silent_check_eligible(&UpdatePhase::ReadyToInstall {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: String::new(),
    }));
    assert!(!is_silent_check_eligible(&UpdatePhase::Installing {
        version: "0.1.9".to_owned(),
    }));

    // 从 UpToDate 命中新版本必须切入 Available 并触发刷新。
    let mut phase = UpdatePhase::UpToDate {
        checked_at: "12:00:00".to_owned(),
    };
    let mut slot = None;
    assert!(apply_silent_check_release(
        &mut phase,
        &mut slot,
        sample_release("0.1.9")
    ));
    assert!(matches!(phase, UpdatePhase::Available { ref version, .. } if version == "0.1.9"));

    // 下一轮定时检查命中同一 0.1.9 版本时必须静默去重（不重复通知界面刷新）。
    assert!(!apply_silent_check_release(
        &mut phase,
        &mut slot,
        sample_release("0.1.9")
    ));

    // 后续发布了更高的 0.1.10 时必须平滑推进至最新版本并通知刷新。
    assert!(apply_silent_check_release(
        &mut phase,
        &mut slot,
        sample_release("0.1.10")
    ));
    assert!(matches!(phase, UpdatePhase::Available { ref version, .. } if version == "0.1.10"));

    // 若用户已开始下载，延迟返回的静默检查结果绝不能覆盖下载进度。
    let mut downloading = UpdatePhase::Downloading {
        version: "0.1.10".to_owned(),
        received_bytes: 512,
        total_bytes: 1024,
    };
    assert!(!apply_silent_check_release(
        &mut downloading,
        &mut slot,
        sample_release("0.1.11")
    ));
}

#[tokio::test]
async fn periodic_silent_check_loop_detects_new_releases_and_stops_cleanly_on_shutdown() {
    if nndesk_platform::updater::current_platform_key().is_none() {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let (win_tx, win_rx) = unbounded();
    let manager = UpdateManager::new_with_public_key(
        temp.path().join("updates"),
        tokio::runtime::Handle::current(),
        win_tx,
        Some(VALID_TEST_PUBLIC_KEY_BASE64),
    );
    assert!(manager.status_snapshot().configured);

    let call_count = Arc::new(AtomicUsize::new(0));
    let (tick_tx, mut tick_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
    let count_for_loop = Arc::clone(&call_count);

    manager.spawn_silent_check_loop_with(
        Duration::from_millis(5),
        Duration::from_millis(10),
        move || {
            let round = count_for_loop.fetch_add(1, Ordering::SeqCst) + 1;
            let tx = tick_tx.clone();
            async move {
                let res = match round {
                    1 => Ok(None),
                    2 | 3 => Ok(Some(sample_release("9.9.1"))),
                    _ => Ok(Some(sample_release("9.9.2"))),
                };
                let _ = tx.send(round);
                res
            }
        },
    );

    // 等待第 4 轮完成且状态机真正落盘到 9.9.2 后再调用 shutdown，避免高负载下在后台写入前抢先取消导致偶发竞态。
    for expected_round in 1..=4 {
        let round = tokio::time::timeout(Duration::from_secs(2), tick_rx.recv())
            .await
            .expect("silent check round must complete within timeout")
            .expect("channel open");
        assert_eq!(round, expected_round);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = manager.status_snapshot();
        if matches!(
            snap.phase,
            UpdatePhase::Available { ref version, .. } if version == "9.9.2"
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 9.9.2 落盘超时，当前状态：{:?}",
            snap.phase
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    manager.shutdown();

    let snap = manager.status_snapshot();
    assert!(matches!(
        snap.phase,
        UpdatePhase::Available { ref version, .. } if version == "9.9.2"
    ));

    let refresh_events: Vec<_> = win_rx
        .try_iter()
        .filter(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots))
        .collect();
    assert_eq!(
        refresh_events.len(),
        2,
        "仅在首次发现 9.9.1 与升级发现 9.9.2 时通知主控台刷新，相同版本重复轮询不得扰动界面"
    );
}

/// 验证启动维护优先一次性消费 `last-update-error.txt` 切入 `UpdatePhase::Error` 并推送主控台刷新，
/// 同时正常清理残留暂存目录且绝不阻塞后续后台静默更新探测。
#[tokio::test]
async fn startup_maintenance_consumes_last_update_failure_notice_once_and_keeps_silent_check_active()
 {
    if nndesk_platform::updater::current_platform_key().is_none() {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let updates_root = temp.path().join("updates");
    std::fs::create_dir_all(updates_root.join("staging").join("run-stale")).expect("staging dir");
    std::fs::create_dir_all(updates_root.join("apply")).expect("apply dir");
    std::fs::write(updates_root.join("apply").join("apply-old.ps1"), "# stale").expect("stale ps1");

    let expected_notice = "用户取消了 UAC 管理员提权确认（退出码 1223）";
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    std::fs::write(&notice_path, format!("\u{feff}{expected_notice}\r\n")).expect("write notice");

    let (win_tx, win_rx) = unbounded();
    let manager = UpdateManager::new_with_public_key(
        updates_root.clone(),
        tokio::runtime::Handle::current(),
        win_tx.clone(),
        Some(VALID_TEST_PUBLIC_KEY_BASE64),
    );
    manager.run_startup_maintenance(false);

    let snap = manager.status_snapshot();
    assert!(snap.is_error());
    assert!(snap.has_titlebar_indicator());
    assert_eq!(
        snap.phase,
        UpdatePhase::Error {
            message: expected_notice.to_owned(),
        }
    );
    assert!(matches!(
        win_rx.try_recv(),
        Ok(WindowCommand::RefreshConsoleSnapshots)
    ));
    assert!(!notice_path.exists(), "失败回显文件必须一次性消费并删除");
    assert!(!updates_root.join("staging").exists());
    assert!(!updates_root.join("apply").exists());

    // 同一目录再次启动维护不得重复弹出已消费过的旧错误。
    let (win_tx2, win_rx2) = unbounded();
    let second_manager = UpdateManager::new_with_public_key(
        updates_root,
        tokio::runtime::Handle::current(),
        win_tx2,
        Some(VALID_TEST_PUBLIC_KEY_BASE64),
    );
    second_manager.run_startup_maintenance(false);
    assert_eq!(second_manager.status_snapshot().phase, UpdatePhase::Idle);
    assert!(win_rx2.try_recv().is_err());

    // 根因回归：启动消费 last-update-error.txt 后，后续 5 秒延迟静默检查即使命中新版本也绝不得静默覆盖该一次性失败回显！
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_loop = Arc::clone(&fetch_calls);
    manager.spawn_silent_check_loop_with(
        Duration::from_millis(5),
        Duration::from_millis(10),
        move || {
            let calls = Arc::clone(&calls_for_loop);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(sample_release("9.9.9")))
            }
        },
    );

    tokio::time::sleep(Duration::from_millis(45)).await;
    manager.shutdown();
    assert_eq!(
        fetch_calls.load(Ordering::SeqCst),
        0,
        "启动失败回显尚未被用户主动确认前，静默检查必须跳过以避免 5 秒后覆盖并吞掉 UAC 取消等失败原因"
    );
    assert_eq!(
        manager.status_snapshot().phase,
        UpdatePhase::Error {
            message: expected_notice.to_owned(),
        }
    );
}
