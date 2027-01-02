//! TOML 配置文件无镜像解码子模块：按白名单键严格校验并直接构造领域模型。
//!
//! 设计原因与约束：
//! - 与 `settings_codec/mod.rs` 的编码与迁移入口分离，保持单文件 <= 500 行；
//! - 对未知字段执行 `check_keys` 白名单拦截，维持原 DTO `deny_unknown_fields` 安全边界。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{
    AccessPolicy, EndpointIdentity, PinRotationPolicy, StreamProfile, TrustRecord,
};
use toml::{Value, map::Map};

use super::{
    dec_access, dec_bitrate, dec_chroma, dec_codec, dec_cursor, dec_depth, dec_lang, dec_preset,
    dec_theme,
};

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

/// 严格按字段白名单解码顶层 `settings.toml` 表为 `AppSettings`。
pub(super) fn decode_settings(t: &Map<String, Value>) -> Result<AppSettings, String> {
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

/// 解码入站访问策略与受信任节点列表，缺失的新增安全开关使用向后兼容默认值。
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
