//! 对端无人值守访问密码加密保险库封装（`peer_credentials`）：
//! - 统一复用 `SecretVault`（生产为 `EncryptedSecretVault`：`XChaCha20-Poly1305` + OS keyring / `vault.key`）；
//! - 键名严格固定为 `peer.unattended.<normalized_endpoint_id>`，内存全程以 `Zeroizing` 托管并退出即清零；
//! - `Device` 领域模型、SQLite 设备簿与 UI 快照零明文，仅通过内存布尔缓存暴露 `has_saved_password`。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, RwLock},
};

use nndesk_application::{AppError, ports::storage::SecretVault};
use nndesk_domain::EndpointIdentity;
use zeroize::Zeroizing;

/// 对端无人值守访问密码在 `SecretVault` 中的统一键名前缀。
pub const PEER_UNATTENDED_KEY_PREFIX: &str = "peer.unattended.";

/// 按规范化 `EndpointIdentity` 构造保险库键名：`peer.unattended.<endpoint_id>`。
pub fn peer_unattended_vault_key(endpoint_id: &EndpointIdentity) -> String {
    format!("{PEER_UNATTENDED_KEY_PREFIX}{}", endpoint_id.as_str())
}

/// 校验并清理待写入保险库的无人值守密码文本（拒绝空白密码，原值不写入日志）。
fn normalize_password(raw: &str) -> Result<Zeroizing<String>, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidState("无人值守密码不能为空".to_owned()));
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

/// 封装对端无人值守访问密码读写、删除与零阻塞 UI 存在性缓存的服务。
pub struct PeerCredentialStore {
    vault: Arc<dyn SecretVault>,
    saved_endpoints: RwLock<HashSet<String>>,
}

impl PeerCredentialStore {
    /// 绑定底层 `SecretVault` 实现构造凭据存储（测试可注入纯内存 Vault）。
    pub fn new(vault: Arc<dyn SecretVault>) -> Self {
        Self {
            vault,
            saved_endpoints: RwLock::new(HashSet::new()),
        }
    }

    /// 零阻塞查询指定节点在当前内存缓存中是否存有记忆密码（供 GPUI 主线程 0ms 渲染菜单项）。
    pub fn has_saved_password_cached(&self, endpoint_id: &EndpointIdentity) -> bool {
        self.saved_endpoints
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains(endpoint_id.as_str())
    }

    /// 在后台批量核对给定节点集合是否已保存记忆密码并同步刷新内存缓存。
    ///
    /// 设计原因：`SecretVault` 端口不暴露枚举键列表能力，通过设备簿可见节点集合按需探活即可避免泄露无关历史键。
    pub async fn refresh_presence_for_endpoints(&self, endpoints: &[EndpointIdentity]) {
        for ep in endpoints {
            let key = peer_unattended_vault_key(ep);
            match self.vault.load_secret(&key).await {
                Ok(Some(bytes)) => {
                    let non_empty = !bytes.is_empty();
                    let _ = Zeroizing::new(bytes);
                    self.set_cached(ep, non_empty);
                }
                Ok(None) => self.set_cached(ep, false),
                Err(_) => {}
            }
        }
    }

    /// 仅应在握手收到 `AuthResult { accepted: true }` 后调用，将无人值守密码加密落盘至 `SecretVault`。
    pub async fn store_unattended_password(
        &self,
        endpoint_id: &EndpointIdentity,
        password: &str,
    ) -> Result<(), AppError> {
        let normalized = normalize_password(password)?;
        let key = peer_unattended_vault_key(endpoint_id);
        let secret_bytes = Zeroizing::new(normalized.as_bytes().to_vec());
        self.vault
            .store_secret(&key, secret_bytes.as_slice())
            .await?;
        self.set_cached(endpoint_id, true);
        Ok(())
    }

    /// 从 `SecretVault` 读取指定节点的已存无人值守密码；返回 `Zeroizing<String>` 确保使用后立即清零内存。
    pub async fn load_unattended_password(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Zeroizing<String>>, AppError> {
        let key = peer_unattended_vault_key(endpoint_id);
        let Some(raw) = self.vault.load_secret(&key).await? else {
            self.set_cached(endpoint_id, false);
            return Ok(None);
        };
        let raw = Zeroizing::new(raw);
        if raw.is_empty() {
            self.set_cached(endpoint_id, false);
            return Ok(None);
        }
        let decoded = std::str::from_utf8(raw.as_slice())
            .map_err(|_| AppError::InvalidState("已存无人值守密码编码无效".to_owned()))?;
        let trimmed = decoded.trim();
        if trimmed.is_empty() {
            self.set_cached(endpoint_id, false);
            return Ok(None);
        }
        self.set_cached(endpoint_id, true);
        Ok(Some(Zeroizing::new(trimmed.to_owned())))
    }

    /// 删除指定节点保存的无人值守密码（删设备、点击「清除已存密码」或记忆密码鉴权失败时联动调用）。
    pub async fn delete_unattended_password(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<(), AppError> {
        let key = peer_unattended_vault_key(endpoint_id);
        self.vault.delete_secret(&key).await?;
        self.set_cached(endpoint_id, false);
        Ok(())
    }

    /// 原子更新指定节点是否存在记忆密码的纯内存布尔缓存。
    fn set_cached(&self, endpoint_id: &EndpointIdentity, present: bool) {
        let mut guard = self
            .saved_endpoints
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if present {
            guard.insert(endpoint_id.as_str().to_owned());
        } else {
            guard.remove(endpoint_id.as_str());
        }
    }
}
