//! 安全与凭据存储能力域：本地加密 `SecretVault`、Ed25519 节点身份种子与 Argon2id 无人值守密码管理。
//!
//! @author kongweiguang

pub mod file_access_guard;
pub mod identity;
pub mod key_provider;
pub mod passphrase_key;
// 保留 `security::vault` 兼容模块路径，避免破坏既有上游导入。
#[allow(clippy::module_inception)]
pub mod vault;

pub use file_access_guard::{
    ClipboardOfferRollback, FileAccessOperation, FileSessionTrust, HostFileAccessGuard,
    HostFileAccessPolicy, MAX_OFFERED_CLIPBOARD_FILES, collect_default_forbidden_roots,
    is_path_within_root,
};
pub use identity::{
    Argon2Params, NODE_IDENTITY_SEED_KEY, NodeIdentityStore, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, hash_password_argon2id, seed_fingerprint, verify_password_argon2id,
};
#[cfg(feature = "desktop")]
pub use key_provider::SystemKeyringMasterKeyProvider;
pub use key_provider::{
    HybridMasterKeyProvider, LocalSealedKeyFileProvider, MasterKeyProvider,
    MemoryMasterKeyProvider, PassphraseKeyFileProvider,
};
pub use vault::{EncryptedSecretVault, VAULT_SCHEMA_VERSION};
