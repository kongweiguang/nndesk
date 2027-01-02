//! NNDesk 应用内签名自更新基础设施能力域：核心验签、限额下载、Inno 诊断解析与平台提权
//! 统一委托 `kong-updater`、`kong-updater-apply` 与 `kong-desktop-platform`。
//!
//! @author kongweiguang

pub mod apply;
pub mod install_kind;
pub mod payload;
pub mod release_manifest;

pub use kong_updater::{
    ApplyResultV2, MAX_ENVELOPE_BYTES, MAX_PAYLOAD_BYTES, SignedEnvelopeV1, VerifiedEnvelope,
    parse_and_verify_envelope, read_apply_result_v2, verifying_key_from_base64,
    write_startup_acknowledgement,
};
pub use kong_updater_apply::{
    HELPER_STARTUP_ACK_FILE, InnoLogFailureKind, LastUpdateReceipt, WindowsInnoOptions,
    await_startup_ack_with_cancel, build_inno_args, cleanup_stale_update_artifacts,
    format_inno_quoted_switch, parse_inno_log_failure, read_inno_log_failure,
    spawn_via_explorer_with_ack, take_last_update_receipt,
};

pub use apply::platform::{
    LAST_UPDATE_ERROR_FILE_NAME, LastUpdateFailure, take_last_update_failure,
    take_last_update_failure_notice,
};
pub use apply::{
    AppliedUpdateFeedback, acknowledge_applied_update_and_collect_feedback,
    apply_extracted_update_and_relaunch, apply_prepared_update_and_relaunch,
    cleanup_stale_update_files, is_install_dir_writable, open_url_in_browser,
    unix_relaunch_wait_script,
};
pub use install_kind::{
    CurrentInstallKind, WINDOWS_INNO_APP_ID, WINDOWS_INNO_APP_MUTEX, WINDOWS_INNO_UNINSTALL_SUBKEY,
    WindowsAppMutexGuard, acquire_windows_installer_app_mutex, detect_current_install_kind,
    detect_linux_install_kind, detect_macos_install_kind, detect_windows_install_kind,
    is_dir_writable, is_linux_system_managed_path, resolve_macos_app_bundle_path,
};
pub use payload::{
    ExtractedUpdatePayload, PreparedUpdatePayload, build_updater_transport,
    download_and_verify_archive, extract_and_validate_binaries, fetch_signed_manifest,
    prepare_update_payload, stage_update_archive,
};
pub use release_manifest::{
    ALLOWED_DOWNLOAD_URL_PREFIX, DEFAULT_MANIFEST_URL, MAX_ARCHIVE_BYTES,
    OFFICIAL_RELEASES_PAGE_URL, UpdateArchiveFormat, UpdateManifestV1, UpdatePlatformAsset,
    VerifiedUpdateRelease, current_platform_key, parse_and_validate_manifest,
};
