//! Thin GUI-free NNDesk update helper binary delegating execution to `kong-updater-apply`.
//!
//! @author kongweiguang

use kong_updater::{InstallScope, ReleaseUrlPolicy};
use kong_updater_apply::{HelperCliConfig, WindowsInnoOptions, run_helper_cli};

const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1";
const ALLOWED_HOST: &str = "github.com";
const ALLOWED_PATH_PREFIX: &str = "/kongweiguang/nndesk/releases/";

/// Entry point invoking `kong_updater_apply::run_helper_cli` with NNDesk's Inno Setup policy.
fn main() {
    let public_key = option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64").unwrap_or_default();
    let inno = WindowsInnoOptions::new(InstallScope::PerMachine)
        .close_applications(true)
        .suppress_msgboxes(true)
        .uninstall_key(UNINSTALL_SUBKEY)
        .expected_version_prefix("nnDesk ");
    let policy = ReleaseUrlPolicy::https_any()
        .with_allowed_hosts([ALLOWED_HOST])
        .with_required_path_prefix(ALLOWED_PATH_PREFIX);
    let config = HelperCliConfig::new("nnDesk", public_key)
        .url_policy(policy)
        .windows_inno(inno);
    std::process::exit(run_helper_cli(&config));
}
