//! `nndesk-ui` 统一集成测试入口（P7 收敛：41 个独立测试二进制合为 1 个 `it`）。
//!
//! @author kongweiguang

mod support;

#[path = "it/bitrate_hydration.rs"]
mod bitrate_hydration;
#[path = "it/console_modal_focus.rs"]
mod console_modal_focus;
#[path = "it/console_quick_apps_and_files.rs"]
mod console_quick_apps_and_files;
#[path = "it/cross_platform_ui.rs"]
mod cross_platform_ui;
#[path = "it/cursor_presentation.rs"]
mod cursor_presentation;
#[path = "it/device_info_and_sidebar.rs"]
mod device_info_and_sidebar;
#[path = "it/display_resolution_ux.rs"]
mod display_resolution_ux;
#[path = "it/failed_overlay_presentation.rs"]
mod failed_overlay_presentation;
#[path = "it/file_transfer_path_display.rs"]
mod file_transfer_path_display;
#[path = "it/file_transfer_path_input.rs"]
mod file_transfer_path_input;
#[path = "it/fullscreen_hud.rs"]
mod fullscreen_hud;
#[path = "it/i18n_catalog.rs"]
mod i18n_catalog;
#[path = "it/input_gestures.rs"]
mod input_gestures;
#[path = "it/input_mapping.rs"]
mod input_mapping;
#[path = "it/issue27_telemetry_truth.rs"]
mod issue27_telemetry_truth;
#[path = "it/link_diagnostics_and_paste.rs"]
mod link_diagnostics_and_paste;
#[path = "it/p2p_upgrade_hud_and_popover.rs"]
mod p2p_upgrade_hud_and_popover;
#[path = "it/peripheral_drivers_and_voice.rs"]
mod peripheral_drivers_and_voice;
#[path = "it/quality_codec_switch.rs"]
mod quality_codec_switch;
#[path = "it/quick_assist_lan.rs"]
mod quick_assist_lan;
#[path = "it/quick_assist_local_layout.rs"]
mod quick_assist_local_layout;
#[path = "it/quick_assist_local_model.rs"]
mod quick_assist_local_model;
#[path = "it/quick_assist_recent.rs"]
mod quick_assist_recent;
#[path = "it/security_ui_and_registration.rs"]
mod security_ui_and_registration;
#[path = "it/session_capture_policy.rs"]
mod session_capture_policy;
#[path = "it/session_control_center.rs"]
mod session_control_center;
#[path = "it/session_topbar_and_network.rs"]
mod session_topbar_and_network;
#[path = "it/settings_about_and_nav.rs"]
mod settings_about_and_nav;
#[path = "it/settings_host_service_model.rs"]
mod settings_host_service_model;
#[path = "it/settings_hw_codec_model.rs"]
mod settings_hw_codec_model;
#[path = "it/settings_unattended_password.rs"]
mod settings_unattended_password;
#[path = "it/standalone_app_window.rs"]
mod standalone_app_window;
#[path = "it/theme_contrast.rs"]
mod theme_contrast;
#[path = "it/ui_alignment_wave4.rs"]
mod ui_alignment_wave4;
#[path = "it/ui_parity_and_terminal.rs"]
mod ui_parity_and_terminal;
#[path = "it/update_panel_and_titlebar.rs"]
mod update_panel_and_titlebar;
#[path = "it/ux_audit_closed_loop.rs"]
mod ux_audit_closed_loop;
#[path = "it/viewport_geometry.rs"]
mod viewport_geometry;
#[path = "it/waiting_overlay_recovery.rs"]
mod waiting_overlay_recovery;
#[path = "it/wave2_ux_closed_loop.rs"]
mod wave2_ux_closed_loop;
#[path = "it/wave_b2_ui_regressions.rs"]
mod wave_b2_ui_regressions;
#[path = "it/wave_c_device_actions.rs"]
mod wave_c_device_actions;
