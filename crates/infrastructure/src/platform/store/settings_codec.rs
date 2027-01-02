//! TOML 配置文件无镜像编解码与 schema 迁移层。
//!
//! 设计原因与约束：
//! - 直接基于 `AppSettings` 与 `toml::Value` 编解码，消除 1:1 镜像 DTO 结构体与 9 组手工 `From` 胶水；
//! - 以声明式 `enum_codec!` 宏消除重复字符串映射表，并严格保留既有 v1/v2/v3 `settings.toml`
//!   磁盘键名、`snake_case` 枚举值与 `tag` 格式，确保 100% 向后兼容；
//! - 遇到未知未来 `schema_version` 或多余未知字段时 fail-closed 报错并保留原文件，绝不静默覆盖用户配置。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_application::ports::{
    storage::{
        AppSettings, DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS, LanguagePreference,
        MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS, MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS, ThemePreference,
    },
    transport::RelayPolicy,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, BitrateMode, ChromaSubsampling, ColorDepth, CursorMode,
    EndpointIdentity, PinRotationPolicy, QualityPreset, StreamProfile, TrustRecord, VideoCodecKind,
};
use toml::{Value, map::Map};

use crate::error::InfraError;

/// 当前 `settings.toml` 支持的最高 schema 版本号（v3 新增界面语言偏好并统一默认开启静默自启，兼容读取 v1/v2）。
pub const CURRENT_SETTINGS_SCHEMA_VERSION: u32 = 3;

/// 生成双向稳定 `snake_case` 枚举编解码函数，避免手写两份对称 `match` 表。
macro_rules! enum_codec {
    ($enc:ident, $dec:ident, $ty:path, $label:expr, { $($variant:path => $str:expr),+ $(,)? }) => {
        fn $enc(value: $ty) -> &'static str {
            match value { $($variant => $str,)+ }
        }
        fn $dec(raw: &str) -> Result<$ty, String> {
            match raw {
                $($str => Ok($variant),)+
                other => Err(format!("未知的 {}：{other}", $label)),
            }
        }
    };
}

enum_codec!(enc_theme, dec_theme, ThemePreference, "theme", {
    ThemePreference::Light => "light",
    ThemePreference::Dark => "dark",
    ThemePreference::System => "system",
});
enum_codec!(enc_lang, dec_lang, LanguagePreference, "language", {
    LanguagePreference::System => "system",
    LanguagePreference::ZhCn => "zh_cn",
    LanguagePreference::EnUs => "en_us",
});
enum_codec!(enc_preset, dec_preset, QualityPreset, "quality_preset", {
    QualityPreset::UltraHdr => "ultra_hdr",
    QualityPreset::OfficeTrueColor => "office_true_color",
    QualityPreset::Balanced => "balanced",
    QualityPreset::LowLatencyGame => "low_latency_game",
    QualityPreset::Custom => "custom",
});
enum_codec!(enc_codec, dec_codec, VideoCodecKind, "preferred_codec", {
    VideoCodecKind::H264 => "h264",
    VideoCodecKind::Hevc => "hevc",
    VideoCodecKind::Av1 => "av1",
});
enum_codec!(enc_chroma, dec_chroma, ChromaSubsampling, "chroma", {
    ChromaSubsampling::Yuv420 => "yuv420",
    ChromaSubsampling::Yuv444 => "yuv444",
});
enum_codec!(enc_depth, dec_depth, ColorDepth, "color_depth", {
    ColorDepth::Bit8 => "bit8",
    ColorDepth::Bit10 => "bit10",
});
enum_codec!(enc_cursor, dec_cursor, CursorMode, "cursor_mode", {
    CursorMode::Smart => "smart",
    CursorMode::DesktopLocal => "desktop_local",
    CursorMode::RemoteRendered => "remote_rendered",
    CursorMode::GameRelativeLocked => "game_relative_locked",
});
enum_codec!(enc_bitrate, dec_bitrate, BitrateMode, "bitrate_mode", {
    BitrateMode::Auto => "auto",
    BitrateMode::Preset => "preset",
    BitrateMode::Custom => "custom",
});
enum_codec!(enc_access, dec_access, AccessMode, "access_mode", {
    AccessMode::FullControl => "full_control",
    AccessMode::ViewOnly => "view_only",
});

/// 先校验 `schema_version` 并执行 `v1/v2 -> v3` 原地值迁移，再直接解码为 `AppSettings`。
pub(crate) fn parse_settings_toml(raw: &str, path_label: &str) -> Result<AppSettings, InfraError> {
    let corrupt = |reason: String| InfraError::CorruptConfiguration {
        path: path_label.to_owned(),
        reason,
    };
    let mut root: Value =
        toml::from_str(raw).map_err(|err| corrupt(format!("TOML 语法或结构无效：{err}")))?;
    let table = root
        .as_table_mut()
        .ok_or_else(|| corrupt("配置根必须是 TOML 表".to_owned()))?;
    let version_raw = table
        .get("schema_version")
        .and_then(Value::as_integer)
        .ok_or_else(|| corrupt("缺少必需字段 schema_version".to_owned()))?;
    let version = u32::try_from(version_raw)
        .map_err(|_| corrupt(format!("schema_version 超出合法范围：{version_raw}")))?;
    if version > CURRENT_SETTINGS_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "settings.toml 配置文件",
            found: version,
            supported: CURRENT_SETTINGS_SCHEMA_VERSION,
        });
    }
    if version == 0 {
        return Err(corrupt("schema_version 不能为 0".to_owned()));
    }
    // 兼容迁移：v1/v2 旧用户统一默认开启静默自启；保存为 v3 后保留用户显式关闭选择。
    if version < 3 {
        table.insert("launch_minimized_on_startup".into(), Value::Boolean(true));
    } else {
        table
            .entry("launch_minimized_on_startup")
            .or_insert(Value::Boolean(true));
    }
    table
        .entry("language")
        .or_insert_with(|| Value::String("system".to_owned()));
    table
        .entry("custom_relay_cap_bitrate_kbps")
        .or_insert(Value::Integer(i64::from(
            DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS,
        )));
    let settings = decode_settings(table).map_err(&corrupt)?;
    validate_app_settings(&settings).map_err(|err| corrupt(err.to_string()))?;
    Ok(settings)
}

/// 将领域/应用设置直接编码为带最新 `schema_version` 与指定 `revision` 的格式化 TOML 文本。
pub(crate) fn encode_settings_toml(
    settings: &AppSettings,
    next_revision: u64,
) -> Result<String, InfraError> {
    validate_app_settings(settings)?;
    let relay = match &settings.relay_policy {
        RelayPolicy::DefaultN0 => Map::from_iter([("mode".into(), "default_n0".into())]),
        RelayPolicy::Disabled => Map::from_iter([("mode".into(), "disabled".into())]),
        RelayPolicy::Custom(urls) => Map::from_iter([
            ("mode".into(), "custom".into()),
            (
                "urls".into(),
                Value::Array(urls.iter().cloned().map(Value::String).collect()),
            ),
        ]),
    };
    let p = &settings.default_profile;
    let profile = Map::from_iter([
        ("quality_preset".into(), enc_preset(p.quality_preset).into()),
        ("target_fps".into(), i64::from(p.target_fps).into()),
        (
            "min_bitrate_kbps".into(),
            i64::from(p.min_bitrate_kbps).into(),
        ),
        (
            "max_bitrate_kbps".into(),
            i64::from(p.max_bitrate_kbps).into(),
        ),
        (
            "preferred_codec".into(),
            enc_codec(p.preferred_codec).into(),
        ),
        ("chroma".into(), enc_chroma(p.chroma).into()),
        ("color_depth".into(), enc_depth(p.color_depth).into()),
        ("cursor_mode".into(), enc_cursor(p.cursor_mode).into()),
        ("audio_enabled".into(), p.audio_enabled.into()),
        ("clipboard_sync".into(), p.clipboard_sync.into()),
        ("bitrate_mode".into(), enc_bitrate(p.bitrate_mode).into()),
    ]);
    let ap = &settings.access_policy;
    let pin = match ap.pin_rotation {
        PinRotationPolicy::Disabled => Map::from_iter([("kind".into(), "disabled".into())]),
        PinRotationPolicy::PerSession => Map::from_iter([("kind".into(), "per_session".into())]),
        PinRotationPolicy::EveryMinutes(m) => Map::from_iter([
            ("kind".into(), "every_minutes".into()),
            ("minutes".into(), i64::from(m).into()),
        ]),
    };
    let peers = ap
        .trusted_peers
        .iter()
        .map(|r| {
            let mut m = Map::from_iter([
                ("peer_endpoint".into(), r.peer_endpoint.as_str().into()),
                ("display_name".into(), r.display_name.clone().into()),
                ("granted_mode".into(), enc_access(r.granted_mode).into()),
                ("trusted_at".into(), r.trusted_at.to_rfc3339().into()),
                ("revoked".into(), r.revoked.into()),
            ]);
            if let Some(exp) = r.expires_at {
                m.insert("expires_at".into(), exp.to_rfc3339().into());
            }
            Value::Table(m)
        })
        .collect();
    let access = Map::from_iter([
        ("allow_incoming".into(), ap.allow_incoming.into()),
        ("allow_unattended".into(), ap.allow_unattended.into()),
        (
            "allow_same_account_takeover".into(),
            ap.allow_same_account_takeover.into(),
        ),
        (
            "require_confirmation_for_untrusted".into(),
            ap.require_confirmation_for_untrusted.into(),
        ),
        (
            "default_access_mode".into(),
            enc_access(ap.default_access_mode).into(),
        ),
        ("pin_rotation".into(), Value::Table(pin)),
        (
            "max_auth_failures_before_lockout".into(),
            i64::from(ap.max_auth_failures_before_lockout).into(),
        ),
        (
            "base_lockout_secs".into(),
            (ap.base_lockout_secs as i64).into(),
        ),
        (
            "max_lockout_secs".into(),
            (ap.max_lockout_secs as i64).into(),
        ),
        ("trusted_peers".into(), Value::Array(peers)),
    ]);
    let doc = Map::from_iter([
        (
            "schema_version".into(),
            i64::from(CURRENT_SETTINGS_SCHEMA_VERSION).into(),
        ),
        ("revision".into(), Value::Integer(next_revision as i64)),
        ("theme".into(), enc_theme(settings.theme).into()),
        ("language".into(), enc_lang(settings.language).into()),
        ("reduce_motion".into(), settings.reduce_motion.into()),
        ("device_name".into(), settings.device_name.trim().into()),
        (
            "launch_on_startup".into(),
            settings.launch_on_startup.into(),
        ),
        (
            "launch_minimized_on_startup".into(),
            settings.launch_minimized_on_startup.into(),
        ),
        (
            "enable_lan_discovery".into(),
            settings.enable_lan_discovery.into(),
        ),
        ("relay_policy".into(), Value::Table(relay)),
        (
            "custom_relay_cap_bitrate_kbps".into(),
            i64::from(settings.custom_relay_cap_bitrate_kbps).into(),
        ),
        ("default_profile".into(), Value::Table(profile)),
        ("access_policy".into(), Value::Table(access)),
    ]);
    toml::to_string_pretty(&Value::Table(doc)).map_err(|err| InfraError::InvalidInput {
        field: "settings",
        reason: format!("序列化 TOML 失败：{err}"),
    })
}

/// 在落盘前统一校验应用设置的所有领域不变量，避免把非法参数写入磁盘。
pub(crate) fn validate_app_settings(settings: &AppSettings) -> Result<(), InfraError> {
    let name = settings.device_name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(InfraError::invalid_input(
            "device_name",
            "设备名称长度必须在 1 到 64 个字符之间",
        ));
    }
    if let RelayPolicy::Custom(urls) = &settings.relay_policy
        && (urls.is_empty() || urls.iter().any(|url| url.trim().is_empty()))
    {
        return Err(InfraError::invalid_input(
            "relay_policy",
            "自定义中继列表不能为空且不得包含空白地址",
        ));
    }
    if !(MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS..=MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS)
        .contains(&settings.custom_relay_cap_bitrate_kbps)
    {
        return Err(InfraError::invalid_input(
            "custom_relay_cap_bitrate_kbps",
            format!(
                "自建中继码率上限必须在 {MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS}–{MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS} kbps（{}–{} Mbps）之间",
                MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS / 1_000,
                MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS / 1_000
            ),
        ));
    }
    settings
        .default_profile
        .validate()
        .map_err(|e| InfraError::invalid_input("default_profile", e.to_string()))?;
    settings
        .access_policy
        .validate()
        .map_err(|e| InfraError::invalid_input("access_policy", e.to_string()))?;
    Ok(())
}

fn check_keys(t: &Map<String, Value>, allowed: &[&str], scope: &str) -> Result<(), String> {
    match t.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(bad) => Err(format!("{scope} 包含未知字段：{bad}")),
        None => Ok(()),
    }
}
fn req_str<'a>(t: &'a Map<String, Value>, k: &str) -> Result<&'a str, String> {
    t.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("缺少或非法的字符串字段：{k}"))
}
fn req_bool(t: &Map<String, Value>, k: &str) -> Result<bool, String> {
    t.get(k)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("缺少或非法的布尔字段：{k}"))
}
fn req_u64(t: &Map<String, Value>, k: &str) -> Result<u64, String> {
    let raw = t
        .get(k)
        .and_then(Value::as_integer)
        .ok_or_else(|| format!("缺少或非法的整数字段：{k}"))?;
    u64::try_from(raw).map_err(|_| format!("字段 {k} 不能为负数：{raw}"))
}
fn req_u32(t: &Map<String, Value>, k: &str) -> Result<u32, String> {
    u32::try_from(req_u64(t, k)?).map_err(|_| format!("字段 {k} 超出 u32 范围"))
}
fn req_u16(t: &Map<String, Value>, k: &str) -> Result<u16, String> {
    u16::try_from(req_u64(t, k)?).map_err(|_| format!("字段 {k} 超出 u16 范围"))
}
fn req_tbl<'a>(t: &'a Map<String, Value>, k: &str) -> Result<&'a Map<String, Value>, String> {
    t.get(k)
        .and_then(Value::as_table)
        .ok_or_else(|| format!("缺少或非法的表字段：{k}"))
}
fn parse_utc(raw: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| format!("时间戳格式无效（{raw}）：{err}"))
}

fn decode_settings(t: &Map<String, Value>) -> Result<AppSettings, String> {
    check_keys(
        t,
        &[
            "schema_version",
            "revision",
            "theme",
            "language",
            "reduce_motion",
            "device_name",
            "launch_on_startup",
            "launch_minimized_on_startup",
            "enable_lan_discovery",
            "relay_policy",
            "custom_relay_cap_bitrate_kbps",
            "default_profile",
            "access_policy",
        ],
        "settings",
    )?;
    let relay_t = req_tbl(t, "relay_policy")?;
    let relay_policy = match req_str(relay_t, "mode")? {
        "default_n0" => {
            check_keys(relay_t, &["mode"], "relay_policy")?;
            RelayPolicy::DefaultN0
        }
        "disabled" => {
            check_keys(relay_t, &["mode"], "relay_policy")?;
            RelayPolicy::Disabled
        }
        "custom" => {
            check_keys(relay_t, &["mode", "urls"], "relay_policy")?;
            let arr = relay_t
                .get("urls")
                .and_then(Value::as_array)
                .ok_or("relay_policy.urls 必须是字符串数组")?;
            RelayPolicy::Custom(
                arr.iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or("relay_policy.urls 含非字符串元素")
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        other => return Err(format!("未知的 relay_policy.mode：{other}")),
    };
    let pt = req_tbl(t, "default_profile")?;
    check_keys(
        pt,
        &[
            "quality_preset",
            "target_fps",
            "min_bitrate_kbps",
            "max_bitrate_kbps",
            "preferred_codec",
            "chroma",
            "color_depth",
            "cursor_mode",
            "audio_enabled",
            "clipboard_sync",
            "bitrate_mode",
        ],
        "default_profile",
    )?;
    let default_profile = StreamProfile {
        quality_preset: dec_preset(req_str(pt, "quality_preset")?)?,
        target_fps: req_u16(pt, "target_fps")?,
        min_bitrate_kbps: req_u32(pt, "min_bitrate_kbps")?,
        max_bitrate_kbps: req_u32(pt, "max_bitrate_kbps")?,
        preferred_codec: dec_codec(req_str(pt, "preferred_codec")?)?,
        chroma: dec_chroma(req_str(pt, "chroma")?)?,
        color_depth: dec_depth(req_str(pt, "color_depth")?)?,
        cursor_mode: dec_cursor(req_str(pt, "cursor_mode")?)?,
        audio_enabled: req_bool(pt, "audio_enabled")?,
        clipboard_sync: req_bool(pt, "clipboard_sync")?,
        bitrate_mode: dec_bitrate(
            pt.get("bitrate_mode")
                .and_then(Value::as_str)
                .unwrap_or("auto"),
        )?,
    };
    Ok(AppSettings {
        revision: req_u64(t, "revision")?,
        theme: dec_theme(req_str(t, "theme")?)?,
        language: dec_lang(req_str(t, "language")?)?,
        reduce_motion: req_bool(t, "reduce_motion")?,
        device_name: req_str(t, "device_name")?.to_owned(),
        launch_on_startup: req_bool(t, "launch_on_startup")?,
        launch_minimized_on_startup: req_bool(t, "launch_minimized_on_startup")?,
        enable_lan_discovery: req_bool(t, "enable_lan_discovery")?,
        relay_policy,
        custom_relay_cap_bitrate_kbps: req_u32(t, "custom_relay_cap_bitrate_kbps")?,
        default_profile,
        access_policy: decode_access(req_tbl(t, "access_policy")?)?,
    })
}

fn decode_access(t: &Map<String, Value>) -> Result<AccessPolicy, String> {
    check_keys(
        t,
        &[
            "allow_incoming",
            "allow_unattended",
            "allow_same_account_takeover",
            "require_confirmation_for_untrusted",
            "default_access_mode",
            "pin_rotation",
            "max_auth_failures_before_lockout",
            "base_lockout_secs",
            "max_lockout_secs",
            "trusted_peers",
        ],
        "access_policy",
    )?;
    let pin_t = req_tbl(t, "pin_rotation")?;
    let pin_rotation = match req_str(pin_t, "kind")? {
        "disabled" => {
            check_keys(pin_t, &["kind"], "pin_rotation")?;
            PinRotationPolicy::Disabled
        }
        "per_session" => {
            check_keys(pin_t, &["kind"], "pin_rotation")?;
            PinRotationPolicy::PerSession
        }
        "every_minutes" => {
            check_keys(pin_t, &["kind", "minutes"], "pin_rotation")?;
            PinRotationPolicy::EveryMinutes(req_u32(pin_t, "minutes")?)
        }
        other => return Err(format!("未知的 pin_rotation.kind：{other}")),
    };
    let trusted_peers = match t.get("trusted_peers") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                let r = v.as_table().ok_or("trusted_peers 元素必须是表")?;
                check_keys(
                    r,
                    &[
                        "peer_endpoint",
                        "display_name",
                        "granted_mode",
                        "trusted_at",
                        "expires_at",
                        "revoked",
                    ],
                    "trusted_peers[]",
                )?;
                let expires_at = match r.get("expires_at") {
                    None => None,
                    Some(Value::String(s)) => Some(parse_utc(s)?),
                    Some(_) => return Err("expires_at 必须是 RFC3339 字符串".to_owned()),
                };
                Ok(TrustRecord {
                    peer_endpoint: EndpointIdentity::parse(req_str(r, "peer_endpoint")?)
                        .map_err(|e| format!("受信任节点标识无效：{e}"))?,
                    display_name: req_str(r, "display_name")?.to_owned(),
                    granted_mode: dec_access(req_str(r, "granted_mode")?)?,
                    trusted_at: parse_utc(req_str(r, "trusted_at")?)?,
                    expires_at,
                    revoked: req_bool(r, "revoked")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?,
        Some(_) => return Err("trusted_peers 必须是数组".to_owned()),
    };
    Ok(AccessPolicy {
        allow_incoming: req_bool(t, "allow_incoming")?,
        allow_unattended: t
            .get("allow_unattended")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        allow_same_account_takeover: t
            .get("allow_same_account_takeover")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        require_confirmation_for_untrusted: t
            .get("require_confirmation_for_untrusted")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        default_access_mode: dec_access(req_str(t, "default_access_mode")?)?,
        pin_rotation,
        max_auth_failures_before_lockout: req_u32(t, "max_auth_failures_before_lockout")?,
        base_lockout_secs: req_u64(t, "base_lockout_secs")?,
        max_lockout_secs: req_u64(t, "max_lockout_secs")?,
        trusted_peers,
    })
}
