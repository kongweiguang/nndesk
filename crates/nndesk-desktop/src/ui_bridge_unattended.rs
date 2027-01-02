//! 无人值守密码写入/清除的服务强确认、本地可回滚持久化与最终操作回执。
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

use super::unattended_tx::*;

impl DesktopUiBridge {
    /// 兼容旧同步调用入口；GUI 场景由带操作 ID 的新入口接收最终回执。
    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_tracked_impl(0, password)
            .map(|_| ())
    }

    /// 带操作 ID 执行密码写入/清除；全流程受 `unattended_password_lock` 串行保护，服务强确认后提交状态。
    pub(super) fn set_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, password, false)
    }

    /// 带操作 ID 清除无人值守密码，并按需在同一次事务中原子回退为仅临时验证码模式。
    pub(super) fn clear_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, "", fallback_to_pin_only)
    }

    /// 统一执行无人值守密码设置、清除及可选 `PinOnly` 回退：
    /// 1. 持 `unattended_password_lock` 串行保护全部 Vault、服务 IPC 与偏好读写；
    /// 2. 本地凭据先可回滚暂存，服务强确认成功后才提交偏好与运行期状态；
    /// 3. 偏好写入通过事务栅栏与 `prefs_mutation` 锁串行，超时取消后阻塞任务不得再延后落盘；
    ///    首次设置或清除回退的偏好持久化失败都会完整回退凭据与服务并向上透传错误；
    /// 4. 本地 Vault 修改由独立 Task 拥有，正向超时必须先等待该 Task settle 再恢复检查点；
    /// 5. 仅对正向操作施加 `tokio::time::timeout_at` 截止时间，回滚放在截止包裹之外，
    ///    确保任何正向超时或失败时旧状态回滚都能完整执行完毕而不会中途被丢弃。
    fn execute_unattended_password_op(
        &self,
        operation_id: u64,
        password: &str,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
        self.execute_unattended_password_op_with_budget(
            operation_id,
            password,
            fallback_to_pin_only,
            OPERATION_TIMEOUT,
        )
    }

    /// 带显式正向操作超时预算的无人值守密码事务执行器（供生产默认 20s 预算与超时回滚回归测试共用）。
    /// 偏好提交受事务栅栏约束，超时取消不会留下延后写盘；持久化失败会回滚凭据与服务并返回错误。
    pub fn execute_unattended_password_op_with_budget(
        &self,
        operation_id: u64,
        password: &str,
        fallback_to_pin_only: bool,
        operation_timeout: Duration,
    ) -> Result<bool, String> {
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err(t("desktop.unattended.password_too_short").to_owned());
        }
        let cleared = trimmed.is_empty();
        let fallback_to_pin = cleared && fallback_to_pin_only;
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            let forward_deadline = tokio::time::Instant::now() + operation_timeout;
            let _op_guard =
                tokio::time::timeout_at(forward_deadline, rt.unattended_password_lock.lock())
                    .await
                    .map_err(|_| t("desktop.unattended.op_timeout").to_owned())?;
            let auto_both = !cleared && !rt.prefs.has_explicit_assist_auth_mode();
            let prev_auth_mode = rt.prefs.ui_preferences().assist_auth_mode;
            let checkpoint =
                tokio::time::timeout_at(forward_deadline, capture_local_checkpoint(&rt))
                    .await
                    .map_err(|_| t("desktop.unattended.read_old_creds_timeout").to_owned())??;

            // 本地 Vault 修改交给独立拥有的 Task：超时只停止等待，绝不 drop 正在执行写入的 Future。
            let local_rt = Arc::clone(&rt);
            let local_password = trimmed.clone();
            let mut local_handle = tokio::spawn(async move {
                if cleared {
                    local_rt
                        .password_store
                        .clear_password()
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                        .await
                        .map_err(|err| err.to_string())?;
                } else {
                    let secret = Zeroizing::new(local_password.as_bytes().to_vec());
                    local_rt
                        .password_store
                        .set_password(&local_password)
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok::<(), String>(())
            });
            let local_outcome =
                match tokio::time::timeout_at(forward_deadline, &mut local_handle).await {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        // 截止外部必须先等本地任务彻底结束，再恢复旧凭据，遏制延迟 Vault 写覆盖回滚。
                        let settled = local_handle.await;
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        let error = match settled {
                            Ok(Ok(())) => t("desktop.unattended.local_vault_timeout").to_owned(),
                            Ok(Err(err)) => tf(
                                "desktop.unattended.local_vault_timeout_late_err",
                                &[("error", &err)],
                            ),
                            Err(err) => tf(
                                "desktop.unattended.local_vault_timeout_late_panic",
                                &[("error", &err.to_string())],
                            ),
                        };
                        return Err(with_restore_result(
                            t("desktop.unattended.op_local_write_timeout"),
                            error,
                            restore,
                        ));
                    }
                };
            match local_outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    // Task 已正常返回，其内部 Vault 写入均已 settle，可以安全恢复检查点。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result(
                        t("desktop.unattended.op_local_write_failed"),
                        error,
                        restore,
                    ));
                }
                Err(join_err) => {
                    // panic/取消同样先取得 Task 最终回执，再执行回滚并显式透传任务失败。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result(
                        t("desktop.unattended.op_local_write_task_error"),
                        tf(
                            "desktop.unattended.local_vault_task_panic",
                            &[("error", &join_err.to_string())],
                        ),
                        restore,
                    ));
                }
            }

            let rollback_secret = checkpoint_secret_patch(&checkpoint);
            if let Some(ref svc) = rt.service_host {
                let patch = if cleared {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
                        assist_auth_mode: fallback_to_pin
                            .then_some(nndesk_infrastructure::HostAssistAuthModeDto::PinOnly),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                } else {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(
                            nndesk_infrastructure::encode_host_secret_b64(trimmed.as_bytes()),
                        ),
                        assist_auth_mode: auto_both
                            .then_some(nndesk_infrastructure::HostAssistAuthModeDto::Both),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                };
                let service_result = tokio::time::timeout_at(
                    forward_deadline,
                    svc.update_unattended_config_strong_with_rollback(
                        patch,
                        Some(rollback_secret.clone()),
                    ),
                )
                .await;
                match service_result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            t("desktop.unattended.op_service_confirm_failed"),
                            error,
                            restore,
                        ));
                    }
                    Err(_) => {
                        // 超时会取消强确认 Future 并触发其 desired RAII 回滚，再在截止外部完整恢复本地旧值。
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            t("desktop.unattended.op_service_confirm_timeout"),
                            t("desktop.unattended.service_response_timeout").to_owned(),
                            restore,
                        ));
                    }
                }
            }

            // 只有本地与服务（若存在）均确认后才提交模式偏好与运行期状态；
            // 偏好落盘失败必须完整回滚凭据与服务配置，绝不留下无密码半态或首设分叉。
            if cleared {
                if fallback_to_pin {
                    if let Err(pref_err) = persist_auth_mode_fenced(
                        &rt,
                        forward_deadline,
                        nndesk_ui::AssistAuthMode::PinOnly,
                    )
                    .await
                    {
                        let rollback = rollback_committed_unattended_state(
                            &rt,
                            &checkpoint,
                            rollback_secret.clone(),
                            prev_auth_mode,
                        )
                        .await;
                        return Err(with_restore_result(
                            t("desktop.unattended.op_fallback_pin_only_failed"),
                            pref_err,
                            rollback,
                        ));
                    }
                    rt.host_orchestrator
                        .set_assist_auth_mode(nndesk_application::AssistAuthMode::TempPinOnly);
                }
                rt.host_orchestrator.set_unattended_secret(None);
            } else {
                if auto_both
                    && let Err(pref_err) = persist_auth_mode_fenced(
                        &rt,
                        forward_deadline,
                        nndesk_ui::AssistAuthMode::Both,
                    )
                    .await
                {
                    let rollback = rollback_committed_unattended_state(
                        &rt,
                        &checkpoint,
                        rollback_secret.clone(),
                        prev_auth_mode,
                    )
                    .await;
                    return Err(with_restore_result(
                        t("desktop.unattended.op_persist_both_mode_failed"),
                        pref_err,
                        rollback,
                    ));
                }
                rt.host_orchestrator
                    .set_unattended_secret(Some(trimmed.as_bytes().to_vec()));
                if auto_both {
                    rt.host_orchestrator
                        .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
                }
            }
            Ok(())
        };
        if is_real_gui_thread() {
            let rt_notify = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let result = fut.await;
                if let Err(err) = &result {
                    warn!("后台保存无人值守密码失败：{err}");
                }
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result,
                    });
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            Ok(false)
        } else {
            let result = await_off_gui(
                &self.runtime.runtime_handle,
                operation_timeout + Duration::from_secs(5),
                fut,
            );
            if operation_id != 0 {
                let _ = self
                    .runtime
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result: result.clone(),
                    });
            }
            result.map(|_| true)
        }
    }

    /// 返回本机当前是否已配置无人值守访问密码：委派模式优先读取系统服务快照确认位，否则回退本地编排器密钥状态。
    pub(super) fn unattended_password_configured_impl(&self) -> bool {
        if let Some(ref svc) = self.runtime.service_host
            && let Some(configured) = svc.snapshot().unattended_password_configured
        {
            return configured;
        }
        self.runtime.host_orchestrator.has_unattended_secret()
    }
}
