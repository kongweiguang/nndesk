//! `nndesk-host` 统一集成测试入口：将原 26 个顶层集成测试二进制合并为单一二进制，
//! 降低链接开销并通过进程级共享锁串行化修改 `nndesk_media` 全局硬编护盾状态的套件。
//!
//! @author kongweiguang

use std::sync::LazyLock;

/// 同进程内所有读写 `nndesk_media` 全局硬件编码护盾状态的测试套件共用同一把互斥锁，
/// 防止合并为单一二进制后原本跨进程隔离的用例并发踩踏全局状态。
pub(crate) static CODEC_GUARD_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

mod cli_and_service_config;
mod config_root_file_guard;
mod control_ipc_bridge;
mod display_mode_super_screen_fallback;
mod drop_target_path;
mod fs_browser_service_roots;
mod hardware_codec_recovery;
mod headless_clipboard_and_cleanup;
mod headless_display_and_watchdog;
mod headless_runtime_e2e;
mod headless_takeover_flow;
mod headless_vclip_bridge;
mod host_capabilities_and_diag;
mod host_cursor_contract;
mod hw_encoder_reject_no_gpu;
mod issue24_fatal_host_exit;
mod lan_advertising_policy;
mod m5_session0_terminal_security;
mod nat_discovery_stun_only;
mod session0_supervisor;
mod standalone_clipboard_gate;
mod standalone_host;
mod voice_and_driver_ops;
mod wave1_control_and_files;
mod wave1a_host_gaps;
mod wave2_codec_and_subordinate;
