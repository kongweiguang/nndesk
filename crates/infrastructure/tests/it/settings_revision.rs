//! TOML 设置存储集成测试：验证乐观 `revision` 并发门禁、原子替换、损坏与未来版本保护及目录解析规则。
//!
//! @author kongweiguang

use std::{error::Error, fs, path::PathBuf};

use chrono::{SubsecRound, Utc};
use nndesk_application::{
    AppError,
    ports::{
        storage::{
            AppSettings, DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS, LanguagePreference, SettingsStore,
            ThemePreference,
        },
        transport::RelayPolicy,
    },
};
use nndesk_domain::{AccessMode, EndpointIdentity, PinRotationPolicy, StreamProfile, TrustRecord};
use nndesk_infrastructure::{
    DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME, SettingsRecoveryState,
    TomlSettingsStore, supported_settings_schema_version,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

/// 验证首次加载返回默认值、保存按 `revision` 递增且所有 DTO 字段无损往返。
#[tokio::test]
async fn settings_roundtrip_and_revision_increment() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    assert_eq!(
        store.inspect_recovery_state().await?,
        SettingsRecoveryState::NotInitialized
    );

    let initial = store.load().await?;
    assert_eq!(initial, AppSettings::default());
    assert_eq!(initial.revision, 0);

    let mut updated = initial.clone();
    updated.theme = ThemePreference::Dark;
    updated.language = LanguagePreference::EnUs;
    updated.reduce_motion = true;
    updated.device_name = "Studio-PC".to_owned();
    updated.relay_policy = RelayPolicy::Custom(vec!["https://relay.example.internal".to_owned()]);
    updated.custom_relay_cap_bitrate_kbps = 24_000;
    updated.default_profile = StreamProfile::office_true_color();
    updated.launch_on_startup = true;
    updated.launch_minimized_on_startup = false;
    updated.enable_lan_discovery = false;
    updated.access_policy.allow_unattended = true;
    updated.access_policy.pin_rotation = PinRotationPolicy::EveryMinutes(15);
    updated.access_policy.upsert_trust(TrustRecord {
        peer_endpoint: EndpointIdentity::parse("trusted-peer-001122")?,
        display_name: "MacBook Pro".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now().trunc_subsecs(3),
        expires_at: None,
        revoked: false,
    });

    let saved = store.save_if_revision_matches(&updated, 0).await?;
    assert_eq!(saved.revision, 1);

    let reloaded = store.load().await?;
    assert_eq!(reloaded, saved);
    assert_eq!(
        store.inspect_recovery_state().await?,
        SettingsRecoveryState::Healthy { revision: 1 }
    );

    // 确认原子写入后目录内未残留临时文件。
    let leftovers: Vec<_> = fs::read_dir(dir.path())?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    Ok(())
}

/// 验证过期 `expected_revision` 被门禁拒绝并返回 `AppError::Conflict`，绝不覆写磁盘较新版本。
#[tokio::test]
async fn settings_rejects_stale_revision_without_clobbering_disk() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    let mut first = store.load().await?;
    first.device_name = "Revision-1-Host".to_owned();
    let v1 = store.save_if_revision_matches(&first, 0).await?;
    assert_eq!(v1.revision, 1);

    let mut stale_writer = v1.clone();
    stale_writer.device_name = "Stale-Writer".to_owned();
    let conflict = store
        .save_if_revision_matches(&stale_writer, 0)
        .await
        .err()
        .ok_or("过期 revision 写入必须返回冲突")?;
    assert!(matches!(conflict, AppError::Conflict(_)));

    let after = store.load().await?;
    assert_eq!(after.revision, 1);
    assert_eq!(after.device_name, "Revision-1-Host");
    Ok(())
}

/// 验证损坏的 `settings.toml` 进入只读恢复态且读写均绝不覆盖用户原文件。
#[tokio::test]
async fn settings_corrupt_file_enters_recovery_and_preserves_original() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    let broken_content = "schema_version = 1\n[broken_toml ===\n";
    fs::write(store.settings_path(), broken_content)?;

    let recovery = store.inspect_recovery_state().await?;
    assert!(matches!(
        recovery,
        SettingsRecoveryState::Corrupt {
            original_preserved: true,
            ..
        }
    ));

    assert!(store.load().await.is_err());
    assert!(
        store
            .save_if_revision_matches(&AppSettings::default(), 0)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(store.settings_path())?, broken_content);
    Ok(())
}

/// 验证未知未来 `schema_version` 被明确识别为不支持的未来版本，拒绝覆盖原配置文件。
#[tokio::test]
async fn settings_future_schema_version_fails_closed_without_overwrite() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    let future_toml = "schema_version = 99\nrevision = 42\nfuture_only_field = \"keep-me\"\n";
    fs::write(store.settings_path(), future_toml)?;

    let recovery = store.inspect_recovery_state().await?;
    assert_eq!(
        recovery,
        SettingsRecoveryState::UnsupportedFutureVersion {
            path: store.settings_path().to_path_buf(),
            found_version: 99,
            supported_version: supported_settings_schema_version(),
            original_preserved: true,
        }
    );

    let load_err = store
        .load()
        .await
        .err()
        .ok_or("未来 schema 版本加载必须报错")?;
    assert!(load_err.to_string().contains("v99"));

    assert!(
        store
            .save_if_revision_matches(&AppSettings::default(), 42)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(store.settings_path())?, future_toml);
    Ok(())
}

/// 验证 `NNDESK_CONFIG_ROOT` 覆写优先于正式 `~/.nndesk` 与开发 `~/.nndesk-dev` 默认目录解析。
#[test]
fn data_dir_layout_resolves_env_override_and_build_defaults() -> TestResult {
    let home = PathBuf::from("C:/Users/tester");
    let custom = DataDirLayout::resolve_with_inputs(
        Some("C:/isolated/nndesk-test"),
        Some(home.clone()),
        true,
    )?;
    assert_eq!(
        custom.root(),
        PathBuf::from("C:/isolated/nndesk-test").as_path()
    );

    let dev = DataDirLayout::resolve_with_inputs(None, Some(home.clone()), true)?;
    assert_eq!(dev.root(), home.join(DEV_DATA_DIR_NAME).as_path());

    let release = DataDirLayout::resolve_with_inputs(Some("   "), Some(home.clone()), false)?;
    assert_eq!(release.root(), home.join(RELEASE_DATA_DIR_NAME).as_path());
    Ok(())
}

/// 验证 v1 旧 `settings.toml`（不含语言、静默自启与自建中继码率上限字段）可无损迁移为 v3：
/// `launch_minimized_on_startup` 统一默认开启为 `true`，`language` 默认 `System`，`custom_relay_cap_bitrate_kbps` 默认 `16_000`。
#[tokio::test]
async fn settings_v1_migrates_to_v3_with_silent_autostart_and_system_language() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;
    assert_eq!(supported_settings_schema_version(), 3);

    let v1_toml = r#"
schema_version = 1
revision = 5
theme = "dark"
reduce_motion = false
device_name = "Legacy-PC"
launch_on_startup = true
enable_lan_discovery = true

[relay_policy]
mode = "default_n0"

[default_profile]
quality_preset = "balanced"
target_fps = 60
min_bitrate_kbps = 2000
max_bitrate_kbps = 45000
preferred_codec = "hevc"
chroma = "yuv420"
color_depth = "bit8"
cursor_mode = "desktop_local"
audio_enabled = true
clipboard_sync = true

[access_policy]
allow_incoming = true
allow_unattended = false
require_confirmation_for_untrusted = true
default_access_mode = "full_control"
max_auth_failures_before_lockout = 5
base_lockout_secs = 30
max_lockout_secs = 600
trusted_peers = []

[access_policy.pin_rotation]
kind = "disabled"
"#;
    fs::write(store.settings_path(), v1_toml)?;

    let loaded = store.load().await?;
    assert_eq!(loaded.revision, 5);
    assert!(loaded.launch_on_startup);
    assert!(
        loaded.launch_minimized_on_startup,
        "v1 旧配置迁移至 v3 时必须默认开启静默自启"
    );
    assert_eq!(loaded.language, LanguagePreference::System);
    assert_eq!(
        loaded.custom_relay_cap_bitrate_kbps,
        DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS
    );

    let saved = store.save_if_revision_matches(&loaded, 5).await?;
    assert_eq!(saved.revision, 6);
    let raw_v3 = fs::read_to_string(store.settings_path())?;
    assert!(raw_v3.contains("schema_version = 3"));
    assert!(raw_v3.contains("launch_minimized_on_startup = true"));
    assert!(raw_v3.contains("language = \"system\""));
    assert!(raw_v3.contains("custom_relay_cap_bitrate_kbps = 16000"));
    Ok(())
}

/// 验证 v2 配置（发布前自动迁移可能记录 `launch_minimized_on_startup = false`）升级至 v3 时统一默认静默自启，
/// 而落盘为 v3 后显式设置的 `launch_minimized_on_startup = false` 与 `language = "en_us"` 会永久保留。
#[tokio::test]
async fn settings_v2_migrates_to_v3_and_v3_preserves_explicit_preferences() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    let v2_toml = r#"
schema_version = 2
revision = 8
theme = "light"
reduce_motion = false
device_name = "PreRelease-PC"
launch_on_startup = true
launch_minimized_on_startup = false
enable_lan_discovery = true
custom_relay_cap_bitrate_kbps = 20000

[relay_policy]
mode = "default_n0"

[default_profile]
quality_preset = "balanced"
target_fps = 60
min_bitrate_kbps = 2000
max_bitrate_kbps = 45000
preferred_codec = "hevc"
chroma = "yuv420"
color_depth = "bit8"
cursor_mode = "desktop_local"
audio_enabled = true
clipboard_sync = true

[access_policy]
allow_incoming = true
allow_unattended = false
require_confirmation_for_untrusted = true
default_access_mode = "full_control"
max_auth_failures_before_lockout = 5
base_lockout_secs = 30
max_lockout_secs = 600
trusted_peers = []

[access_policy.pin_rotation]
kind = "disabled"
"#;
    fs::write(store.settings_path(), v2_toml)?;

    let migrated = store.load().await?;
    assert_eq!(migrated.revision, 8);
    assert!(
        migrated.launch_minimized_on_startup,
        "v2 升级至 v3 时必须默认开启静默自启"
    );
    assert_eq!(migrated.language, LanguagePreference::System);
    assert_eq!(migrated.custom_relay_cap_bitrate_kbps, 20_000);

    // 显式写入 v3 后再次读取，false 与 en_us 必须无损保留。
    let mut v3_explicit = migrated.clone();
    v3_explicit.launch_minimized_on_startup = false;
    v3_explicit.language = LanguagePreference::EnUs;
    let saved = store.save_if_revision_matches(&v3_explicit, 8).await?;
    assert_eq!(saved.revision, 9);
    let raw_v3 = fs::read_to_string(store.settings_path())?;
    assert!(raw_v3.contains("schema_version = 3"));
    assert!(raw_v3.contains("launch_minimized_on_startup = false"));
    assert!(raw_v3.contains("language = \"en_us\""));

    let reloaded = store.load().await?;
    assert!(!reloaded.launch_minimized_on_startup);
    assert_eq!(reloaded.language, LanguagePreference::EnUs);
    assert_eq!(reloaded.custom_relay_cap_bitrate_kbps, 20_000);
    Ok(())
}

/// 验证自建中继码率上限越界时拒绝写盘并保留原文件；`schema_version = 4` 按未知未来版本失败关闭。
#[tokio::test]
async fn settings_rejects_out_of_range_custom_relay_cap_and_v4_future_schema() -> TestResult {
    let dir = tempdir()?;
    let store = TomlSettingsStore::in_root(dir.path())?;

    let min_valid = AppSettings {
        custom_relay_cap_bitrate_kbps: 1_000,
        ..AppSettings::default()
    };
    let saved_min = store.save_if_revision_matches(&min_valid, 0).await?;
    assert_eq!(saved_min.custom_relay_cap_bitrate_kbps, 1_000);

    let too_low = AppSettings {
        custom_relay_cap_bitrate_kbps: 999,
        ..AppSettings::default()
    };
    assert!(
        store
            .save_if_revision_matches(&too_low, saved_min.revision)
            .await
            .is_err()
    );

    let too_high = AppSettings {
        custom_relay_cap_bitrate_kbps: 50_001,
        ..AppSettings::default()
    };
    assert!(
        store
            .save_if_revision_matches(&too_high, saved_min.revision)
            .await
            .is_err()
    );

    let v4_toml = "schema_version = 4\nrevision = 7\n";
    fs::write(store.settings_path(), v4_toml)?;
    assert!(matches!(
        store.inspect_recovery_state().await?,
        SettingsRecoveryState::UnsupportedFutureVersion {
            found_version: 4,
            supported_version: 3,
            original_preserved: true,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(store.settings_path())?, v4_toml);
    Ok(())
}
