//! 配置补丁事务的原子落盘与逆序尽力回滚（`control_ipc` 子模块）。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::{
        storage::{AppSettings, SecretVault, SettingsStore},
        transport::LanDiscovery,
    },
};
use nndesk_infrastructure::{EncryptedSecretVault, decode_host_secret_b64};
use tracing::warn;

use crate::{
    cloud_sync::{HOST_ACCOUNT_SESSION_VAULT_KEY, StoredHostAccountSession},
    headless_host::{
        HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, sync_lan_advertising,
    },
    host_prefs::HostRuntimePrefs,
};

/// 预先解码并校验的无人值守密码补丁，确保非法 Base64 在任何状态落盘前失败。
pub(super) enum DecodedSecretPatch {
    Unchanged,
    Clear,
    Set(Vec<u8>),
}

/// 预先解析并校验的云端账号会话补丁，避免非法 JSON 导致配置半提交。
pub(super) enum DecodedSessionPatch {
    Unchanged,
    Clear,
    Set {
        raw_json: String,
        parsed: Box<StoredHostAccountSession>,
    },
}

/// 在修改任何持久化/运行态之前预解码无人值守密钥，消除部分提交风险。
pub(super) fn decode_unattended_secret_patch(
    patch: &nndesk_infrastructure::PatchValue<String>,
) -> Result<DecodedSecretPatch, String> {
    match patch {
        nndesk_infrastructure::PatchValue::Unchanged => Ok(DecodedSecretPatch::Unchanged),
        nndesk_infrastructure::PatchValue::Clear => Ok(DecodedSecretPatch::Clear),
        nndesk_infrastructure::PatchValue::Set(b64) if b64.trim().is_empty() => {
            Ok(DecodedSecretPatch::Clear)
        }
        nndesk_infrastructure::PatchValue::Set(b64) => decode_host_secret_b64(b64)
            .map(DecodedSecretPatch::Set)
            .map_err(|e| e.to_string()),
    }
}

/// 在修改任何持久化/运行态之前预解析云端账号会话 JSON，消除部分提交风险。
pub(super) fn decode_account_session_patch(
    patch: &nndesk_infrastructure::PatchValue<String>,
) -> Result<DecodedSessionPatch, String> {
    match patch {
        nndesk_infrastructure::PatchValue::Unchanged => Ok(DecodedSessionPatch::Unchanged),
        nndesk_infrastructure::PatchValue::Clear => Ok(DecodedSessionPatch::Clear),
        nndesk_infrastructure::PatchValue::Set(json) if json.trim().is_empty() => {
            Ok(DecodedSessionPatch::Clear)
        }
        nndesk_infrastructure::PatchValue::Set(json) => {
            let parsed: StoredHostAccountSession = serde_json::from_str(json)
                .map_err(|err| format!("解析同步云端会话 JSON 失败：{err}"))?;
            Ok(DecodedSessionPatch::Set {
                raw_json: json.clone(),
                parsed: Box::new(parsed),
            })
        }
    }
}

/// 判断配置事务是否需要刷新广播；仅切换 `allow_incoming` 或设备名也必须立即停止/恢复广播。
pub fn should_refresh_lan_advertising(
    previous: &AppSettings,
    next: &AppSettings,
    lan_patch_present: bool,
) -> bool {
    lan_patch_present
        || previous.enable_lan_discovery != next.enable_lan_discovery
        || previous.access_policy.allow_incoming != next.access_policy.allow_incoming
        || previous.device_name != next.device_name
}

/// 将 IPC 配置前后快照、刷新判定和底层广播动作组成单一热更新入口，返回是否实际执行了刷新。
pub async fn sync_lan_advertising_after_config(
    discovery: &dyn LanDiscovery,
    previous: &AppSettings,
    next: &AppSettings,
    lan_patch_present: bool,
) -> Result<bool, AppError> {
    if !should_refresh_lan_advertising(previous, next, lan_patch_present) {
        return Ok(false);
    }
    sync_lan_advertising(
        discovery,
        &next.device_name,
        next.enable_lan_discovery,
        next.access_policy.allow_incoming,
    )
    .await?;
    Ok(true)
}

/// 单个配置补丁落盘与回滚所需的只读事务上下文。
pub(super) struct PersistPatchRequest<'a> {
    pub(super) decoded_secret: &'a DecodedSecretPatch,
    pub(super) decoded_session: &'a DecodedSessionPatch,
    pub(super) prev_secret: Option<&'a [u8]>,
    pub(super) prev_session_vault: Option<&'a [u8]>,
    pub(super) prev_prefs: &'a HostRuntimePrefs,
    pub(super) candidate_prefs: &'a HostRuntimePrefs,
    pub(super) prefs_dirty: bool,
    pub(super) prev_settings: &'a AppSettings,
    pub(super) candidate_settings: &'a AppSettings,
    pub(super) settings_dirty: bool,
    pub(super) expected_rev: u64,
}

/// 尽力将单个 Vault 密钥恢复为事务前备份值，用于后续步骤落盘失败时消除半提交。
async fn restore_vault_secret(vault: &EncryptedSecretVault, key: &str, prev: Option<&[u8]>) {
    let res = match prev {
        Some(bytes) => vault.store_secret(key, bytes).await,
        None => vault.delete_secret(key).await,
    };
    if let Err(err) = res {
        warn!(key, "回滚服务 Vault 密钥失败：{err}");
    }
}


/// 按 `Vault 凭据 -> host_runtime_prefs.json -> settings.toml` 顺序落盘，任一步失败即逆序尽力回滚。
pub(super) async fn persist_patch_files(
    host: &HeadlessHostRuntime,
    req: PersistPatchRequest<'_>,
) -> Result<(AppSettings, bool), String> {
    let decoded_secret = req.decoded_secret;
    let decoded_session = req.decoded_session;
    let prev_secret = req.prev_secret;
    let prev_session_vault = req.prev_session_vault;
    let prev_prefs = req.prev_prefs;
    let candidate_prefs = req.candidate_prefs;
    let prefs_dirty = req.prefs_dirty;
    let prev_settings = req.prev_settings;
    let candidate_settings = req.candidate_settings;
    let settings_dirty = req.settings_dirty;
    let expected_rev = req.expected_rev;
    let prev_relay_policy = &prev_settings.relay_policy;

    let mut secret_written = false;
    match &decoded_secret {
        DecodedSecretPatch::Unchanged => {}
        DecodedSecretPatch::Clear => {
            host.vault
                .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                .await
                .map_err(|err| format!("清除服务 Vault 无人值守密钥失败：{err}"))?;
            secret_written = true;
        }
        DecodedSecretPatch::Set(raw) => {
            host.vault
                .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, raw)
                .await
                .map_err(|err| format!("持久化服务无人值守密钥失败：{err}"))?;
            secret_written = true;
        }
    }

    let mut session_vault_written = false;
    match &decoded_session {
        DecodedSessionPatch::Unchanged => {}
        DecodedSessionPatch::Clear => {
            if let Err(err) = host
                .vault
                .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
            {
                if secret_written {
                    restore_vault_secret(
                        &host.vault,
                        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                        prev_secret,
                    )
                    .await;
                }
                return Err(format!("清除服务 Vault 云端会话失败：{err}"));
            }
            session_vault_written = true;
        }
        DecodedSessionPatch::Set { raw_json, parsed } => {
            let skip_vault_write = host
                .cloud_sync
                .as_ref()
                .is_some_and(|mgr| mgr.is_same_session(parsed))
                && prev_session_vault.is_some();
            if !skip_vault_write {
                let encoded = if host.cloud_sync.is_some() {
                    serde_json::to_vec(parsed.as_ref())
                        .map_err(|err| format!("编码服务账号会话失败：{err}"))
                } else {
                    Ok(raw_json.as_bytes().to_vec())
                };
                let bytes = match encoded {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if secret_written {
                            restore_vault_secret(
                                &host.vault,
                                UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                                prev_secret,
                            )
                            .await;
                        }
                        return Err(err);
                    }
                };
                if let Err(err) = host
                    .vault
                    .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &bytes)
                    .await
                {
                    if secret_written {
                        restore_vault_secret(
                            &host.vault,
                            UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                            prev_secret,
                        )
                        .await;
                    }
                    return Err(format!("持久化服务云端会话失败：{err}"));
                }
                session_vault_written = true;
            }
        }
    }

    let mut prefs_written = false;
    if prefs_dirty {
        if let Err(err) = candidate_prefs.save_atomic(host.layout.root()) {
            if session_vault_written {
                restore_vault_secret(
                    &host.vault,
                    HOST_ACCOUNT_SESSION_VAULT_KEY,
                    prev_session_vault,
                )
                .await;
            }
            if secret_written {
                restore_vault_secret(
                    &host.vault,
                    UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                    prev_secret,
                )
                .await;
            }
            return Err(err);
        }
        prefs_written = true;
    }

    let settings = if settings_dirty {
        match host
            .settings_store
            .save_if_revision_matches(&candidate_settings, expected_rev)
            .await
        {
            Ok(saved) => saved,
            Err(err) => {
                if prefs_written && let Err(rb_err) = prev_prefs.save_atomic(host.layout.root()) {
                    warn!("回滚服务运行时偏好文件失败：{rb_err}");
                }
                if session_vault_written {
                    restore_vault_secret(
                        &host.vault,
                        HOST_ACCOUNT_SESSION_VAULT_KEY,
                        prev_session_vault,
                    )
                    .await;
                }
                if secret_written {
                    restore_vault_secret(
                        &host.vault,
                        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                        prev_secret,
                    )
                    .await;
                }
                return Err(format!("持久化服务设置失败：{err}"));
            }
        }
    } else {
        prev_settings.clone()
    };
    let relay_policy_changed = settings.relay_policy != *prev_relay_policy;
    Ok((settings, relay_policy_changed))
}
