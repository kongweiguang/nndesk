//! 无人值守密码事务检查点、Vault 恢复与偏好栅栏回滚辅助（自 `ui_bridge_unattended.rs` 拆离）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::storage::SecretVault;
use nndesk_infrastructure::UNATTENDED_PASSWORD_HASH_KEY;
use nndesk_ui::i18n::{t, tf};
use tracing::warn;
use zeroize::Zeroizing;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    desktop_prefs::PreferencesFence,
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
    session_bridge::is_real_gui_thread,
};


/// 本地两类凭据的原始密文快照；恢复时无需重新计算 Argon2，也不接触明文旧密码。
pub(super) struct LocalCredentialCheckpoint {
    password_hash: Option<Zeroizing<Vec<u8>>>,
    challenge_secret: Option<Zeroizing<Vec<u8>>>,
}

/// 从本地凭据检查点推导服务侧回滚补丁（非空挑战密钥转为 `Set`，无密钥或空密钥转为 `Clear`），
/// 防止启动期 Vault 读取异常使 `ServiceHostClient` 记忆为 `Unchanged` 时在失败回滚后残留新密码。
pub(super) fn checkpoint_secret_patch(
    checkpoint: &LocalCredentialCheckpoint,
) -> nndesk_infrastructure::PatchValue<String> {
    match checkpoint
        .challenge_secret
        .as_ref()
        .filter(|sec| !sec.is_empty())
    {
        Some(sec) => nndesk_infrastructure::PatchValue::Set(
            nndesk_infrastructure::encode_host_secret_b64(sec.as_slice()),
        ),
        None => nndesk_infrastructure::PatchValue::Clear,
    }
}

/// 在任何写入前读取旧凭据，读取失败即中止事务，避免无法回滚的盲写。
pub(super) async fn capture_local_checkpoint(
    runtime: &DesktopRuntime,
) -> Result<LocalCredentialCheckpoint, String> {
    let password_hash = runtime
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .map_err(|err| {
            tf(
                "desktop.unattended.read_old_hash_failed",
                &[("error", &err.to_string())],
            )
        })?
        .map(Zeroizing::new);
    let challenge_secret = runtime
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .map_err(|err| {
            tf(
                "desktop.unattended.read_old_challenge_failed",
                &[("error", &err.to_string())],
            )
        })?
        .map(Zeroizing::new);
    Ok(LocalCredentialCheckpoint {
        password_hash,
        challenge_secret,
    })
}

/// 按原样恢复一个 Vault 键；None 表示该键在事务前不存在。
pub(super) async fn restore_vault_value(
    runtime: &DesktopRuntime,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    match value {
        Some(value) => runtime.vault.store_secret(key, value).await,
        None => runtime.vault.delete_secret(key).await,
    }
    .map_err(|err| err.to_string())
}

/// 尽力恢复两个本地键，即使第一项失败也继续恢复另一项，错误中明确保留恢复失败事实。
pub(super) async fn restore_local_checkpoint(
    runtime: &DesktopRuntime,
    checkpoint: &LocalCredentialCheckpoint,
) -> Result<(), String> {
    let hash_result = restore_vault_value(
        runtime,
        UNATTENDED_PASSWORD_HASH_KEY,
        checkpoint
            .password_hash
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    let challenge_result = restore_vault_value(
        runtime,
        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
        checkpoint
            .challenge_secret
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    match (hash_result, challenge_result) {
        (Ok(()), Ok(())) => Ok(()),
        (hash, challenge) => {
            let mut errors = Vec::new();
            if let Err(err) = hash {
                errors.push(tf(
                    "desktop.unattended.part_password_hash",
                    &[("error", &err)],
                ));
            }
            if let Err(err) = challenge {
                errors.push(tf(
                    "desktop.unattended.part_challenge_secret",
                    &[("error", &err)],
                ));
            }
            Err(errors.join(t("desktop.unattended.list_sep")))
        }
    }
}

/// 在原始错误后追加恢复结果，绝不把恢复失败包装成成功或丢失原始原因。
pub(super) fn with_restore_result(operation: &str, error: String, restore: Result<(), String>) -> String {
    match restore {
        Ok(()) => tf(
            "desktop.unattended.op_error",
            &[("operation", operation), ("error", &error)],
        ),
        Err(restore_error) => tf(
            "desktop.unattended.op_error_restore_failed",
            &[
                ("operation", operation),
                ("error", &error),
                ("restore_error", &restore_error),
            ],
        ),
    }
}

/// 将偏好事务取消/回滚未完成的错误附加到持久化错误后，避免把半完成回滚吞掉。
pub(super) fn append_pref_cleanup_error(operation: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => operation,
        Err(err) => tf(
            "desktop.unattended.pref_cleanup_failed",
            &[("operation", &operation), ("error", &err)],
        ),
    }
}

/// 在独立阻塞线程上取消偏好事务并等待结果，避免 Tokio Worker 因 `Condvar::wait` 或偏好锁竞争而停顿。
pub(super) async fn cancel_preferences_fence_off_thread(
    runtime: &DesktopRuntime,
    fence: Arc<PreferencesFence>,
) -> Result<(), String> {
    let prefs = Arc::clone(&runtime.prefs);
    match tokio::task::spawn_blocking(move || prefs.cancel_preferences_fence(&fence)).await {
        Ok(result) => result,
        Err(err) => Err(tf(
            "desktop.unattended.cancel_fence_task_error",
            &[("error", &err.to_string())],
        )),
    }
}

/// 在正向截止时间内用偏好事务栅栏持久化鉴权模式：
/// - 超时或失败立即取消栅栏，被阻塞的阻塞线程即使稍后再获得锁也不会写盘；
/// - 若阻塞线程已先完成写盘，取消会在偏好锁内按快照回退旧文件与内存状态；
/// - 尚未过期前不发起事务，避免过期后产生任何延迟写入。
pub(super) async fn persist_auth_mode_fenced(
    runtime: &DesktopRuntime,
    forward_deadline: tokio::time::Instant,
    mode: nndesk_ui::AssistAuthMode,
) -> Result<(), String> {
    if tokio::time::Instant::now() >= forward_deadline {
        return Err(t("desktop.unattended.persist_auth_mode_timeout").to_owned());
    }
    let fence = runtime.prefs.begin_preferences_fence();
    let prefs_mgr = Arc::clone(&runtime.prefs);
    let fence_for_task = Arc::clone(&fence);
    let task = tokio::task::spawn_blocking(move || {
        prefs_mgr.update_ui_preferences_with_fence(&fence_for_task, |prefs| {
            prefs.assist_auth_mode = mode;
        })
    });
    match tokio::time::timeout_at(forward_deadline, task).await {
        Ok(Ok(Ok(_))) => {
            runtime.prefs.finish_preferences_fence(&fence);
            Ok(())
        }
        Ok(Ok(Err(err))) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(err, cleanup))
        }
        Ok(Err(join_err)) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(
                tf(
                    "desktop.unattended.persist_auth_mode_task_error",
                    &[("error", &join_err.to_string())],
                ),
                cleanup,
            ))
        }
        Err(_) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(
                t("desktop.unattended.persist_auth_mode_timeout").to_owned(),
                cleanup,
            ))
        }
    }
}

/// 在偏好持久化失败后完整回退已强确认的本地凭据与服务配置；两个恢复通道独立尝试并合并错误，
/// 确保任何半完成回滚都会以显式失败文本返回 UI，而不留下凭据/服务/偏好三方分叉。
pub(super) async fn rollback_committed_unattended_state(
    runtime: &DesktopRuntime,
    checkpoint: &LocalCredentialCheckpoint,
    rollback_secret: nndesk_infrastructure::PatchValue<String>,
    previous_auth_mode: nndesk_ui::AssistAuthMode,
) -> Result<(), String> {
    let local_result = restore_local_checkpoint(runtime, checkpoint).await;
    let service_result = if let Some(ref svc) = runtime.service_host {
        let rollback_patch = nndesk_infrastructure::HostServiceConfigPatch {
            unattended_secret_b64: rollback_secret,
            assist_auth_mode: Some(crate::service_host_client::map_ui_auth_mode_to_dto(
                previous_auth_mode,
            )),
            ..nndesk_infrastructure::HostServiceConfigPatch::default()
        };
        match tokio::time::timeout(Duration::from_secs(3), svc.update_config(rollback_patch)).await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(tf(
                "desktop.unattended.service_rollback_failed",
                &[("error", &err)],
            )),
            Err(_) => Err(t("desktop.unattended.service_rollback_timeout").to_owned()),
        }
    } else {
        Ok(())
    };
    match (local_result, service_result) {
        (Ok(()), Ok(())) => Ok(()),
        (local, service) => {
            let mut errors = Vec::new();
            if let Err(err) = local {
                errors.push(err);
            }
            if let Err(err) = service {
                errors.push(err);
            }
            Err(errors.join(t("desktop.unattended.list_sep")))
        }
    }
}

