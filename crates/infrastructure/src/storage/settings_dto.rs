//! TOML 配置文件独立 DTO 与应用/领域模型之间的显式边界转换层。
//!
//! 将磁盘持久化格式与内存领域类型解耦，防止内部枚举重构意外破坏用户既有 `settings.toml`，
//! 并在边界处严格校验 `schema_version`、未来版本门禁与领域不变量。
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
    AccessMode, AccessPolicy, BitrateMode, ChromaSubsampling, ColorDepth, EndpointIdentity,
    PinRotationPolicy, QualityPreset, StreamProfile, TrustRecord, VideoCodecKind,
};
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// 当前 `settings.toml` 支持的最高 schema 版本号（v3 新增界面语言偏好并统一默认开启静默自启，兼容读取 v1/v2）。
pub const CURRENT_SETTINGS_SCHEMA_VERSION: u32 = 3;

/// 仅解析文档头部的轻量结构，确保在遇到未知未来 schema 版本时先返回明确的版本不兼容错误。
#[derive(Debug, Deserialize)]
struct SettingsHeaderDto {
    schema_version: Option<u32>,
}

/// 顶层 `settings.toml` 持久化文档 DTO。
///
/// v1/v2 旧配置迁移至 v3 时统一默认开启 `launch_minimized_on_startup = true`（确保既有用户与发布前自动迁移的
/// v2 用户均默认静默驻留托盘），落盘为 v3 后再完整保留用户显式关闭为 `false` 的选择；
/// `language` 缺失时默认 `system`，`custom_relay_cap_bitrate_kbps` 缺失时默认 `16_000` kbps。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsDocumentDto {
    pub schema_version: u32,
    pub revision: u64,
    pub theme: ThemePreferenceDto,
    #[serde(default)]
    pub language: LanguagePreferenceDto,
    pub reduce_motion: bool,
    pub device_name: String,
    pub launch_on_startup: bool,
    #[serde(default = "default_true")]
    pub launch_minimized_on_startup: bool,
    pub enable_lan_discovery: bool,
    pub relay_policy: RelayPolicyDto,
    #[serde(default = "default_custom_relay_cap_bitrate_kbps")]
    pub custom_relay_cap_bitrate_kbps: u32,
    pub default_profile: StreamProfileDto,
    pub access_policy: AccessPolicyDto,
}

/// 外观主题偏好 DTO。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThemePreferenceDto {
    Light,
    Dark,
    System,
}

/// 应用界面语言偏好 DTO。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LanguagePreferenceDto {
    #[default]
    System,
    ZhCn,
    EnUs,
}

/// Iroh 中继策略 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RelayPolicyDto {
    DefaultN0,
    Custom { urls: Vec<String> },
    Disabled,
}

/// 串流码率控制模式 DTO。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BitrateModeDto {
    #[default]
    Auto,
    Preset,
    Custom,
}

/// 默认串流画质配置 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StreamProfileDto {
    pub quality_preset: String,
    pub target_fps: u16,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub preferred_codec: String,
    pub chroma: String,
    pub color_depth: String,
    pub cursor_mode: String,
    pub audio_enabled: bool,
    pub clipboard_sync: bool,
    #[serde(default)]
    pub bitrate_mode: BitrateModeDto,
}

/// 临时 PIN 轮换策略 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PinRotationDto {
    Disabled,
    EveryMinutes { minutes: u32 },
    PerSession,
}

/// 受信任节点记录 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrustRecordDto {
    pub peer_endpoint: String,
    pub display_name: String,
    pub granted_mode: String,
    pub trusted_at: String,
    pub expires_at: Option<String>,
    pub revoked: bool,
}

/// 入站访问安全策略 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessPolicyDto {
    pub allow_incoming: bool,
    #[serde(default)]
    pub allow_unattended: bool,
    #[serde(default = "default_true")]
    pub allow_same_account_takeover: bool,
    #[serde(default = "default_true")]
    pub require_confirmation_for_untrusted: bool,
    pub default_access_mode: String,
    pub pin_rotation: PinRotationDto,
    pub max_auth_failures_before_lockout: u32,
    pub base_lockout_secs: u64,
    pub max_lockout_secs: u64,
    #[serde(default)]
    pub trusted_peers: Vec<TrustRecordDto>,
}

/// Serde 向后兼容默认值：缺失 `require_confirmation_for_untrusted` 或 `launch_minimized_on_startup` 时默认开启。
fn default_true() -> bool {
    true
}

/// Serde 向后兼容默认值：v1 旧配置缺失 `custom_relay_cap_bitrate_kbps` 时使用 16 Mbps 默认值。
fn default_custom_relay_cap_bitrate_kbps() -> u32 {
    DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS
}

/// 先校验 `schema_version` 再完整解码 TOML 配置文档，区分未知未来版本与损坏配置。
pub(crate) fn parse_settings_toml(raw: &str, path_label: &str) -> Result<AppSettings, InfraError> {
    let header: SettingsHeaderDto =
        toml::from_str(raw).map_err(|err| InfraError::CorruptConfiguration {
            path: path_label.to_owned(),
            reason: format!("TOML 语法或结构无效：{err}"),
        })?;

    let version = header
        .schema_version
        .ok_or_else(|| InfraError::CorruptConfiguration {
            path: path_label.to_owned(),
            reason: "缺少必需字段 schema_version".to_owned(),
        })?;

    if version > CURRENT_SETTINGS_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "settings.toml 配置文件",
            found: version,
            supported: CURRENT_SETTINGS_SCHEMA_VERSION,
        });
    }
    if version == 0 {
        return Err(InfraError::CorruptConfiguration {
            path: path_label.to_owned(),
            reason: "schema_version 不能为 0".to_owned(),
        });
    }
    if !matches!(version, 1..=3) {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "settings.toml 配置文件",
            found: version,
            supported: CURRENT_SETTINGS_SCHEMA_VERSION,
        });
    }

    let mut dto: SettingsDocumentDto =
        toml::from_str(raw).map_err(|err| InfraError::CorruptConfiguration {
            path: path_label.to_owned(),
            reason: format!("配置字段解析失败：{err}"),
        })?;
    // 兼容迁移：v1 老用户与 v0.1.43 发布前已自动升至 v2（曾默认 false）的存量用户统一默认开启静默自启；
    // 一旦以 schema_version = 3 保存，用户显式设置的 launch_minimized_on_startup = false 将永久保留。
    if version < 3 {
        dto.launch_minimized_on_startup = true;
    }
    dto.into_app_settings(path_label)
}

/// 将领域/应用设置转换为带最新 `schema_version` 与指定 `revision` 的格式化 TOML 文本。
pub(crate) fn encode_settings_toml(
    settings: &AppSettings,
    next_revision: u64,
) -> Result<String, InfraError> {
    let dto = SettingsDocumentDto::from_app_settings(settings, next_revision)?;
    toml::to_string_pretty(&dto).map_err(|err| InfraError::InvalidInput {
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
        .map_err(|err| InfraError::invalid_input("default_profile", err.to_string()))?;
    settings
        .access_policy
        .validate()
        .map_err(|err| InfraError::invalid_input("access_policy", err.to_string()))?;
    Ok(())
}

impl SettingsDocumentDto {
    /// 从应用层 `AppSettings` 构造可持久化 DTO，确保 `revision` 使用门禁递增后的新值。
    fn from_app_settings(settings: &AppSettings, next_revision: u64) -> Result<Self, InfraError> {
        validate_app_settings(settings)?;
        Ok(Self {
            schema_version: CURRENT_SETTINGS_SCHEMA_VERSION,
            revision: next_revision,
            theme: ThemePreferenceDto::from(settings.theme),
            language: LanguagePreferenceDto::from(settings.language),
            reduce_motion: settings.reduce_motion,
            device_name: settings.device_name.trim().to_owned(),
            launch_on_startup: settings.launch_on_startup,
            launch_minimized_on_startup: settings.launch_minimized_on_startup,
            enable_lan_discovery: settings.enable_lan_discovery,
            relay_policy: RelayPolicyDto::from(&settings.relay_policy),
            custom_relay_cap_bitrate_kbps: settings.custom_relay_cap_bitrate_kbps,
            default_profile: StreamProfileDto::from(&settings.default_profile),
            access_policy: AccessPolicyDto::from(&settings.access_policy),
        })
    }

    /// 将持久化 DTO 转换为应用层 `AppSettings`，并对所有解码后的领域约束做二次核验。
    fn into_app_settings(self, path_label: &str) -> Result<AppSettings, InfraError> {
        let corrupt = |reason: String| InfraError::CorruptConfiguration {
            path: path_label.to_owned(),
            reason,
        };
        let settings = AppSettings {
            revision: self.revision,
            theme: ThemePreference::from(self.theme),
            language: LanguagePreference::from(self.language),
            reduce_motion: self.reduce_motion,
            device_name: self.device_name,
            relay_policy: RelayPolicy::from(self.relay_policy),
            custom_relay_cap_bitrate_kbps: self.custom_relay_cap_bitrate_kbps,
            default_profile: self.default_profile.into_domain().map_err(&corrupt)?,
            access_policy: self.access_policy.into_domain().map_err(&corrupt)?,
            launch_on_startup: self.launch_on_startup,
            launch_minimized_on_startup: self.launch_minimized_on_startup,
            enable_lan_discovery: self.enable_lan_discovery,
        };
        validate_app_settings(&settings).map_err(|err| corrupt(err.to_string()))?;
        Ok(settings)
    }
}

impl From<ThemePreference> for ThemePreferenceDto {
    fn from(value: ThemePreference) -> Self {
        match value {
            ThemePreference::Light => Self::Light,
            ThemePreference::Dark => Self::Dark,
            ThemePreference::System => Self::System,
        }
    }
}

impl From<ThemePreferenceDto> for ThemePreference {
    fn from(value: ThemePreferenceDto) -> Self {
        match value {
            ThemePreferenceDto::Light => Self::Light,
            ThemePreferenceDto::Dark => Self::Dark,
            ThemePreferenceDto::System => Self::System,
        }
    }
}

impl From<LanguagePreference> for LanguagePreferenceDto {
    fn from(value: LanguagePreference) -> Self {
        match value {
            LanguagePreference::System => Self::System,
            LanguagePreference::ZhCn => Self::ZhCn,
            LanguagePreference::EnUs => Self::EnUs,
        }
    }
}

impl From<LanguagePreferenceDto> for LanguagePreference {
    fn from(value: LanguagePreferenceDto) -> Self {
        match value {
            LanguagePreferenceDto::System => Self::System,
            LanguagePreferenceDto::ZhCn => Self::ZhCn,
            LanguagePreferenceDto::EnUs => Self::EnUs,
        }
    }
}

impl From<&RelayPolicy> for RelayPolicyDto {
    fn from(value: &RelayPolicy) -> Self {
        match value {
            RelayPolicy::DefaultN0 => Self::DefaultN0,
            RelayPolicy::Custom(urls) => Self::Custom { urls: urls.clone() },
            RelayPolicy::Disabled => Self::Disabled,
        }
    }
}

impl From<RelayPolicyDto> for RelayPolicy {
    fn from(value: RelayPolicyDto) -> Self {
        match value {
            RelayPolicyDto::DefaultN0 => Self::DefaultN0,
            RelayPolicyDto::Custom { urls } => Self::Custom(urls),
            RelayPolicyDto::Disabled => Self::Disabled,
        }
    }
}

impl From<&StreamProfile> for StreamProfileDto {
    fn from(profile: &StreamProfile) -> Self {
        Self {
            quality_preset: match profile.quality_preset {
                QualityPreset::UltraHdr => "ultra_hdr",
                QualityPreset::OfficeTrueColor => "office_true_color",
                QualityPreset::Balanced => "balanced",
                QualityPreset::LowLatencyGame => "low_latency_game",
                QualityPreset::Custom => "custom",
            }
            .to_owned(),
            target_fps: profile.target_fps,
            min_bitrate_kbps: profile.min_bitrate_kbps,
            max_bitrate_kbps: profile.max_bitrate_kbps,
            preferred_codec: match profile.preferred_codec {
                VideoCodecKind::H264 => "h264",
                VideoCodecKind::Hevc => "hevc",
                VideoCodecKind::Av1 => "av1",
            }
            .to_owned(),
            chroma: match profile.chroma {
                ChromaSubsampling::Yuv420 => "yuv420",
                ChromaSubsampling::Yuv444 => "yuv444",
            }
            .to_owned(),
            color_depth: match profile.color_depth {
                ColorDepth::Bit8 => "bit8",
                ColorDepth::Bit10 => "bit10",
            }
            .to_owned(),
            cursor_mode: match profile.cursor_mode {
                nndesk_domain::CursorMode::Smart => "smart",
                nndesk_domain::CursorMode::DesktopLocal => "desktop_local",
                nndesk_domain::CursorMode::RemoteRendered => "remote_rendered",
                nndesk_domain::CursorMode::GameRelativeLocked => "game_relative_locked",
            }
            .to_owned(),
            audio_enabled: profile.audio_enabled,
            clipboard_sync: profile.clipboard_sync,
            bitrate_mode: match profile.bitrate_mode {
                BitrateMode::Auto => BitrateModeDto::Auto,
                BitrateMode::Preset => BitrateModeDto::Preset,
                BitrateMode::Custom => BitrateModeDto::Custom,
            },
        }
    }
}

impl StreamProfileDto {
    /// 将串流配置 DTO 解码为领域 `StreamProfile`，对未知枚举值显式报错。
    fn into_domain(self) -> Result<StreamProfile, String> {
        let quality_preset = match self.quality_preset.as_str() {
            "ultra_hdr" => QualityPreset::UltraHdr,
            "office_true_color" => QualityPreset::OfficeTrueColor,
            "balanced" => QualityPreset::Balanced,
            "low_latency_game" => QualityPreset::LowLatencyGame,
            "custom" => QualityPreset::Custom,
            other => return Err(format!("未知的 quality_preset：{other}")),
        };
        let preferred_codec = match self.preferred_codec.as_str() {
            "h264" => VideoCodecKind::H264,
            "hevc" => VideoCodecKind::Hevc,
            "av1" => VideoCodecKind::Av1,
            other => return Err(format!("未知的 preferred_codec：{other}")),
        };
        let chroma = match self.chroma.as_str() {
            "yuv420" => ChromaSubsampling::Yuv420,
            "yuv444" => ChromaSubsampling::Yuv444,
            other => return Err(format!("未知的 chroma：{other}")),
        };
        let color_depth = match self.color_depth.as_str() {
            "bit8" => ColorDepth::Bit8,
            "bit10" => ColorDepth::Bit10,
            other => return Err(format!("未知的 color_depth：{other}")),
        };
        let cursor_mode = match self.cursor_mode.as_str() {
            "smart" => nndesk_domain::CursorMode::Smart,
            "desktop_local" => nndesk_domain::CursorMode::DesktopLocal,
            "remote_rendered" => nndesk_domain::CursorMode::RemoteRendered,
            "game_relative_locked" => nndesk_domain::CursorMode::GameRelativeLocked,
            other => return Err(format!("未知的 cursor_mode：{other}")),
        };
        let bitrate_mode = match self.bitrate_mode {
            BitrateModeDto::Auto => BitrateMode::Auto,
            BitrateModeDto::Preset => BitrateMode::Preset,
            BitrateModeDto::Custom => BitrateMode::Custom,
        };
        Ok(StreamProfile {
            quality_preset,
            target_fps: self.target_fps,
            min_bitrate_kbps: self.min_bitrate_kbps,
            max_bitrate_kbps: self.max_bitrate_kbps,
            preferred_codec,
            chroma,
            color_depth,
            cursor_mode,
            audio_enabled: self.audio_enabled,
            clipboard_sync: self.clipboard_sync,
            bitrate_mode,
        })
    }
}

impl From<&AccessPolicy> for AccessPolicyDto {
    fn from(policy: &AccessPolicy) -> Self {
        Self {
            allow_incoming: policy.allow_incoming,
            allow_unattended: policy.allow_unattended,
            allow_same_account_takeover: policy.allow_same_account_takeover,
            require_confirmation_for_untrusted: policy.require_confirmation_for_untrusted,
            default_access_mode: encode_access_mode(policy.default_access_mode).to_owned(),
            pin_rotation: match policy.pin_rotation {
                PinRotationPolicy::Disabled => PinRotationDto::Disabled,
                PinRotationPolicy::EveryMinutes(minutes) => {
                    PinRotationDto::EveryMinutes { minutes }
                }
                PinRotationPolicy::PerSession => PinRotationDto::PerSession,
            },
            max_auth_failures_before_lockout: policy.max_auth_failures_before_lockout,
            base_lockout_secs: policy.base_lockout_secs,
            max_lockout_secs: policy.max_lockout_secs,
            trusted_peers: policy
                .trusted_peers
                .iter()
                .map(TrustRecordDto::from)
                .collect(),
        }
    }
}

impl AccessPolicyDto {
    /// 将入站安全策略 DTO 转换为领域 `AccessPolicy`。
    fn into_domain(self) -> Result<AccessPolicy, String> {
        let default_access_mode = decode_access_mode(&self.default_access_mode)?;
        let pin_rotation = match self.pin_rotation {
            PinRotationDto::Disabled => PinRotationPolicy::Disabled,
            PinRotationDto::EveryMinutes { minutes } => PinRotationPolicy::EveryMinutes(minutes),
            PinRotationDto::PerSession => PinRotationPolicy::PerSession,
        };
        let mut trusted_peers = Vec::with_capacity(self.trusted_peers.len());
        for record in self.trusted_peers {
            trusted_peers.push(record.into_domain()?);
        }
        Ok(AccessPolicy {
            allow_incoming: self.allow_incoming,
            allow_unattended: self.allow_unattended,
            allow_same_account_takeover: self.allow_same_account_takeover,
            require_confirmation_for_untrusted: self.require_confirmation_for_untrusted,
            default_access_mode,
            pin_rotation,
            max_auth_failures_before_lockout: self.max_auth_failures_before_lockout,
            base_lockout_secs: self.base_lockout_secs,
            max_lockout_secs: self.max_lockout_secs,
            trusted_peers,
        })
    }
}

impl From<&TrustRecord> for TrustRecordDto {
    fn from(record: &TrustRecord) -> Self {
        Self {
            peer_endpoint: record.peer_endpoint.as_str().to_owned(),
            display_name: record.display_name.clone(),
            granted_mode: encode_access_mode(record.granted_mode).to_owned(),
            trusted_at: record.trusted_at.to_rfc3339(),
            expires_at: record.expires_at.map(|ts| ts.to_rfc3339()),
            revoked: record.revoked,
        }
    }
}

impl TrustRecordDto {
    /// 解码单条受信任对端记录并校验节点标识与时间格式。
    fn into_domain(self) -> Result<TrustRecord, String> {
        let peer_endpoint = EndpointIdentity::parse(&self.peer_endpoint)
            .map_err(|err| format!("受信任节点标识无效：{err}"))?;
        let granted_mode = decode_access_mode(&self.granted_mode)?;
        let trusted_at = parse_utc(&self.trusted_at)?;
        let expires_at = self.expires_at.as_deref().map(parse_utc).transpose()?;
        Ok(TrustRecord {
            peer_endpoint,
            display_name: self.display_name,
            granted_mode,
            trusted_at,
            expires_at,
            revoked: self.revoked,
        })
    }
}

/// 编码 `AccessMode` 为稳定配置字符串。
fn encode_access_mode(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::FullControl => "full_control",
        AccessMode::ViewOnly => "view_only",
    }
}

/// 解码配置中的 `AccessMode`。
fn decode_access_mode(raw: &str) -> Result<AccessMode, String> {
    match raw {
        "full_control" => Ok(AccessMode::FullControl),
        "view_only" => Ok(AccessMode::ViewOnly),
        other => Err(format!("未知的 access_mode：{other}")),
    }
}

/// 解析 RFC3339 UTC 时间字符串。
fn parse_utc(raw: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| format!("时间戳格式无效（{raw}）：{err}"))
}
