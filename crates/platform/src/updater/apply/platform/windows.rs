//! Windows 更新交接薄封装：彻底淘汰 PowerShell PID 脚本，改由独立无界面
//! `nndesk-update-helper.exe`（`kong-updater-apply`）执行提权安装与结果回写。
//!
//! 根治说明（Bug #16）：失败回显返回结构化 [`LastUpdateFailure`]（含 [`InnoLogFailureKind`]），
//! 平台层不嵌入产品中文指导文案，文案统一交由上层 `nndesk-ui` / `kong-i18n` 渲染。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use kong_updater_apply::{InnoLogFailureKind, read_inno_log_failure};

/// Windows 升级执行器写出的单次失败提示文件名。
pub const LAST_UPDATE_ERROR_FILE_NAME: &str = "last-update-error.txt";

/// 结构化的上次更新失败记录，便于上层 UI 按活跃语言本地化呈现。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LastUpdateFailure {
    /// 安装日志命中明确的结构化失败分类（管理员权限不足 / 弹窗 / 异常）。
    InnoLog(InnoLogFailureKind),
    /// 通用文本提示（如 `last-update-error.txt` 或结构化 `receipt` 摘要）。
    Message(String),
}

/// 读取并一次性消费上次更新留下的失败记录，优先返回结构化 [`InnoLogFailureKind`]。
pub fn take_last_update_failure(updates_root: &Path) -> Option<LastUpdateFailure> {
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let meta = fs::symlink_metadata(&notice_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 {
        let _ = fs::remove_file(&notice_path);
        return None;
    }
    let raw = fs::read_to_string(&notice_path).ok();
    let _ = fs::remove_file(&notice_path);
    let cleaned = raw.as_deref()?.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return None;
    }
    if let Some(kind) = read_inno_log_failure(&updates_root.join("last-install.log")) {
        return Some(LastUpdateFailure::InnoLog(kind));
    }
    Some(LastUpdateFailure::Message(cleaned.to_owned()))
}

/// 向后兼容纯文本单次失败读取入口（无硬编码中文产品引导）。
pub fn take_last_update_failure_notice(updates_root: &Path) -> Option<String> {
    take_last_update_failure(updates_root).map(|failure| match failure {
        LastUpdateFailure::InnoLog(InnoLogFailureKind::AdminPrivilegeRequired) => {
            "admin privilege required".to_owned()
        }
        LastUpdateFailure::InnoLog(InnoLogFailureKind::MessageBox(detail))
        | LastUpdateFailure::InnoLog(InnoLogFailureKind::Exception(detail))
        | LastUpdateFailure::Message(detail) => detail,
    })
}

/// 写出 `ApplyPlanV2` 与签名信封并拉起同目录 `nndesk-update-helper.exe --apply-plan <path>`。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_windows_update_helper(
    target_version: &str,
    installer_path: &Path,
    staging_dir: &Path,
    signed_envelope: &[u8],
    artifact_url: &str,
    artifact_size: u64,
    artifact_sha256: &str,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), crate::error::InfraError> {
    use std::process::Command;

    use kong_desktop_platform::{WindowsElevationState, current_process_elevation_state};
    use kong_updater::{ApplyPlanV2, InstallScope, write_apply_plan_v2};
    use kong_updater_apply::{
        EXPLORER_STARTUP_ACK_TIMEOUT, HELPER_STARTUP_ACK_FILE, spawn_via_explorer_with_ack,
    };
    use uuid::Uuid;

    use crate::error::InfraError;

    let helper_exe = current_exe
        .parent()
        .ok_or_else(|| InfraError::Update {
            reason: "current executable has no parent directory".to_owned(),
        })?
        .join("nndesk-update-helper.exe");
    if !helper_exe.is_file() {
        return Err(InfraError::Update {
            reason: format!("update helper binary not found: {}", helper_exe.display()),
        });
    }

    let tx_id = format!("nndesk-{}", Uuid::new_v4().simple());
    let version_dir = updates_root
        .join("apply")
        .join(format!("v{target_version}"));
    let tx_dir = version_dir
        .join(ApplyPlanV2::TRANSACTIONS_DIR_NAME)
        .join(&tx_id);
    fs::create_dir_all(&tx_dir)
        .map_err(|error| InfraError::storage_io("create_update_tx_dir", error))?;

    let envelope_path = tx_dir.join(ApplyPlanV2::SIGNED_ENVELOPE_FILE_NAME);
    fs::write(&envelope_path, signed_envelope)
        .map_err(|error| InfraError::storage_io("write_update_envelope", error))?;
    let ready_artifact = tx_dir.join(ApplyPlanV2::ARTIFACT_FILE_NAME);
    fs::copy(installer_path, &ready_artifact)
        .map_err(|error| InfraError::storage_io("stage_update_artifact_ready", error))?;

    let expected_install_root = target_install_dir
        .map(Path::to_path_buf)
        .or_else(|| current_exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| staging_dir.to_path_buf());
    let plan_path = tx_dir.join(ApplyPlanV2::PLAN_FILE_NAME);
    let plan = ApplyPlanV2::builder(&tx_id, &version_dir, current_exe)
        .versions(env!("CARGO_PKG_VERSION"), target_version)
        .install_scope(InstallScope::PerMachine)
        .artifact_metadata(
            artifact_url,
            artifact_size,
            artifact_sha256,
            "windows-setup-exe",
        )
        .expected_install_root(expected_install_root)
        .relaunch_path(current_exe)
        .build();
    write_apply_plan_v2(&plan_path, &plan).map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })?;

    let args = format!("--apply-plan \"{}\"", plan_path.display());
    let elevation =
        current_process_elevation_state().unwrap_or(WindowsElevationState::StandardUser);
    match elevation {
        WindowsElevationState::RestrictedElevatedToken => {
            let ack_path = tx_dir.join(HELPER_STARTUP_ACK_FILE);
            spawn_via_explorer_with_ack(
                &helper_exe,
                &args,
                Some(updates_root),
                &ack_path,
                EXPLORER_STARTUP_ACK_TIMEOUT,
            )
            .map_err(|error| InfraError::Update {
                reason: error.to_string(),
            })
        }
        WindowsElevationState::RealAdmin => {
            let ack_path = tx_dir.join(HELPER_STARTUP_ACK_FILE);
            if spawn_via_explorer_with_ack(
                &helper_exe,
                &args,
                Some(updates_root),
                &ack_path,
                EXPLORER_STARTUP_ACK_TIMEOUT,
            )
            .is_ok()
            {
                return Ok(());
            }
            Command::new(&helper_exe)
                .current_dir(updates_root)
                .args(["--apply-plan"])
                .arg(&plan_path)
                .spawn()
                .map(|_| ())
                .map_err(|error| InfraError::Update {
                    reason: format!("failed to launch update helper: {error}"),
                })
        }
        WindowsElevationState::StandardUser => Command::new(&helper_exe)
            .current_dir(updates_root)
            .args(["--apply-plan"])
            .arg(&plan_path)
            .spawn()
            .map(|_| ())
            .map_err(|error| InfraError::Update {
                reason: format!("failed to launch update helper: {error}"),
            }),
    }
}
