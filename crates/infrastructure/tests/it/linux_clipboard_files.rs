//! Linux 文件剪贴板路径规范化、无序列号三态轮询游标与粘贴前活跃文件探测回归测试。
//!
//! 约束：全部用例使用纯内存后端，在 Windows / macOS / Linux CI 上均可确定性执行，
//! 严禁触碰真实宿主机剪贴板。
//!
//! @author kongweiguang


use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::ports::system::ClipboardPayload;
use nndesk_infrastructure::{
    ClipboardBackend, ClipboardFilesCursor, ClipboardFilesPoll, InfraError, MemoryClipboardBackend,
    SystemClipboardPort, canonical_file_list_digest, normalize_linux_clipboard_file_paths,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 校验 `normalize_linux_clipboard_file_paths` 对 `arboard 3.7.0` 缺陷与异常输入的跨平台处理。
#[test]
fn normalize_linux_paths_fixes_localhost_filters_invalid_dedups_and_caps() {
    let raw = vec![
        PathBuf::from("/home/u/报告 文档.pdf"),
        PathBuf::from("localhost/home/u/报告 文档.pdf"),
        PathBuf::from("LOCALHOST/tmp/hello world.txt"),
        PathBuf::from("remotehost/share/secret.txt"),
        PathBuf::from("relative/path.txt"),
        PathBuf::from("localhost"),
        PathBuf::from("localhost/"),
        PathBuf::from("/"),
        PathBuf::from(""),
        PathBuf::from("/tmp/bad\0name.txt"),
    ];
    let normalized = normalize_linux_clipboard_file_paths(raw);
    assert_eq!(
        normalized,
        vec![
            PathBuf::from("/home/u/报告 文档.pdf"),
            PathBuf::from("/tmp/hello world.txt"),
        ]
    );

    let many: Vec<PathBuf> = (0..4200)
        .map(|i| PathBuf::from(format!("/tmp/file_{i}.bin")))
        .collect();
    let capped = normalize_linux_clipboard_file_paths(many);
    assert_eq!(capped.len(), 4096);
    assert_eq!(capped[0], PathBuf::from("/tmp/file_0.bin"));
    assert_eq!(capped[4095], PathBuf::from("/tmp/file_4095.bin"));
}

/// 校验无序列号（`seq == None`，模拟 Linux）三态轮询状态转移：
/// `Changed(A)` → `UnchangedActive` → 清空切纯文本 `Absent` → 重新复制 `A` 返回 `Changed(A)`。
#[test]
fn poll_files_state_without_sequence_transitions_cleanly() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    let files_a = vec![PathBuf::from("/home/u/alpha.txt")];
    let digest_a = canonical_file_list_digest(&files_a)?;

    backend.simulate_local_file_copy(files_a.clone())?;
    let mut cursor = ClipboardFilesCursor::default();
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::Changed(files_a.clone())
    );
    assert_eq!(cursor.seq, None);
    assert_eq!(cursor.last_digest, Some(digest_a));

    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::UnchangedActive
    );
    assert_eq!(cursor.last_digest, Some(digest_a));

    backend.simulate_local_file_copy(Vec::new())?;
    backend.simulate_local_copy(Some(ClipboardPayload::Text("plain text".to_owned())))?;
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::Absent
    );
    assert_eq!(cursor.last_digest, None);

    backend.simulate_local_file_copy(files_a.clone())?;
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::Changed(files_a)
    );
    assert_eq!(cursor.last_digest, Some(digest_a));
    Ok(())
}

/// 校验无序列号平台下两个独立消费者（Desktop 与 RemoteApp）都会各收到一次 `Changed(A)`，
/// 随后各自收到 `UnchangedActive`，且远端回声在无序列号下仍被抑制为 `UnchangedActive`。
#[test]
fn poll_files_state_without_sequence_isolates_multiple_consumers_and_echo() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    let files_a = vec![PathBuf::from("/home/u/shared.tar")];
    let files_remote = vec![PathBuf::from("/home/u/remote.zip")];

    backend.simulate_local_file_copy(files_a.clone())?;
    let mut cursor_desktop = ClipboardFilesCursor::default();
    let mut cursor_remote_app = ClipboardFilesCursor::default();

    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_desktop)?,
        ClipboardFilesPoll::Changed(files_a.clone())
    );
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_remote_app)?,
        ClipboardFilesPoll::Changed(files_a)
    );
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_desktop)?,
        ClipboardFilesPoll::UnchangedActive
    );
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_remote_app)?,
        ClipboardFilesPoll::UnchangedActive
    );

    // 远端写入回声必须抑制为 UnchangedActive，避免被回传或误落入文本通道。
    port.write_files(&files_remote)?;
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_desktop)?,
        ClipboardFilesPoll::UnchangedActive
    );
    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor_remote_app)?,
        ClipboardFilesPoll::UnchangedActive
    );
    Ok(())
}

/// 可注入单次文件读取错误的无序列号模拟后端。
struct FailOnceNoSeqBackend {
    fail_next: AtomicBool,
    files: Mutex<Vec<PathBuf>>,
}

impl ClipboardBackend for FailOnceNoSeqBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(None)
    }

    fn write_raw(&self, _: &ClipboardPayload) -> Result<(), InfraError> {
        Ok(())
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        if self.fail_next.swap(false, Ordering::AcqRel) {
            return Err(InfraError::Clipboard {
                reason: "X11 selection read timeout".to_owned(),
            });
        }
        Ok(self.files.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
}

/// 校验无序列号读取瞬态报错时不得推进或清空 `cursor.last_digest`，下拍重试应恢复。
#[test]
fn poll_files_state_without_sequence_preserves_cursor_on_error() -> TestResult {
    let file_a = vec![PathBuf::from("/home/u/a.txt")];
    let file_b = vec![PathBuf::from("/home/u/b.txt")];
    let backend = Arc::new(FailOnceNoSeqBackend {
        fail_next: AtomicBool::new(false),
        files: Mutex::new(file_a.clone()),
    });
    let port = SystemClipboardPort::with_backend(backend.clone());
    let mut cursor = ClipboardFilesCursor::default();
    let digest_a = canonical_file_list_digest(&file_a)?;

    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::Changed(file_a)
    );
    assert_eq!(cursor.last_digest, Some(digest_a));

    backend.fail_next.store(true, Ordering::Release);
    *backend.files.lock().unwrap_or_else(|p| p.into_inner()) = file_b.clone();
    assert!(port.poll_changed_files_state_since(&mut cursor).is_err());
    assert_eq!(cursor.last_digest, Some(digest_a));

    assert_eq!(
        port.poll_changed_files_state_since(&mut cursor)?,
        ClipboardFilesPoll::Changed(file_b)
    );
    Ok(())
}

/// 校验粘贴前活跃文件探测仅在无序列号平台触发，有序列号平台直接走快路径返回 `false`。
#[test]
fn has_active_local_files_for_pre_paste_respects_sequence_availability() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    assert!(!port.has_active_local_files_for_pre_paste());
    backend.simulate_local_file_copy(vec![PathBuf::from("/home/u/doc.odt")])?;
    assert!(port.has_active_local_files_for_pre_paste());

    // 有序列号平台交由 `should_skip_pre_paste_for_offered_files` 快路径处理。
    backend.simulate_change_sequence(42);
    assert!(!port.has_active_local_files_for_pre_paste());

    backend.simulate_change_sequence(0);
    assert!(port.has_active_local_files_for_pre_paste());
    backend.simulate_local_file_copy(Vec::new())?;
    assert!(!port.has_active_local_files_for_pre_paste());
    Ok(())
}
