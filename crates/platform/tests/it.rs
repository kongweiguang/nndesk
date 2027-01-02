//! `nndesk-platform` 统一集成测试入口（P7：将原 56 个独立测试二进制收敛为单一 `it` 产物）。
//! 说明：
//! - `headless_ccd_and_watchdog` 需在 `libtest` 之前拦截原始 `--state-watchdog` 参数以验证真实强杀自愈，故保留独立 `harness = false` 目标；
//! - `win_session_desktop_attach` 断言进程级 `GetProcessHandleCount`，需独立进程避免并发测试线程干扰计数。
//!
//! @author kongweiguang

mod ole_async_support;

mod it {
    mod account_device_sync;
    mod apps_catalog_v2;
    mod audit_hardening_regression;
    mod bidir_clip_file_poll_storm;
    mod clipboard_files_probe;
    mod clipboard_loop;
    mod clipboard_privacy_cache;
    mod clipboard_v2_antiloop;
    #[cfg(feature = "desktop")]
    mod clipboard_virtual_sequence_isolation;
    mod display_mode_sort_and_vdd;
    mod host_audio_mute;
    #[cfg(feature = "desktop")]
    mod linux_clipboard_files;
    mod mac_linux_platform;
    #[cfg(target_os = "macos")]
    mod mac_pasteboard_concurrency;
    mod mtt_vdd_lifecycle;
    mod mtt_vdd_startup_and_controller;
    mod mtt_vdd_xml_and_setup;
    mod nat_discovery_v2;
    mod ole_async_and_bidir_clip;
    mod physical_dpi_recovery;
    mod physical_input_lock_owner;
    mod platform_factories;
    mod privacy_curtain_artwork;
    mod privacy_curtain_lifecycle;
    mod pty_and_clipboard_large;
    mod server_api_v3;
    mod settings_revision;
    mod sqlite_dual_apps;
    mod sqlite_repo;
    mod sqlite_schema_and_migration;
    mod support;
    mod unit_and_security_regressions;
    mod unsupported_platform_adapter;
    mod updater;
    mod vault_roundtrip;
    mod viewport_handoff_shared_path;
    mod viewport_ledger;
    mod virtual_display_ccd_attach;
    mod virtual_display_in_place_resize;
    mod virtual_display_manager;
    mod virtual_display_privacy_concurrency;
    mod virtual_display_probe;
    mod virtual_display_ranking;
    mod virtual_file_drop;
    mod win_audio_and_privacy_emergency;
    mod win_audio_mute;
    mod win_host_service_ipc;
    mod win_idd_and_dpi_linkage;
    mod win_interactive_launch;
    mod win_power_control;
    mod win_privacy_display_apps;
    mod win_service_lifecycle;
    #[cfg(feature = "desktop")]
    mod win_service_setup_diagnostics;
    #[cfg(feature = "desktop")]
    mod win_window_discovery;
    #[cfg(all(windows, feature = "desktop"))]
    mod windows_catalog_icons;
    mod windows_updater_uac;
    mod wol_packet;
}
