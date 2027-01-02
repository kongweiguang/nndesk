//! NNDesk 桌面端可执行入口，委托给 `nndesk_desktop::run()` 完成全链路组合与事件循环。
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

/// 启动 NNDesk 桌面客户端与内置 P2P 被控端组合根；首行依次接入状态自愈看门狗与跨进程硬件编解码
/// 隔离探针早退入口，随后幂等锁定 `PerMonitorV2` DPI 感知并解析 CLI 启动参数。
fn main() {
    nndesk_platform::run_state_watchdog_and_exit_if_matched();
    nndesk_media::run_codec_probe_child_and_exit_if_matched();
    nndesk_platform::enable_per_monitor_dpi_awareness();

    let os_locale = nndesk_desktop::runtime::detect_system_locale_tag();
    nndesk_ui::i18n::init_system_locale(os_locale.as_deref());
    nndesk_ui::i18n::apply_language_preference(
        nndesk_session_core::ports::storage::LanguagePreference::System,
    );

    let args: Vec<String> = std::env::args().skip(1).collect();
    match nndesk_desktop::parse_cli_args(&args) {
        nndesk_desktop::CliAction::PrintVersion => {
            println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
        }
        nndesk_desktop::CliAction::PrintHelp => {
            println!(
                "{}",
                nndesk_desktop::format_cli_help(env!("CARGO_PKG_VERSION"))
            );
        }
        nndesk_desktop::CliAction::Run {
            launch_mode,
            disable_hw_codec,
        } => {
            if disable_hw_codec {
                nndesk_media::set_hardware_codec_disabled_by_cli(true);
            }
            nndesk_desktop::run_with_launch_mode(launch_mode);
        }
    }
}
