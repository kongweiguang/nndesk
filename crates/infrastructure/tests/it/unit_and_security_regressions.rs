//! 迁移自原 `tests/unit/*` 的白盒回归测试 + 本轮预审计安全边界（#19.1–#19.3）与黄金 `settings.toml` 兼容测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_application::ports::{
    storage::{AppSettings, LanguagePreference, SettingsStore, ThemePreference},
    transport::RelayPolicy,
};
use nndesk_infrastructure::{
    SettingsRecoveryState, TomlSettingsStore,
    platform::{
        clipboard_codec::{ClipboardChunkAssembler, ClipboardImageChunk},
        privacy_curtain_artwork::{
            rasterize_aa_rounded_rect_bgra, rasterize_radial_glow_bgra,
        },
        virtual_file_source::{
            VirtualFileChunkSource, VirtualFileError,
            promise_cache::{PasteboardPromiseStageCache, PasteboardPromiseTreeEntry},
        },
    },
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

    use nndesk_infrastructure::{
        InfraError,
        platform::win_window_fit::{
            WindowsWindowFitBackend, dispatch_zoom, guarded_window_operation,
        },
    };
    use windows::{
        Win32::UI::{
            Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, VK_CONTROL, VK_OEM_PLUS},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
            },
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
