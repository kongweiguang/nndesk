//! Wave-3A 桌面内嵌被控端与 Windows 系统钩子单元测试：
//! 1. 验证 `classify_system_hook_key` 精确拦截系统组合键并严格放行 NNDesk 本地保留快捷键；
//! 2. 验证 `host_fs_browser` 目录遍历防穿越校验、真实目录枚举排序与安全建目录；
//! 3. 验证 `HostPowerSessionGuard` 脏标记选择性恢复、会前静音恢复及 `SetRestoreHostAudio` 开关；
//! 4. 验证 `host_file_transfer_io::resolve_upload_target_path` 指定目录落盘与穿越拦截。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use nndesk_application::{
    AppError,
    ports::system::{HostPlatformCapabilities, HostPowerControlPort, RemotePowerAction},
};
use nndesk_desktop::{
    host_control::HostPowerSessionGuard,
    host_file_transfer_io::resolve_upload_target_path,
    host_fs_browser::{create_directory_blocking, list_directory_blocking, list_roots_blocking},
    win_cursor_lock::new_pointer_lock_handle,
    win_key_hook::{
        HookPhysicalModifiers, build_hook_modifiers, build_non_modifier_release_events,
        classify_system_hook_key, register_session_keyboard_hook, resolve_intercepted_hook_events,
    },
    win_window_ops::scale_mini_window_size_for_dpi,
};
use nndesk_domain::{PrivacyScreenMode, SessionId};
use nndesk_protocol::{
    FileBrowserFrame, KeyState, ModifierFlags, ReliableInputEvent, RemoteFsEntryKind,
};
use tempfile::TempDir;

/// 记录全部系统控制恢复调用次数的测试替身，用于精确验证 `HostPowerSessionGuard` 脏标记逻辑。
#[derive(Default)]
struct RecordingPowerPort {
    unlock_input_calls: AtomicUsize,
    privacy_mode_calls: Mutex<Vec<PrivacyScreenMode>>,
    mute_calls: Mutex<Vec<bool>>,
    restore_audio_calls: AtomicUsize,
    restore_display_calls: AtomicUsize,
}

impl HostPowerControlPort for RecordingPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(mode);
        Ok(())
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        if !locked {
            self.unlock_input_calls.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(muted);
        Ok(())
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.restore_audio_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        self.restore_display_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 验证低级键盘钩子分类函数对系统热键的拦截映射与对 NNDesk 本地保留热键的严格放行。
#[test]
fn classify_system_hook_key_intercepts_os_combos_and_preserves_local_shortcuts() {
    // 1. 系统级热键必须被拦截并映射为正确 HID Usage ID。
    assert_eq!(
        classify_system_hook_key(0x5B, false, false, false),
        Some(0xE3)
    ); // LWin
    assert_eq!(
        classify_system_hook_key(0x5C, false, false, false),
        Some(0xE7)
    ); // RWin
    assert_eq!(
        classify_system_hook_key(0x09, false, true, false),
        Some(0x2B)
    ); // Alt+Tab
    assert_eq!(
        classify_system_hook_key(0x09, false, true, true),
        Some(0x2B)
    ); // Alt+Shift+Tab
    assert_eq!(
        classify_system_hook_key(0x1B, false, true, false),
        Some(0x29)
    ); // Alt+Esc
    assert_eq!(
        classify_system_hook_key(0x1B, true, false, false),
        Some(0x29)
    ); // Ctrl+Esc
    assert_eq!(
        classify_system_hook_key(0x1B, true, false, true),
        Some(0x29)
    ); // Ctrl+Shift+Esc
    assert_eq!(
        classify_system_hook_key(0x73, false, true, false),
        Some(0x3D)
    ); // Alt+F4
    assert_eq!(
        classify_system_hook_key(0x2C, false, false, false),
        Some(0x46)
    ); // PrintScreen

    // 2. NNDesk 本地保留控制快捷键（Ctrl+Alt+<Key>）必须返回 None 交由 GPUI 处理。
    let local_reserved = [
        0x46, // F
        0x4D, // M
        0x47, // G
        0x48, // H
        0x25, // Left
        0x27, // Right
        0x55, // U
        0x23, // End
        0x2E, // Delete
        0x08, // Backspace
        0xDB, // [
        0xDD, // ]
    ];
    for vk in local_reserved {
        assert_eq!(
            classify_system_hook_key(vk, true, true, false),
            None,
            "Ctrl+Alt+0x{vk:02X} 必须放行给 NNDesk 本地快捷键"
        );
    }

    // 3. 普通按键与非系统修饰组合必须放行。
    assert_eq!(classify_system_hook_key(0x09, false, false, false), None); // plain Tab
    assert_eq!(classify_system_hook_key(0x1B, false, false, false), None); // plain Esc
    assert_eq!(classify_system_hook_key(0x73, false, false, false), None); // plain F4
    assert_eq!(classify_system_hook_key(0x43, true, false, false), None); // Ctrl+C
    assert_eq!(classify_system_hook_key(0x41, false, true, false), None); // Alt+A
}

/// 验证钩子句柄与指针锁句柄的注册、状态更新与 Drop 生命周期安全无 panic。
#[test]
fn hook_and_pointer_lock_handles_lifecycle_is_safe() {
    let hook = register_session_keyboard_hook(SessionId::new(), Arc::new(|_| {}));
    hook.update_state(true, true);
    hook.update_state(false, true);
    drop(hook);

    let lock = new_pointer_lock_handle();
    lock.set_active(false);
    drop(lock);
}

/// 验证远端文件浏览器拒绝路径穿越并正确执行目录创建与“目录优先+字典序”列表。
#[test]
fn host_fs_browser_rejects_traversal_and_lists_sorted_entries() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path();

    // 1. 拒绝含 `..` 路径穿越的目录列表与建目录请求。
    let traversal_list = list_directory_blocking(&format!("{}\\..\\secret", root.display()));
    match traversal_list {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(entries.is_empty());
            assert!(error.is_some(), "包含 .. 的目录枚举必须返回明确错误");
        }
        other => panic!("期望 DirListing 错误帧，收到 {other:?}"),
    }

    for bad_name in ["..", "../escape", "sub/dir", "CON", "evil:ads", "trail."] {
        match create_directory_blocking(&root.to_string_lossy(), bad_name) {
            FileBrowserFrame::OpResult { ok, error, .. } => {
                assert!(!ok && error.is_some(), "非法目录名 {bad_name} 必须被拒绝");
            }
            other => panic!("期望 OpResult 拒绝帧，收到 {other:?}"),
        }
    }

    // 2. 正常新建目录与文件后验证排序规则（目录优先于普通文件，同类按名称不区分大小写排序）。
    match create_directory_blocking(&root.to_string_lossy(), "zeta_dir") {
        FileBrowserFrame::OpResult { ok, error, .. } => {
            assert!(ok && error.is_none(), "正常目录名创建应成功");
        }
        other => panic!("期望 OpResult 成功帧，收到 {other:?}"),
    }
    std::fs::create_dir(root.join("AlphaDir")).expect("mkdir alpha");
    std::fs::write(root.join("b.txt"), b"hello").expect("write b");
    std::fs::write(root.join("a.txt"), b"hi").expect("write a");

    match list_directory_blocking(&root.to_string_lossy()) {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(error.is_none());
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, vec!["AlphaDir", "zeta_dir", "a.txt", "b.txt"]);
            assert_eq!(entries[0].kind, RemoteFsEntryKind::Directory);
            assert_eq!(entries[1].kind, RemoteFsEntryKind::Directory);
            assert_eq!(entries[2].kind, RemoteFsEntryKind::File);
            assert_eq!(entries[2].size_bytes, 2);
            assert_eq!(entries[3].size_bytes, 5);
        }
        other => panic!("期望 DirListing 成功帧，收到 {other:?}"),
    }

    // 3. 根目录枚举应至少返回本机盘符或系统根目录。
    match list_roots_blocking() {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(error.is_none());
            assert!(!entries.is_empty(), "list_roots_blocking 应返回可用根目录");
        }
        other => panic!("期望 DirListing 根列表，收到 {other:?}"),
    }
}

/// 验证 `HostPowerSessionGuard` 严格按脏标记选择性恢复、尊重会前静音恢复及 `SetRestoreHostAudio` 开关。
#[test]
fn host_power_session_guard_restores_only_dirty_flags_and_respects_audio_policy() {
    // 1. 干净会话断开时严禁调用任何 OS 恢复接口。
    let port_clean = Arc::new(RecordingPowerPort::default());
    let guard_clean =
        HostPowerSessionGuard::new(Arc::clone(&port_clean) as Arc<dyn HostPowerControlPort>);
    assert!(!guard_clean.has_pending_restore());
    guard_clean.restore_safe_defaults();
    assert_eq!(port_clean.unlock_input_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port_clean.restore_audio_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port_clean.restore_display_calls.load(Ordering::SeqCst), 0);
    assert!(
        port_clean
            .privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );

    // 2. 触碰过隐私屏、输入锁、宿主机静音与分辨率时，仅恢复脏项且使用 `restore_host_audio_state()`；重复调用幂等。
    let port_dirty = Arc::new(RecordingPowerPort::default());
    let guard_dirty =
        HostPowerSessionGuard::new(Arc::clone(&port_dirty) as Arc<dyn HostPowerControlPort>);
    guard_dirty.mark_privacy_screen(true);
    guard_dirty.mark_input_locked(true);
    guard_dirty.mark_host_muted(true);
    guard_dirty.mark_display_mode_modified(true);
    assert!(guard_dirty.has_pending_restore());

    guard_dirty.restore_safe_defaults();
    guard_dirty.restore_safe_defaults(); // 幂等重入校验
    assert!(!guard_dirty.has_pending_restore());
    assert_eq!(port_dirty.unlock_input_calls.load(Ordering::SeqCst), 1);
    assert_eq!(port_dirty.restore_audio_calls.load(Ordering::SeqCst), 1);
    assert_eq!(port_dirty.restore_display_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *port_dirty
            .privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
        vec![PrivacyScreenMode::Off]
    );
    assert!(
        port_dirty
            .mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "恢复宿主机音频必须调用 restore_host_audio_state，而非硬编码 set_host_audio_muted(false)"
    );

    // 3. 当用户关闭 `restore_host_audio_on_disconnect` 时，断开会话不得恢复宿主音频静音状态。
    let port_keep_mute = Arc::new(RecordingPowerPort::default());
    let guard_keep =
        HostPowerSessionGuard::new(Arc::clone(&port_keep_mute) as Arc<dyn HostPowerControlPort>);
    guard_keep.mark_host_muted(true);
    guard_keep.set_restore_host_audio_on_disconnect(false);
    assert!(!guard_keep.has_pending_restore());
    guard_keep.restore_safe_defaults();
    assert_eq!(port_keep_mute.restore_audio_calls.load(Ordering::SeqCst), 0);

    // 4. `RestoreDisplays` 路径显式调用 `restore_display_settings_now()` 时必须立即还原物理分辨率/DPI 并清空脏位。
    let port_restore_now = Arc::new(RecordingPowerPort::default());
    let guard_restore_now =
        HostPowerSessionGuard::new(Arc::clone(&port_restore_now) as Arc<dyn HostPowerControlPort>);
    guard_restore_now.mark_display_mode_modified(true);
    assert!(guard_restore_now.has_pending_restore());
    guard_restore_now
        .restore_display_settings_now()
        .expect("restore_display_settings_now should succeed");
    assert_eq!(
        port_restore_now
            .restore_display_calls
            .load(Ordering::SeqCst),
        1
    );
    assert!(
        !guard_restore_now.has_pending_restore(),
        "立即恢复显示设置后应清除 display_mode_modified 脏标记"
    );
    guard_restore_now.restore_safe_defaults();
    assert_eq!(
        port_restore_now
            .restore_display_calls
            .load(Ordering::SeqCst),
        1,
        "后续断开清理不得重复还原已恢复的显示设置"
    );
}

/// 验证钩子停用或销毁前生成的补偿释放事件仅包含非修饰键（Tab/Esc/F4/PrintScreen）并过滤 Win 等修饰键。
#[test]
fn win_key_hook_builds_release_events_for_held_non_modifier_keys_only() {
    let held = [
        (0x5B, 0xE3), // LWin (modifier -> filtered)
        (0x5C, 0xE7), // RWin (modifier -> filtered)
        (0x09, 0x2B), // Tab
        (0x1B, 0x29), // Esc
        (0x73, 0x3D), // F4
        (0x2C, 0x46), // PrintScreen
    ];
    let events = build_non_modifier_release_events(&held);
    let expected: Vec<ReliableInputEvent> = [0x2B, 0x29, 0x3D, 0x46]
        .into_iter()
        .map(|hid| ReliableInputEvent::Key {
            scancode: 0,
            hid_usage: Some(hid),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
        .collect();
    assert_eq!(events, expected);
}

/// 验证上传目标路径解析尊重显式目标目录并拦截含 `..` 的路径穿越。
#[test]
fn resolve_upload_target_path_respects_explicit_dir_and_blocks_traversal() {
    let temp = TempDir::new().expect("temp dir");
    let default_dir = temp.path().join("default");
    let custom_dir = temp.path().join("custom_target");
    std::fs::create_dir_all(&default_dir).expect("mkdir default");
    std::fs::create_dir_all(&custom_dir).expect("mkdir custom");

    let (dir, file) =
        resolve_upload_target_path(&custom_dir.to_string_lossy(), "report.pdf", &default_dir)
            .expect("explicit target dir");
    assert_eq!(dir, custom_dir);
    assert_eq!(file, custom_dir.join("report.pdf"));

    let (fallback_dir, fallback_file) =
        resolve_upload_target_path("/incoming/report.pdf", "report.pdf", &default_dir)
            .expect("legacy incoming fallback");
    assert_eq!(fallback_dir, default_dir);
    assert_eq!(fallback_file, default_dir.join("report.pdf"));

    assert!(
        resolve_upload_target_path("../escape/report.pdf", "report.pdf", &default_dir).is_err(),
        "含 .. 的上传路径必须被拒绝"
    );
}

/// 回归测试：未由本钩子吞掉 `KeyDown` 的任何 `KeyUp`（如在 NNDesk 外按下 `Win` 后切入释放）绝不能被吞掉，
/// 同时校验被吞 `LWin` 时的 `META` 修饰位保留，以及 `Alt+Tab`/`Alt+F4`/`Alt+Esc`/`Ctrl+Esc` 前置修饰保序。
#[test]
fn win_key_hook_never_swallows_untracked_key_up_and_preserves_meta_and_combo_order() {
    let mut intercepted_down: HashMap<u32, u16> = HashMap::new();

    // 1. 外部按下、切入 NNDesk 后抬起的系统键 KeyUp 严禁被吞掉（返回 None）。
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x5B,
            0x5B,
            false,
            HookPhysicalModifiers::default(),
        ),
        None,
        "未拦截 KeyDown 的 LWin KeyUp 绝不能被吞掉，否则会导致本机 Win 键卡死"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x09,
            0x0F,
            false,
            HookPhysicalModifiers {
                alt: true,
                ..Default::default()
            },
        ),
        None,
        "未拦截 KeyDown 的 Alt+Tab KeyUp 绝不能被吞掉"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x73,
            0x3E,
            false,
            HookPhysicalModifiers {
                alt: true,
                ..Default::default()
            },
        ),
        None,
        "未拦截 KeyDown 的 Alt+F4 KeyUp 绝不能被吞掉"
    );
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x2C,
            0x37,
            false,
            HookPhysicalModifiers::default(),
        ),
        None,
        "未拦截 KeyDown 的 PrintScreen KeyUp 绝不能被吞掉"
    );

    // 2. 在 NNDesk 内按下的 LWin 被记录后，即使物理查询 `lwin=false`，后续按键仍必须携带 META 修饰位。
    let lwin_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x5B,
        0x5B,
        true,
        HookPhysicalModifiers::default(),
    )
    .expect("LWin KeyDown must be intercepted");
    assert_eq!(lwin_down.len(), 1);
    assert!(intercepted_down.contains_key(&0x5B));
    let mods_with_swallowed_lwin = build_hook_modifiers(
        0x2C,
        true,
        HookPhysicalModifiers::default(),
        &intercepted_down,
    );
    assert!(
        mods_with_swallowed_lwin.contains(ModifierFlags::META),
        "LWin 被低级钩子吞掉后，intercepted_down 仍必须补齐 META 修饰位"
    );

    // 匹配的一次 LWin KeyUp 被正常拦截并移除，二次重复 KeyUp 不再拦截。
    let lwin_up = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x5B,
        0x5B,
        false,
        HookPhysicalModifiers::default(),
    )
    .expect("matching LWin KeyUp must be intercepted");
    assert_eq!(lwin_up.len(), 1);
    assert!(matches!(
        lwin_up[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE3),
            state: KeyState::Released,
            modifiers,
            ..
        } if !modifiers.contains(ModifierFlags::META)
    ));
    assert_eq!(
        resolve_intercepted_hook_events(
            &mut intercepted_down,
            0x5B,
            0x5B,
            false,
            HookPhysicalModifiers::default(),
        ),
        None
    );

    // 3. Alt+Tab / Alt+F4 / Alt+Esc / Ctrl+Esc 按下时必须在目标键之前同步前置 LAlt(0xE2) / LCtrl(0xE0) Pressed。
    let alt_tab_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x09,
        0x0F,
        true,
        HookPhysicalModifiers {
            alt: true,
            ..Default::default()
        },
    )
    .expect("Alt+Tab KeyDown must be intercepted");
    assert_eq!(alt_tab_down.len(), 2);
    assert!(matches!(
        alt_tab_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE2),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert!(matches!(
        alt_tab_down[1],
        ReliableInputEvent::Key {
            hid_usage: Some(0x2B),
            state: KeyState::Pressed,
            ..
        }
    ));
    let alt_tab_up = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x09,
        0x0F,
        false,
        HookPhysicalModifiers {
            alt: true,
            ..Default::default()
        },
    )
    .expect("matching Tab KeyUp must be intercepted");
    assert_eq!(alt_tab_up.len(), 1);
    assert!(matches!(
        alt_tab_up[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0x2B),
            state: KeyState::Released,
            ..
        }
    ));

    let ctrl_esc_down = resolve_intercepted_hook_events(
        &mut intercepted_down,
        0x1B,
        0x01,
        true,
        HookPhysicalModifiers {
            ctrl: true,
            ..Default::default()
        },
    )
    .expect("Ctrl+Esc KeyDown must be intercepted");
    assert_eq!(ctrl_esc_down.len(), 2);
    assert!(matches!(
        ctrl_esc_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(0xE0),
            state: KeyState::Pressed,
            ..
        }
    ));
    assert!(matches!(
        ctrl_esc_down[1],
        ReliableInputEvent::Key {
            hid_usage: Some(0x29),
            state: KeyState::Pressed,
            ..
        }
    ));
}

/// 验证迷你窗物理像素尺寸在标准 DPI、高分屏（125%/150%/200%）及 DPI 查询回退（0）下按 520×340 基准准确缩放。
#[test]
fn mini_window_dpi_scaling_matches_standard_and_hidpi_factors() {
    assert_eq!(scale_mini_window_size_for_dpi(0), (520, 340));
    assert_eq!(scale_mini_window_size_for_dpi(96), (520, 340));
    assert_eq!(scale_mini_window_size_for_dpi(120), (650, 425));
    assert_eq!(scale_mini_window_size_for_dpi(144), (780, 510));
    assert_eq!(scale_mini_window_size_for_dpi(192), (1040, 680));
}
