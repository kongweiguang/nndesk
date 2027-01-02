//! NNDesk 应用内签名自更新基础设施能力域。
//!
//! @author kongweiguang

pub mod apply;
pub mod envelope;
pub mod install;
pub mod manifest;
pub mod staging;

#[cfg(windows)]
pub use apply::platform::spawn_windows_powershell_apply_script;
pub use apply::platform::{
    LAST_UPDATE_ERROR_FILE_NAME, extract_inno_install_log_failure_detail,
    render_windows_installer_script_with_ack, take_last_update_failure_notice,
};
#[cfg(windows)]
pub use apply::spawn_windows_installer_helper_for_pid;
pub use apply::{
    apply_extracted_update_and_relaunch, apply_prepared_update_and_relaunch,
    cleanup_stale_update_files, is_install_dir_writable, open_url_in_browser,
    render_windows_installer_script, unix_relaunch_wait_script,
};
pub use envelope::{
    MAX_ENVELOPE_BYTES, MAX_PAYLOAD_BYTES, SignedEnvelopeV1, VerifiedEnvelope,
    parse_and_verify_envelope, verifying_key_from_base64,
};
#[cfg(windows)]
pub use install::acquire_windows_named_mutex;
pub use install::{
    CurrentInstallKind, WINDOWS_INNO_APP_ID, WINDOWS_INNO_APP_MUTEX, WINDOWS_INNO_UNINSTALL_SUBKEY,
    WindowsAppMutexGuard, acquire_windows_installer_app_mutex, decode_windows_registry_dir,
    detect_current_install_kind, detect_linux_install_kind, detect_macos_install_kind,
    detect_windows_install_kind, is_dir_writable, is_linux_system_managed_path,
    resolve_macos_app_bundle_path,
};
pub use manifest::{
    ALLOWED_DOWNLOAD_URL_PREFIX, DEFAULT_MANIFEST_URL, MAX_ARCHIVE_BYTES,
    OFFICIAL_RELEASES_PAGE_URL, UpdateArchiveFormat, UpdateManifestV1, UpdatePlatformAsset,
    VerifiedUpdateRelease, current_platform_key, parse_and_validate_manifest,
};
pub use staging::{
    ExtractedUpdatePayload, PreparedUpdatePayload, build_updater_http_client,
    download_and_verify_archive, extract_and_validate_binaries, fetch_signed_manifest,
    prepare_update_payload,
};
