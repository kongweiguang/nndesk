//! Issue #88 对端无人值守访问密码 Vault 封装回归测试：
//! 覆盖键名隔离、零明文读取、更新覆盖、缓存同步与删除清理。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use nndesk_desktop::peer_credentials::{PeerCredentialStore, peer_unattended_vault_key};
use nndesk_proto::EndpointIdentity;
use nndesk_session_core::{AppError, ports::storage::SecretVault};

#[derive(Default)]
struct MemoryVault {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl SecretVault for MemoryVault {
    async fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), AppError> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.to_owned(), secret.to_vec());
        Ok(())
    }

    async fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, AppError> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned())
    }

    async fn delete_secret(&self, key: &str) -> Result<(), AppError> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(key);
        Ok(())
    }
}

#[tokio::test]
async fn vault_key_uses_endpoint_prefix_and_roundtrips_cleanly() {
    let vault = Arc::new(MemoryVault::default());
    let store = PeerCredentialStore::new(vault.clone());
    let ep = EndpointIdentity::parse("a".repeat(64)).expect("ep");
    let other_ep = EndpointIdentity::parse("b".repeat(64)).expect("other ep");

    assert_eq!(
        peer_unattended_vault_key(&ep),
        format!("peer.unattended.{}", ep.as_str())
    );
    assert!(!store.has_saved_password_cached(&ep));
    assert!(
        store
            .load_unattended_password(&ep)
            .await
            .expect("load empty")
            .is_none()
    );

    store
        .store_unattended_password(&ep, "  s3cr3t-pass  ")
        .await
        .expect("store password");
    assert!(store.has_saved_password_cached(&ep));
    assert!(!store.has_saved_password_cached(&other_ep));

    let loaded = store
        .load_unattended_password(&ep)
        .await
        .expect("load stored")
        .expect("password exists");
    assert_eq!(loaded.as_str(), "s3cr3t-pass");

    store
        .delete_unattended_password(&ep)
        .await
        .expect("delete password");
    assert!(!store.has_saved_password_cached(&ep));
    assert!(
        vault
            .load_secret(&peer_unattended_vault_key(&ep))
            .await
            .expect("check raw vault")
            .is_none()
    );
}

#[tokio::test]
async fn refresh_presence_hydrates_cached_flags_without_exposing_plaintext() {
    let vault = Arc::new(MemoryVault::default());
    let ep_saved = EndpointIdentity::parse("c".repeat(64)).expect("ep saved");
    let ep_missing = EndpointIdentity::parse("d".repeat(64)).expect("ep missing");
    vault
        .store_secret(&peer_unattended_vault_key(&ep_saved), b"pw-9988")
        .await
        .expect("seed vault");

    let store = PeerCredentialStore::new(vault);
    assert!(!store.has_saved_password_cached(&ep_saved));
    store
        .refresh_presence_for_endpoints(&[ep_saved.clone(), ep_missing.clone()])
        .await;
    assert!(store.has_saved_password_cached(&ep_saved));
    assert!(!store.has_saved_password_cached(&ep_missing));
}

#[tokio::test]
async fn store_rejects_blank_password() {
    let vault = Arc::new(MemoryVault::default());
    let store = PeerCredentialStore::new(vault);
    let ep = EndpointIdentity::parse("e".repeat(64)).expect("ep");
    assert!(store.store_unattended_password(&ep, "   ").await.is_err());
    assert!(!store.has_saved_password_cached(&ep));
}
