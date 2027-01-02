//! 已确认账号 ID 与 `/auth/me` 不一致时的 fail-closed 回归。
//!
//! @author kongweiguang

use super::*;

#[tokio::test]
async fn confirmed_identity_mismatch_clears_session_instead_of_using_other_users_token() {
    let dir = tempdir().expect("tempdir");
    let mgr = build_account_manager(dir.path()).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind identity mismatch mock");
    let url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept /auth/me");
        let line = read_request_line(&mut stream).await;
        assert!(line.starts_with("GET /api/v1/auth/me"), "line={line}");
        write_json(
            &mut stream,
            "200 OK",
            r#"{"id":"u-bob","username":"bob","device_count":0}"#,
        )
        .await;
    });

    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    let seeded = serde_json::json!({
        "server_url": url,
        "username": "alice",
        "token": "token-alice",
        "user_id": "u-alice",
        "relay_url": null
    })
    .to_string();
    vault
        .store_secret("nndesk/account/session/v1", seeded.as_bytes())
        .await
        .expect("seed confirmed session");

    mgr.restore_saved_session().await;
    server.await.expect("identity mock join");

    assert!(
        !mgr.snapshot().signed_in,
        "token 对应用户变化后不得继续使用旧 AccountScope"
    );
    assert!(
        vault
            .load_secret("nndesk/account/session/v1")
            .await
            .expect("load vault after mismatch")
            .is_none(),
        "身份不匹配的会话不得继续留在 Vault"
    );
    mgr.shutdown().await;
}
