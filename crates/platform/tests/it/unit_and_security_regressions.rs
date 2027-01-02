//! 迁移自原 `tests/unit/*` 的白盒回归测试 + 本轮预审计安全边界（#19.1–#19.3）与黄金 `settings.toml` 兼容测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_platform::{
    SettingsRecoveryState, TomlSettingsStore,
    platform::{
        clipboard_codec::{ClipboardChunkAssembler, ClipboardImageChunk},
        privacy_curtain_artwork::{rasterize_aa_rounded_rect_bgra, rasterize_radial_glow_bgra},
        virtual_file_source::{
            VirtualFileChunkSource, VirtualFileError,
            promise_cache::{PasteboardPromiseStageCache, PasteboardPromiseTreeEntry},
        },
    },
};
use nndesk_session_core::ports::{
    storage::{AppSettings, LanguagePreference, SettingsStore, ThemePreference},
    transport::RelayPolicy,
};

struct CountingSource(AtomicUsize);

impl VirtualFileChunkSource for CountingSource {
    fn read_chunk(&self, _: usize, offset: u64, _: usize) -> Result<Vec<u8>, VirtualFileError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(if offset == 0 { vec![42] } else { Vec::new() })
    }

    fn cancel(&self, _: usize) {}
}

/// 同号新供给已经可用时，旧提供者的迟到回调不得读取、缓存或返回新文件（原 `unit/promise_cache.rs`）。
#[test]
fn delayed_reader_rechecks_identity_under_the_cache_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cache = PasteboardPromiseStageCache::new(dir.path().join("offers"));
    let source = Arc::new(CountingSource(AtomicUsize::new(0)));
    let entry = PasteboardPromiseTreeEntry {
        relative_path: "item".to_owned(),
        is_dir: false,
        size_bytes: 1,
        modified_unix_secs: None,
        source_file_index: Some(0),
    };
    cache
        .install_offer(7, vec!["item".to_owned()], vec![entry], source.clone())
        .unwrap();
    let stale = cache.fulfill_if_current(7, || {
        assert!(cache.is_locked_for_test());
        false
    });
    assert!(matches!(stale, Err(VirtualFileError::Cancelled { .. })));
    assert_eq!(source.0.load(Ordering::Relaxed), 0);
    let paths = cache.fulfill_if_current(7, || true).unwrap();
    assert_eq!(std::fs::read(&paths[0]).unwrap(), [42]);
    assert_eq!(source.0.load(Ordering::Relaxed), 1);
    assert_eq!(cache.fulfill_offer(7).unwrap(), paths);
    assert_eq!(source.0.load(Ordering::Relaxed), 1);
}

/// 预审计 #19.1：空载荷多分片与过期 `transfer_id` 不得撑爆重组器或打断活跃传输。
#[test]
fn clipboard_chunk_assembler_rejects_empty_flood_and_stale_transfer_id() {
    let mut asm = ClipboardChunkAssembler::new();
    let empty_flood = ClipboardImageChunk {
        transfer_id: 10,
        chunk_index: 0,
        total_chunks: 2,
        total_bytes: 100,
        expected_blake3: [0u8; 32],
        data: Vec::new(),
    };
    assert!(asm.push_chunk(empty_flood).is_err());

    let huge_chunks = ClipboardImageChunk {
        transfer_id: 10,
        chunk_index: 0,
        total_chunks: u32::MAX,
        total_bytes: 100,
        expected_blake3: [0u8; 32],
        data: vec![1],
    };
    assert!(asm.push_chunk(huge_chunks).is_err());

    // 启动 transfer_id = 10，随后到达过期 transfer_id = 9 必须被拒绝且不破坏 10 的进度。
    let full = b"hello-clipboard-world-123456";
    let hash = *blake3::hash(full).as_bytes();
    assert!(
        asm.push_chunk(ClipboardImageChunk {
            transfer_id: 10,
            chunk_index: 0,
            total_chunks: 2,
            total_bytes: full.len() as u32,
            expected_blake3: hash,
            data: full[..14].to_vec(),
        })
        .unwrap()
        .is_none()
    );
    assert!(
        asm.push_chunk(ClipboardImageChunk {
            transfer_id: 9,
            chunk_index: 0,
            total_chunks: 1,
            total_bytes: 1,
            expected_blake3: [1u8; 32],
            data: vec![9],
        })
        .is_err()
    );
    let done = asm
        .push_chunk(ClipboardImageChunk {
            transfer_id: 10,
            chunk_index: 1,
            total_chunks: 2,
            total_bytes: full.len() as u32,
            expected_blake3: hash,
            data: full[14..].to_vec(),
        })
        .unwrap()
        .expect("活跃 transfer_id=10 应完整重组");
    assert_eq!(done.as_slice(), full);
}

/// 预审计 #19.3：超大防窥幕光栅尺寸必须溢出安全早退，不得 panic 或触发巨额分配。
#[test]
fn privacy_curtain_raster_guards_dimension_overflow() {
    let rect = rasterize_aa_rounded_rect_bgra(u32::MAX, 4, 1.0, [0, 0, 0, 255], [0, 0, 0, 0], 0.0);
    assert!(rect.bgra.is_empty());
    let glow = rasterize_radial_glow_bgra(u32::MAX, [0, 0, 255, 255]);
    assert!(glow.bgra.is_empty());
}

/// 黄金 `settings.toml` v1/v2 -> v3 无镜像编解码向后兼容回归。
#[tokio::test]
async fn settings_golden_v1_v2_v3_migration_compat() {
    let dir = tempfile::tempdir().unwrap();
    let store = TomlSettingsStore::in_root(dir.path()).unwrap();
    let v1_toml = r#"
schema_version = 1
revision = 5
theme = "dark"
reduce_motion = true
device_name = "Legacy-V1"
launch_on_startup = true
enable_lan_discovery = false

[relay_policy]
mode = "custom"
urls = ["https://relay.example.internal"]

[default_profile]
quality_preset = "office_true_color"
target_fps = 60
min_bitrate_kbps = 2000
max_bitrate_kbps = 16000
preferred_codec = "hevc"
chroma = "yuv444"
color_depth = "bit8"
cursor_mode = "smart"
audio_enabled = true
clipboard_sync = true

[access_policy]
allow_incoming = true
default_access_mode = "full_control"
max_auth_failures_before_lockout = 5
base_lockout_secs = 30
max_lockout_secs = 300

[access_policy.pin_rotation]
kind = "every_minutes"
minutes = 15
"#;
    std::fs::write(store.settings_path(), v1_toml).unwrap();
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.revision, 5);
    assert_eq!(loaded.theme, ThemePreference::Dark);
    assert_eq!(loaded.language, LanguagePreference::System);
    assert!(loaded.launch_minimized_on_startup);
    assert_eq!(
        loaded.relay_policy,
        RelayPolicy::Custom(vec!["https://relay.example.internal".to_owned()])
    );
    assert_eq!(
        store.inspect_recovery_state().await.unwrap(),
        SettingsRecoveryState::Healthy { revision: 5 }
    );

    // 以 v3 显式保存 false 后再次加载必须保留 false（不得被迁移规则覆盖回 true）。
    let mut updated: AppSettings = loaded.clone();
    updated.launch_minimized_on_startup = false;
    updated.language = LanguagePreference::ZhCn;
    let saved = store.save_if_revision_matches(&updated, 5).await.unwrap();
    assert_eq!(saved.revision, 6);
    let reloaded = store.load().await.unwrap();
    assert!(!reloaded.launch_minimized_on_startup);
    assert_eq!(reloaded.language, LanguagePreference::ZhCn);
}

/// Windows 同步窗口操作探测与缩放补发 Ctrl-Up 回归（原 `unit/window_response.rs` + `unit/zoom_dispatch.rs`）。
#[cfg(windows)]
mod win_window_fit_unit_tests {
    use std::{cell::Cell, sync::mpsc, time::Instant};

    use nndesk_platform::{
        InfraError,
        platform::win_window_fit::{
            WindowsWindowFitBackend, dispatch_zoom, guarded_window_operation,
        },
    };
    use windows::{
        Win32::UI::{
            Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, VK_CONTROL, VK_OEM_PLUS},
            WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED},
        },
        core::w,
    };

    #[test]
    fn rejected_probe_never_executes_window_operation() {
        for action in [
            "win_set_rect",
            "win_restore_normal",
            "win_set_maximized",
            "win_set_minimized",
        ] {
            let called = Cell::new(false);
            let result = guarded_window_operation(
                action,
                1,
                || (2, 3),
                || false,
                || {
                    called.set(true);
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert!(!called.get());
        }
    }

    #[test]
    fn same_thread_is_rejected_before_probe() {
        let probed = Cell::new(false);
        let result = guarded_window_operation(
            "test",
            2,
            || (2, 3),
            || {
                probed.set(true);
                true
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert!(!probed.get());
    }

    #[test]
    fn responsive_window_executes_and_propagates_failure() {
        let called = Cell::new(false);
        let result = guarded_window_operation(
            "test",
            1,
            || (2, 3),
            || true,
            || {
                called.set(true);
                Err(InfraError::SystemControl {
                    action: "test",
                    reason: "窗口操作失败".into(),
                })
            },
        );
        assert!(called.get());
        assert!(result.is_err());
    }

    #[test]
    fn unresponsive_window_is_bounded_and_does_not_mutate() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!(""),
                    WS_OVERLAPPED,
                    0,
                    0,
                    10,
                    10,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("创建隐藏窗口");
            ready_tx.send(hwnd.0 as usize as u64).unwrap();
            release_rx.recv().unwrap();
            unsafe { DestroyWindow(hwnd) }.expect("销毁窗口");
        });
        let window_id = ready_rx.recv().unwrap();
        let called = Cell::new(false);
        let start = Instant::now();
        let result = WindowsWindowFitBackend::with_responsive_hwnd(window_id, "test", |_| {
            called.set(true);
            Ok(())
        });
        let elapsed = start.elapsed();
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(result.is_err());
        assert!(!called.get());
        assert!(elapsed < std::time::Duration::from_secs(3));
    }

    #[test]
    fn partial_zoom_never_omits_control_up() {
        let key = WindowsWindowFitBackend::make_key_input;
        let batch = [
            key(VK_CONTROL, false),
            key(VK_OEM_PLUS, false),
            key(VK_OEM_PLUS, true),
            key(VK_CONTROL, true),
        ];
        for prefix in 0..=4 {
            let mut releases = Vec::new();
            let result = dispatch_zoom(&batch, |events| {
                for event in events {
                    let keyboard = unsafe { event.Anonymous.ki };
                    assert_eq!(keyboard.dwExtraInfo, 0x4E4E_4453);
                    if events.len() == 1 {
                        assert_eq!(keyboard.dwFlags, KEYEVENTF_KEYUP);
                        releases.push(keyboard.wVk);
                    }
                }
                if events.len() == 4 { prefix } else { 1 }
            });
            assert_eq!(result.is_ok(), prefix == 4);
            match prefix {
                1 | 3 => assert_eq!(releases, [VK_CONTROL]),
                2 => assert_eq!(releases, [VK_OEM_PLUS, VK_CONTROL]),
                _ => assert!(releases.is_empty()),
            }
        }
    }
}

/// Finding 4.2 回归：模拟 P1 被强杀后 P2 快速重启覆盖 `state_watchdog.json`，
/// P1 的看门狗不得执行急救，也不得删除归属 P2 的守护清单。
#[test]
fn state_watchdog_ignores_and_preserves_newer_pid_manifest() {
    use nndesk_platform::platform::state_watchdog::{
        StateWatchdogManifest, WatchdogGuardReason, run_watchdog_heal_if_owner,
        state_watchdog_manifest_path,
    };
    use std::collections::BTreeSet;

    let tmp = tempfile::tempdir().expect("tempdir");
    let manifest_path = state_watchdog_manifest_path(tmp.path());
    let mut reasons = BTreeSet::new();
    reasons.insert(WatchdogGuardReason::SimulatedGlobalMutationProbe);
    let p2_manifest = StateWatchdogManifest {
        parent_pid: 2002,
        active_reasons: reasons,
    };
    let raw = serde_json::to_vec(&p2_manifest).expect("serialize p2 manifest");
    std::fs::write(&manifest_path, raw).expect("write p2 manifest");

    // 旧代次 P1 看门狗唤醒时必须跳过急救（不写探针标记）并保留 P2 的清单。
    let marker_path = tmp.path().join("state_watchdog_probe_healed.marker");
    assert!(!run_watchdog_heal_if_owner(1001, tmp.path(), None));
    assert!(!marker_path.exists());
    assert!(manifest_path.exists());

    // 当真正归属者 P2 退出时，允许执行急救（写入探针标记）并清理清单。
    assert!(run_watchdog_heal_if_owner(2002, tmp.path(), None));
    assert!(marker_path.exists());
    assert!(!manifest_path.exists());
}

/// Finding 4.4 回归：Windows `atomic_write_secret_file` 在写入敏感内容前应用受保护 DACL。
#[cfg(windows)]
#[test]
fn atomic_write_secret_file_applies_protected_windows_dacl() {
    use nndesk_platform::storage::atomic::atomic_write_secret_file;
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::{
                Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
                DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, PSECURITY_DESCRIPTOR,
                SE_DACL_PROTECTED, SECURITY_DESCRIPTOR_CONTROL,
            },
        },
        core::PCWSTR,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let secret_path = tmp.path().join("vault.key");
    atomic_write_secret_file(&secret_path, b"super-secret-bytes").expect("write secret file");
    assert_eq!(
        std::fs::read(&secret_path).expect("read secret file"),
        b"super-secret-bytes"
    );

    let wide: Vec<u16> = secret_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            &mut sd,
        )
    };
    assert_eq!(status.0, 0, "GetNamedSecurityInfoW failed: {}", status.0);
    let mut control = 0u16;
    let mut revision = 0u32;
    unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }
        .expect("GetSecurityDescriptorControl");
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    let control = SECURITY_DESCRIPTOR_CONTROL(control);
    assert!(
        (control & SE_DACL_PROTECTED) == SE_DACL_PROTECTED,
        "secret file DACL must be protected (no inheritance): {control:?}"
    );
}
