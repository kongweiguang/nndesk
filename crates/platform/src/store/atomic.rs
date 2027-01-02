//! 原子文件落盘工具：委托 `kong_core::atomic_write_with_policy(ConfigStrict)` 与
//! 无条件 `kong_desktop_platform::owner_only_dacl_hook()`。
//!
//! 根治说明（Bug #3 / Bug #4）：
//! - 临时文件写入 + `sync_all` + Windows 5/32 有界重试全部收口至 `kong-core`，绝不在 rename 后重开目标；
//! - `atomic_write_secret_file` 无条件挂载平台 Owner+SYSTEM+Admins DACL 钩子（Unix `0o600`），
//!   让无 `desktop` feature 的 `nndesk-host` 后台服务写 `vault.*` 时同样享有完整权限隔离。
//!
//! @author kongweiguang

use std::{fs, io::ErrorKind, path::Path};

use kong_core::{AtomicWriteOptions, CoreIoError, atomic_write_with_policy};

use crate::error::InfraError;

/// 将常规配置字节原子写入目标路径（拒绝符号链接与目录，绝不破坏原文件）。
pub fn atomic_write_file(target: &Path, content: &[u8]) -> Result<(), InfraError> {
    let options = AtomicWriteOptions::config_strict();
    atomic_write_with_policy(target, content, &options)
        .map_err(|err| map_core_io_error("原子写入目标文件", err))
}

/// 将敏感凭据或加密保险库字节原子写入目标路径，并无条件应用所有者私有权限/Windows 受保护 DACL。
pub fn atomic_write_secret_file(target: &Path, content: &[u8]) -> Result<(), InfraError> {
    let options = AtomicWriteOptions::config_strict()
        .with_owner_only(true)
        .with_security_hook(kong_desktop_platform::owner_only_dacl_hook());
    atomic_write_with_policy(target, content, &options)
        .map_err(|err| map_core_io_error("原子写入敏感文件", err))
}

/// 校验目标路径不是符号链接或目录，避免跟随外部符号链接覆写非预期系统文件。
pub fn ensure_regular_or_missing(path: &Path) -> Result<(), InfraError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(InfraError::invalid_input(
                    "path",
                    "目标路径不是普通文件（拒绝写入目录或符号链接）",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InfraError::storage_io("检查目标文件元数据", error)),
    }
}

/// 将 `kong_core::CoreIoError` 映射为 NNDesk 强类型 `InfraError`，保持原有错误语义边界。
fn map_core_io_error(context: &'static str, error: CoreIoError) -> InfraError {
    match error {
        CoreIoError::InvalidInput { field, message } => InfraError::invalid_input(field, message),
        CoreIoError::SymlinkRejected { .. } | CoreIoError::NotAFile { .. } => {
            InfraError::invalid_input("path", "目标路径不是普通文件（拒绝写入目录或符号链接）")
        }
        CoreIoError::SecurityHookFailed { path, message } => InfraError::PermissionDenied {
            action: "secret_file_acl",
            reason: format!(
                "应用敏感文件受保护 DACL 失败（{}）：{message}",
                path.display()
            ),
        },
        CoreIoError::Io { kind, message, .. } => {
            InfraError::storage_io(context, std::io::Error::new(kind, message))
        }
        other => InfraError::storage_io(context, std::io::Error::other(other.to_string())),
    }
}
