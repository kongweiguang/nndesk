//! 旧版账号会话的身份补全与三态确认（`account_sync` 子模块）。
//!
//! 设计约束：`/auth/me` 成功只是候选身份；必须在代次约束下先回写 Vault，再发布内存 `AccountScope`，
//! 启动恢复、手动同步与心跳共用这一条恢复路径。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_proto::AccountScope;
use nndesk_session_core::ports::storage::SecretVault;
use tracing::warn;

use super::{ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager, account_scope_from_session};

impl AccountSyncManager {
    /// 通过 `/auth/me` 恢复并确认账号身份；成功回写 Vault 且代次仍匹配后才建立内存 Scope。
    /// 启动恢复可无条件调用以保留令牌校验，手动同步与心跳则经由 `ensure_account_identity` 仅在待确认时进入。
    pub(super) async fn recover_account_identity(
        &self,
        expected_gen: u64,
    ) -> Result<AccountScope, String> {
        let sess = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，请重试".to_string());
            }
            guard
                .session
                .clone()
                .ok_or_else(|| "账号会话已切换，请重试".to_string())?
        };
        let me = match self.api.me(&sess.server_url, &sess.token).await {
            Ok(me) => me,
            Err(err) if err.is_unauthorized() => {
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("身份校验发现失效令牌，但清理本地会话失败：{clear_err}");
                }
                return Err(err.to_string());
            }
            Err(err) => {
                return Err(format!("账号身份尚未确认，请联网同步后重试：{err}"));
            }
        };
        let user_id = me.id.trim();
        if user_id.is_empty() {
            return Err("账号身份尚未确认：服务器返回了空用户 ID，请联网同步后重试".to_string());
        }

        let _op_guard = self.session_op_lock.lock().await;
        let resolution = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，请重试".to_string());
            }
            let current = guard
                .session
                .clone()
                .ok_or_else(|| "账号会话已切换，请重试".to_string())?;
            if let Some(scope) = account_scope_from_session(&current) {
                if scope.user_id == user_id {
                    return Ok(scope);
                }
                None
            } else {
                let mut updated = current;
                updated.user_id = Some(user_id.to_string());
                let scope = account_scope_from_session(&updated).ok_or_else(|| {
                    "账号身份尚未确认：用户 ID 无效，请联网同步后重试".to_string()
                })?;
                Some((updated, scope))
            }
        };
        let Some((updated, scope)) = resolution else {
            let clear_result = self.clear_local_session_locked(expected_gen).await;
            drop(_op_guard);
            if let Err(clear_err) = clear_result {
                warn!("账号身份不匹配，但清理旧会话失败：{clear_err}");
            }
            return Err("账号身份已变化，请重新登录".to_string());
        };
        let encoded = serde_json::to_vec(&updated)
            .map_err(|err| format!("编码回填用户 ID 的会话失败：{err}"))?;
        self.vault
            .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("持久化回填用户 ID 的会话失败：{err}"))?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，身份恢复结果已丢弃".to_string());
            }
            if guard.session.is_none() {
                return Err("账号会话已切换，身份恢复结果已丢弃".to_string());
            }
            guard.session = Some(updated);
        }
        drop(_op_guard);
        self.push_current_session_to_service_host();
        self.apply_effective_access_policy()?;
        Ok(scope)
    }

    /// 已确认 Scope 直接复用；仅身份待确认时进入共享的 `/auth/me` 恢复路径。
    pub(super) async fn ensure_account_identity(
        &self,
        expected_gen: u64,
    ) -> Result<AccountScope, String> {
        let scope = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，请重试".to_string());
            }
            let sess = guard
                .session
                .as_ref()
                .ok_or_else(|| "账号会话已切换，请重试".to_string())?;
            account_scope_from_session(sess)
        };
        if let Some(scope) = scope {
            return Ok(scope);
        }
        self.recover_account_identity(expected_gen).await
    }
}
