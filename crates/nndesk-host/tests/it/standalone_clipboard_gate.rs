//! 单应用剪贴板授权代次回归。
//! @author kongweiguang

use nndesk_host_runtime::session_pumps::clip_bulk as standalone_clipboard_bulk;

use standalone_clipboard_bulk::ClipGate;

/// 已经取得的旧读取许可必须在关闭时撤销，重新启用不能复活旧令牌。
#[test]
fn disabling_revokes_old_streams_and_reenable_creates_new_epoch() {
    let _receiver = standalone_clipboard_bulk::spawn_clipboard_bulk;
    let gate = ClipGate::new(true);
    let first = gate.token().expect("initial epoch");
    let second = gate.token().expect("same epoch");
    gate.set_enabled(false);
    assert!(first.is_cancelled());
    assert!(second.is_cancelled());
    assert!(gate.token().is_none());
    gate.set_enabled(true);
    let resumed = gate.token().expect("new epoch");
    assert!(!resumed.is_cancelled());
    assert!(first.is_cancelled());
    assert!(gate.with_epoch(&first, || 7).is_none());
    assert_eq!(gate.with_epoch(&resumed, || 9), Some(9));
    gate.set_enabled(false);
    assert!(resumed.is_cancelled());
}

/// 幂等启用不得取消进行中的读流，避免重复配置中断用户粘贴。
#[test]
fn repeated_enable_preserves_active_epoch() {
    let gate = ClipGate::new(false);
    assert!(gate.token().is_none());
    gate.set_enabled(true);
    let current = gate.token().expect("enabled epoch");
    gate.set_enabled(true);
    assert!(!current.is_cancelled());
    gate.set_enabled(false);
    gate.set_enabled(false);
    assert!(current.is_cancelled());
}

use nndesk_application::{
    AppError, FileTransferService, ports::transport::BulkStream, tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::{
    FileAccessOperation, FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use std::{
    path::PathBuf,
    sync::{Arc, Barrier, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

struct TestStream {
    incoming: Mutex<Option<BulkFrame>>,
    sent: Mutex<Vec<BulkFrame>>,
    wait: bool,
}

#[async_trait::async_trait]
impl BulkStream for TestStream {
    /// 测试只记录响应，确保不会启动未授权的文件发送。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent.lock().unwrap().push(frame.clone());
        Ok(())
    }
    /// 模拟单个首帧或永久等待，用于验证取消能唤醒接收。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        if self.wait {
            std::future::pending().await
        } else {
            Ok(self.incoming.lock().unwrap().take())
        }
    }
    /// 本测试不依赖连接关闭副作用。
    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 未登记在 shelf 的文件必须得到拒绝，不能返回文件内容。
#[tokio::test]
async fn standalone_stream_rejects_unoffered_path() {
    let stream = TestStream {
        incoming: Mutex::new(Some(BulkFrame::FileTransfer(
            FileTransferFrame::StreamRangeRequest {
                transfer_id: TransferId::new(),
                remote_path: "unoffered.txt".into(),
                offset: 0,
                max_bytes: 16,
            },
        ))),
        sent: Mutex::new(Vec::new()),
        wait: false,
    };
    standalone_clipboard_bulk::handle_clipboard_stream(
        &stream,
        &FileTransferService::new(),
        &VirtualClipboardShelf::new(),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        stream.sent.lock().unwrap().as_slice(),
        [BulkFrame::FileTransfer(FileTransferFrame::Reject { .. })]
    ));
}

/// 关闭同步必须解除仍在等待首帧的读取，而不是等待远端主动断开。
#[tokio::test]
async fn disabling_interrupts_pending_stream() {
    let stream = Arc::new(TestStream {
        incoming: Mutex::new(None),
        sent: Mutex::new(Vec::new()),
        wait: true,
    });
    let gate = ClipGate::new(true);
    let token = gate.token().unwrap();
    let clone = stream.clone();
    let task = tokio::spawn(async move {
        standalone_clipboard_bulk::handle_clipboard_stream(
            &*clone,
            &FileTransferService::new(),
            &VirtualClipboardShelf::new(),
            token,
            CancellationToken::new(),
        )
        .await;
    });
    gate.set_enabled(false);
    tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .expect("cancelled stream exits")
        .unwrap();
    assert!(stream.sent.lock().unwrap().is_empty());
}

/// 验证两阶段准备期间调用 `set_enabled(false)` 不会被阻塞且能毫秒级返回，
/// 随后旧代次通过 `with_epoch` 提交时被拦截，绝不污染 `HostFileAccessGuard` 白名单或 `VirtualClipboardShelf`。
#[test]
fn slow_prepare_does_not_block_disable_and_stale_epoch_commit_is_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_root = temp.path().join("cfg");
    let old_file = temp.path().join("old.txt");
    let new_file = temp.path().join("new.txt");
    std::fs::create_dir_all(&cfg_root).expect("mkdir cfg");
    std::fs::write(&old_file, b"old-data").expect("write old");
    std::fs::write(&new_file, b"new-data").expect("write new");

    let file_guard = Arc::new(HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: vec![cfg_root],
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    }));
    let accepted_old = file_guard.replace_clipboard_offered_files(std::slice::from_ref(&old_file));
    assert_eq!(accepted_old.len(), 1);
    let canonical_old = accepted_old[0].clone();

    let shelf = Arc::new(VirtualClipboardShelf::new());
    let gate = Arc::new(ClipGate::new(true));
    let old_epoch = gate.token().expect("active epoch");

    let entered_prepare = Arc::new(Barrier::new(2));
    let release_prepare = Arc::new(Barrier::new(2));

    let fg_bg = Arc::clone(&file_guard);
    let sh_bg = Arc::clone(&shelf);
    let gate_bg = Arc::clone(&gate);
    let entered_bg = Arc::clone(&entered_prepare);
    let release_bg = Arc::clone(&release_prepare);
    let new_file_bg = new_file.clone();
    let old_epoch_bg = old_epoch.clone();
    let worker = std::thread::spawn(move || {
        // 完全在 `ClipGate` 锁外执行规范化与目录树准备。
        let prepared_paths =
            fg_bg.prepare_clipboard_offered_files(std::slice::from_ref(&new_file_bg));
        let prepared_offer = sh_bg.prepare_offer_paths(&prepared_paths);
        assert_eq!(prepared_paths.len(), 1);
        assert!(!prepared_offer.is_empty());

        entered_bg.wait();
        release_bg.wait();

        gate_bg.with_epoch(&old_epoch_bg, || {
            fg_bg.commit_clipboard_offered_files(&prepared_paths);
            sh_bg.commit_prepared_offer(prepared_offer)
        })
    });

    entered_prepare.wait();
    // 慢准备尚未释放，主线程必须能立即关闭同步并撤回货架，且绝不被阻塞。
    let disable_started = Instant::now();
    gate.set_enabled(false);
    let withdraw_id = shelf.clear_and_withdraw();
    assert!(
        disable_started.elapsed() < Duration::from_millis(200),
        "锁外慢准备不得阻塞 set_enabled(false)"
    );
    assert!(old_epoch.is_cancelled());

    release_prepare.wait();
    let committed = worker.join().expect("worker join");
    assert!(committed.is_none(), "旧代次提交必须被 ClipGate 拦截");
    assert!(
        file_guard
            .authorize(&new_file, FileAccessOperation::ReadDownload)
            .is_err(),
        "被拦截的旧代次不得把新文件写入白名单"
    );
    assert!(
        file_guard
            .authorize(&canonical_old, FileAccessOperation::ReadDownload)
            .is_ok(),
        "准备阶段与被拦截的旧代次不得擅自篡改原有白名单"
    );
    assert!(
        shelf
            .authorize_stream_source(&new_file.to_string_lossy())
            .is_err(),
        "被拦截的旧代次不得把新文件写入货架"
    );

    // 重新启用并提交新快照时，`offer_id` 必须严格大于此前撤回编号。
    gate.set_enabled(true);
    let new_epoch = gate.token().expect("new epoch");
    let fresh_paths: Vec<PathBuf> =
        file_guard.prepare_clipboard_offered_files(std::slice::from_ref(&new_file));
    let fresh_offer = shelf.prepare_offer_paths(&fresh_paths);
    let fresh_snapshot = gate
        .with_epoch(&new_epoch, || {
            file_guard.commit_clipboard_offered_files(&fresh_paths);
            shelf.commit_prepared_offer(fresh_offer)
        })
        .expect("new epoch commits");
    assert!(
        fresh_snapshot.offer_id > withdraw_id,
        "提交编号必须严格大于此前撤回编号，禁止回退"
    );
    assert!(
        file_guard
            .authorize(&new_file, FileAccessOperation::ReadDownload)
            .is_ok()
    );
}

/// 验证修订号绑定的白名单回滚：候选 B 漂移/发送失败时恢复 A，但禁用清空后的晚到回滚绝不复活 A。
#[test]
fn whitelist_rollback_preserves_offer_a_and_never_resurrects_after_clear() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_a = temp.path().join("a.txt");
    let file_b = temp.path().join("b.txt");
    std::fs::write(&file_a, b"alpha").expect("write a");
    std::fs::write(&file_b, b"bravo").expect("write b");

    let guard = HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: Vec::new(),
        allowed_roots: None,
        session_trust: FileSessionTrust::AssistPin,
        allow_assist_file_transfer: false,
    });
    let shelf = VirtualClipboardShelf::new();

    let paths_a = guard.prepare_clipboard_offered_files(std::slice::from_ref(&file_a));
    let canonical_a = paths_a[0].clone();
    let _rb_a = guard
        .commit_clipboard_offered_files_with_rollback(&paths_a)
        .expect("rollback token for A");
    let snap_a = shelf.offer_paths(&paths_a);

    // 连续 6 次提交候选 B 后漂移/发送失败并回滚：B 不可读，A 在货架与白名单中始终有效。
    let paths_b = guard.prepare_clipboard_offered_files(std::slice::from_ref(&file_b));
    let canonical_b = paths_b[0].clone();
    for _ in 0..6 {
        let rb_b = guard
            .commit_clipboard_offered_files_with_rollback(&paths_b)
            .expect("rollback token for B");
        let snap_b = shelf.offer_paths(&paths_b);
        assert_ne!(snap_a.offer_id, snap_b.offer_id);
        assert!(shelf.revoke_offer(snap_b.offer_id));
        assert!(guard.rollback_clipboard_offered_files(rb_b));
        assert!(
            guard
                .authorize(&file_a, FileAccessOperation::ReadDownload)
                .is_ok()
        );
        assert!(
            guard
                .authorize(&file_b, FileAccessOperation::ReadDownload)
                .is_err()
        );
        assert!(
            shelf
                .authorize_stream_source(&canonical_a.to_string_lossy())
                .is_ok()
        );
        assert!(
            shelf
                .authorize_stream_source(&canonical_b.to_string_lossy())
                .is_err()
        );
    }

    // 若候选 B 提交后会话被关闭/清空，晚到回滚必须失败且不得复活 A。
    let rb_stale = guard
        .commit_clipboard_offered_files_with_rollback(&paths_b)
        .expect("rollback token before clear");
    guard.clear_clipboard_offered_files();
    assert!(!guard.rollback_clipboard_offered_files(rb_stale));
    assert!(
        guard
            .authorize(&file_a, FileAccessOperation::ReadDownload)
            .is_err()
    );
    assert!(
        guard
            .authorize(&file_b, FileAccessOperation::ReadDownload)
            .is_err()
    );
}
