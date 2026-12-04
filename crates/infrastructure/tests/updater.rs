//! 应用内签名自更新基础设施外置回归测试：覆盖 Ed25519 信封验签、清单安全策略、
//! 流式下载 SHA-256 校验、取消与陈旧 `.old` 清理。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use nndesk_infrastructure::updater::{
    ALLOWED_DOWNLOAD_URL_PREFIX, SignedEnvelopeV1, UpdateArchiveFormat, UpdateManifestV1,
    UpdatePlatformAsset, cleanup_stale_update_files, download_and_verify_archive,
    fetch_signed_manifest, parse_and_validate_manifest, parse_and_verify_envelope,
    verifying_key_from_base64,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// 构造确定性测试 Ed25519 密钥对，绝不依赖系统随机数波动。
fn test_signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

/// 将指定载荷字节按 `SignedEnvelopeV1` 协议签名封装为 JSON 字节流。
fn sign_payload_envelope(key: &SigningKey, payload_bytes: &[u8]) -> Vec<u8> {
    let signature = key.sign(payload_bytes);
    let envelope = SignedEnvelopeV1 {
        schema_version: 1,
        algorithm: "Ed25519".to_owned(),
        payload: STANDARD.encode(payload_bytes),
        signature: STANDARD.encode(signature.to_bytes()),
    };
    serde_json::to_vec(&envelope).expect("serialize envelope")
}

/// 计算字节切片的 64 位小写 SHA-256 十六进制摘要。
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 构造合法的三平台测试更新清单。
fn sample_manifest(version: &str, paused: bool, prefix: &str, archive_bytes: &[u8]) -> Vec<u8> {
    let tag = format!("v{version}");
    let digest = sha256_hex(archive_bytes);
    let size = archive_bytes.len() as u64;
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "windows-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-windows-x86_64.zip"),
            sha256: digest.clone(),
            size,
            archive_format: "zip".to_owned(),
        },
    );
    platforms.insert(
        "macos-aarch64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-macos-aarch64.tar.gz"),
            sha256: digest.clone(),
            size,
            archive_format: "tar.gz".to_owned(),
        },
    );
    platforms.insert(
        "linux-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-linux-x86_64.tar.gz"),
            sha256: digest,
            size,
            archive_format: "tar.gz".to_owned(),
        },
    );

    let manifest = UpdateManifestV1 {
        schema_version: 1,
        app: "nndesk".to_owned(),
        version: version.to_owned(),
        release_tag: tag,
        published_at: "2026-12-04T06:00:00Z".to_owned(),
        notes: "修复远程画质与连接稳定性".to_owned(),
        paused,
        platforms,
    };
    serde_json::to_vec(&manifest).expect("serialize manifest")
}

#[test]
fn signed_envelope_verifies_valid_signature_and_rejects_tampering() {
    let signing_key = test_signing_key(7);
    let pub_b64 = STANDARD.encode(signing_key.verifying_key().to_bytes());
    let verifying_key = verifying_key_from_base64(&pub_b64).expect("parse pubkey");

    let payload = br#"{"schema_version":1,"app":"nndesk"}"#;
    let raw_envelope = sign_payload_envelope(&signing_key, payload);
    let verified = parse_and_verify_envelope(&raw_envelope, &verifying_key).expect("verify ok");
    assert_eq!(verified.raw_payload.as_ref(), payload);

    // 篡改载荷必须被 Ed25519 验签拒绝。
    let mut tampered: SignedEnvelopeV1 = serde_json::from_slice(&raw_envelope).unwrap();
    tampered.payload = STANDARD.encode(br#"{"schema_version":1,"app":"evil"}"#);
    let tampered_bytes = serde_json::to_vec(&tampered).unwrap();
    assert!(parse_and_verify_envelope(&tampered_bytes, &verifying_key).is_err());

    // 更换公钥必须验签失败。
    let wrong_key = test_signing_key(9).verifying_key();
    assert!(parse_and_verify_envelope(&raw_envelope, &wrong_key).is_err());
}

#[test]
fn manifest_policy_enforces_semver_pause_and_url_allowlist() {
    let archive = b"dummy-archive-content";
    let prefix = ALLOWED_DOWNLOAD_URL_PREFIX.trim_end_matches('/');

    // 更高版本通过校验并返回对应平台产物。
    let newer = sample_manifest("0.2.0", false, prefix, archive);
    let release = parse_and_validate_manifest(&newer, "0.1.0", "windows-x86_64", prefix)
        .expect("valid manifest")
        .expect("should offer 0.2.0");
    assert_eq!(release.version, "0.2.0");
    assert_eq!(release.archive_format, UpdateArchiveFormat::Zip);

    // 同版本或旧版本返回 None（不触发降级或重复升级）。
    assert!(
        parse_and_validate_manifest(&newer, "0.2.0", "windows-x86_64", prefix)
            .expect("same version ok")
            .is_none()
    );
    assert!(
        parse_and_validate_manifest(&newer, "0.3.0", "windows-x86_64", prefix)
            .expect("older version ok")
            .is_none()
    );

    // paused=true 必须静默不推送。
    let paused = sample_manifest("0.2.0", true, prefix, archive);
    assert!(
        parse_and_validate_manifest(&paused, "0.1.0", "windows-x86_64", prefix)
            .expect("paused ok")
            .is_none()
    );

    // 非官方域名下载地址必须被拒绝。
    let evil = sample_manifest("0.2.0", false, "https://evil.example.com/dl", archive);
    assert!(parse_and_validate_manifest(&evil, "0.1.0", "windows-x86_64", prefix).is_err());
}

#[tokio::test]
async fn fetch_and_download_verifies_sha256_progress_and_cancellation() {
    let signing_key = test_signing_key(42);
    let verifying_key = signing_key.verifying_key();
    let archive_payload = vec![0x5Au8; 16 * 1024];

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let manifest_payload = sample_manifest(
        "0.2.0",
        false,
        &format!("{base_url}/releases/download"),
        &archive_payload,
    );
    let envelope_bytes = sign_payload_envelope(&signing_key, &manifest_payload);

    let server_envelope = envelope_bytes.clone();
    let server_archive = archive_payload.clone();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let env_body = server_envelope.clone();
            let bin_body = server_archive.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let n = socket.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let body = if req.contains("manifest.json") {
                    env_body
                } else {
                    bin_body
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build test client");
    let release = fetch_signed_manifest(
        &client,
        &format!("{base_url}/manifest.json"),
        &verifying_key,
        "0.1.0",
        "windows-x86_64",
        &format!("{base_url}/releases/download"),
    )
    .await
    .expect("fetch manifest")
    .expect("has update");

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cancel = Arc::new(AtomicBool::new(false));
    let mut last_received = 0u64;
    let (staging_dir, archive_path) = download_and_verify_archive(
        &client,
        &release,
        temp_dir.path(),
        Arc::clone(&cancel),
        |received, total| {
            assert_eq!(total, archive_payload.len() as u64);
            last_received = received;
        },
    )
    .await
    .expect("download and verify");
    assert_eq!(last_received, archive_payload.len() as u64);
    assert!(archive_path.is_file());
    assert!(staging_dir.is_dir());

    // 预置取消标志必须立即中止且不残留暂存目录。
    let canceled = Arc::new(AtomicBool::new(true));
    assert!(
        download_and_verify_archive(&client, &release, temp_dir.path(), canceled, |_, _| {},)
            .await
            .is_err()
    );

    // 验证陈旧 .old 备份与暂存目录清理。
    let fake_exe = temp_dir.path().join("nnDesk.exe");
    let fake_old = temp_dir.path().join("nnDesk.exe.old");
    fs::write(&fake_exe, b"new").unwrap();
    fs::write(&fake_old, b"old").unwrap();
    let updates_root = temp_dir.path().join("updates");
    fs::create_dir_all(updates_root.join("staging/old-run")).unwrap();
    fs::create_dir_all(updates_root.join("apply")).unwrap();
    cleanup_stale_update_files(&updates_root, Some(&fake_exe));
    assert!(fake_exe.exists());
    assert!(!fake_old.exists());
    assert!(!updates_root.join("staging").exists());
    assert!(!updates_root.join("apply").exists());

    server.abort();
    assert!(!cancel.load(Ordering::Acquire));
}
