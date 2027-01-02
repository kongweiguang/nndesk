//! `nndesk-desktop` 涓绘帶绔?瀹㈡埛绔粺涓€闆嗘垚娴嬭瘯鍏ュ彛锛圥7锛?7 涓潪瀹夸富娴嬭瘯浜岃繘鍒舵敹鏁涗负 1 涓級銆?//!
//! @author kongweiguang

#[path = "../common/mod.rs"]
mod common;

/// 隐私屏资源为进程级全局单例；跨模块（端到端 ACK 闭环与宿主断线守卫）共用同一锁串行化。
pub(crate) static PRIVACY_GLOBAL_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// 键盘钩子注册表与 `hook_processing_required()` 为进程级全局状态；跨模块共用同一锁串行化。
pub(crate) static HOOK_REGISTRY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

mod account_session_generation_and_nat_hints;
mod app_edit_wait;
mod bidir_virtual_clip_wiring;
mod capslock_capture;
mod cli_launch_mode;
mod clipboard_sync_regression;
mod config_root_file_guard;
mod custom_relay_cap_settings;
mod desktop_device_hygiene;
mod desktop_parity_closure;
mod device_naming_and_drop_target;
mod diagnostics_virtual_display_error;
mod driver_prefs_persistence;
mod e2e_loopback;
mod hardware_codec_status;
mod headless_display_and_watchdog;
mod host_cursor_integration;
mod host_security_and_reclaim;
mod host_takeover_flow;
mod hw_encoder_capability_gate;
mod lan_advertising_policy;
mod lan_latency_and_uipi;
mod local_self_network_info;
mod m1_m2_desktop_closure;
mod m1_m4_transfer_and_routing;
mod mobile_controller_trust_and_tools;
mod mouse_coalescer_and_display_fallback;
mod p2p_oob_upgrade_closure;
mod peer_credentials_vault;
#[cfg(windows)]
mod physical_input_recovery_push;
mod plane0_nonblocking_isolation;
mod privacy_screen_ack_roundtrip;
mod remote_elevation_service_switch;
mod same_account_takeover_bridge;
mod server_authoritative_sync;
mod server_sync_and_port_forward;
#[cfg(windows)]
mod service_config_transactions;
#[cfg(windows)]
mod service_convergence;
mod service_delegation;
#[cfg(windows)]
mod service_identity_rework;
mod session_device_prefs_tests;
mod session_window_bounds;
#[allow(clippy::await_holding_lock)]
mod settings_save_serialization;
mod single_instance;
mod standalone_catalog_permission;
mod standalone_host;
mod standalone_viewer_policy;
mod standalone_viewer_routing;
mod unattended_password_transaction;
mod unified_keyboard_capture;
mod update_manager_lifecycle;
mod viewer_and_bridge_lifecycle;
mod viewer_clock_sync;
mod viewer_cursor_lifecycle;
mod viewer_force_relay_fallback;
mod viewer_snapshot_ordering;
mod viewer_virtual_files_cancel_race;
mod viewer_wire_seq_isolation;
mod virtual_files_and_host_ext;
mod voice_and_driver_bridge;
mod wave2_audit_closure;
mod wave2a_cross_platform_wiring;
mod wave3_production_fixes;
mod wave3a_host_and_hooks;
mod wave3b_viewer_and_transfer;
mod wave6b_closure;
mod wave7b_wiring;
mod wave8b_relay_qad_and_auto_switch;
#[cfg(windows)]
mod win_key_message;
mod win_taskbar_identity;
