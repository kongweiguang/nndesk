//! NNDesk 更新清单（`platforms` / `release_tag` / `archive_format`）适配层。
//!
//! 设计原因：线上发布的 NNDesk 清单 JSON 保留既有 `platforms` 结构以兼容已部署客户端；
//! 此处复用 `kong_updater` 的 SemVer、SHA-256、体积上限与 URL 校验原语，避免重复规则实现。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use kong_updater::{
    MAX_ARTIFACT_BYTES, PlatformTarget, compare_versions, parse_semver, validate_sha256,
};
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// 官方最新签名清单地址（GitHub Releases `latest` 通道）。
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/kongweiguang/nndesk/releases/latest/download/nndesk-update-manifest.json";
/// 官方发布归档允许的下载 URL 前缀。
pub const ALLOWED_DOWNLOAD_URL_PREFIX: &str =
    "https://github.com/kongweiguang/nndesk/releases/download/";
/// 官方 GitHub Releases 手动下载兜底页。
pub const OFFICIAL_RELEASES_PAGE_URL: &str = "https://github.com/kongweiguang/nndesk/releases";
/// 单个发布归档最大允许字节数（沿用 `kong_updater::MAX_ARTIFACT_BYTES`）。
pub const MAX_ARCHIVE_BYTES: u64 = MAX_ARTIFACT_BYTES;

/// 受支持的发布包产物格式（Windows 仅允许管理员安装程序 `windows-setup-exe`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateArchiveFormat {
    WindowsSetupExe,
    MacosAppTarGz,
    LinuxAppImage,
    TarGz,
}

impl UpdateArchiveFormat {
    /// 解析清单中的产物格式并校验与目标平台键一致，拒绝已废弃的 Windows 便携包。
    fn parse_for_platform(raw: &str, platform_key: &str) -> Result<Self, InfraError> {
        let parsed = match raw {
            "windows-setup-exe" => Self::WindowsSetupExe,
            "macos-app-tar-gz" => Self::MacosAppTarGz,
            "linux-app-image" => Self::LinuxAppImage,
            "tar.gz" => Self::TarGz,
            other => {
                return Err(InfraError::Update {
                    reason: format!("unsupported update archive format: {other}"),
                });
            }
        };
        let allowed = if platform_key.starts_with("windows-") {
            matches!(parsed, Self::WindowsSetupExe)
        } else if platform_key.starts_with("macos-") {
            matches!(parsed, Self::MacosAppTarGz | Self::TarGz)
        } else if platform_key.starts_with("linux-") {
            matches!(parsed, Self::LinuxAppImage | Self::TarGz)
        } else {
            false
        };
        if !allowed {
            return Err(InfraError::Update {
                reason: format!("archive format '{raw}' does not match platform '{platform_key}'"),
            });
        }
        Ok(parsed)
    }

    /// 返回对应的文件后缀（不含前导点）。
    pub fn file_extension(self) -> &'static str {
        match self {
            Self::WindowsSetupExe => "exe",
            Self::MacosAppTarGz => "app.tar.gz",
            Self::LinuxAppImage => "AppImage",
            Self::TarGz => "tar.gz",
        }
    }

    /// 构造受控的本地暂存文件名，避免远端 URL 尾部路径引入目录穿越。
    pub fn staged_filename(self, release_tag: &str, platform_key: &str) -> String {
        match self {
            Self::WindowsSetupExe => format!("nnDesk-{release_tag}-{platform_key}-setup.exe"),
            Self::MacosAppTarGz => format!("nnDesk-{release_tag}-{platform_key}.app.tar.gz"),
            Self::LinuxAppImage => format!("nnDesk-{release_tag}-{platform_key}.AppImage"),
            Self::TarGz => format!("nnDesk-{release_tag}-{platform_key}.tar.gz"),
        }
    }
}

/// 清单内单个目标平台的归档元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlatformAsset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub archive_format: String,
}

/// 经 Ed25519 签名的 `nndesk` 更新清单（v1）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateManifestV1 {
    pub schema_version: u8,
    pub app: String,
    pub version: String,
    pub release_tag: String,
    pub published_at: String,
    pub notes: String,
    #[serde(default)]
    pub paused: bool,
    pub platforms: BTreeMap<String, UpdatePlatformAsset>,
}

/// 已通过签名、版本策略、平台与 URL 校验的可下载更新发布候选。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedUpdateRelease {
    pub version: String,
    pub release_tag: String,
    pub published_at: String,
    pub notes: String,
    pub platform_key: String,
    pub download_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub archive_format: UpdateArchiveFormat,
    /// 保留原始已验签信封字节，供 `nndesk-update-helper` 交接二次校验。
    pub signed_envelope: Vec<u8>,
}

/// 返回当前编译目标对应的发布平台键（委托 `kong_updater::PlatformTarget`）。
pub fn current_platform_key() -> Option<&'static str> {
    match PlatformTarget::current().artifact_key() {
        Some(key @ ("windows-x86_64" | "macos-aarch64" | "macos-x86_64" | "linux-x86_64")) => {
            Some(key)
        }
        _ => None,
    }
}

/// 解析已通过 Ed25519 验签的原始载荷字节，按 SemVer、暂停开关、平台匹配与下载源白名单裁决。
pub fn parse_and_validate_manifest(
    payload_bytes: &[u8],
    current_version: &str,
    platform_key: &str,
    allowed_url_prefix: &str,
) -> Result<Option<VerifiedUpdateRelease>, InfraError> {
    let manifest: UpdateManifestV1 =
        serde_json::from_slice(payload_bytes).map_err(|error| InfraError::Update {
            reason: format!("invalid update manifest JSON: {error}"),
        })?;
    if manifest.schema_version != 1 {
        return Err(InfraError::Update {
            reason: format!(
                "unsupported update manifest schema v{}",
                manifest.schema_version
            ),
        });
    }
    if manifest.app != "nndesk" {
        return Err(InfraError::Update {
            reason: format!("manifest app id mismatch: {}", manifest.app),
        });
    }

    parse_semver(current_version, "current_version").map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })?;
    parse_semver(&manifest.version, "manifest.version").map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })?;
    let expected_tag = format!("v{}", manifest.version.trim());
    if manifest.release_tag != expected_tag {
        return Err(InfraError::Update {
            reason: format!(
                "manifest release_tag '{}' does not match version '{}'",
                manifest.release_tag, manifest.version
            ),
        });
    }

    let ordering = compare_versions(current_version, &manifest.version).map_err(|error| {
        InfraError::Update {
            reason: error.to_string(),
        }
    })?;
    if manifest.paused || ordering != std::cmp::Ordering::Greater {
        return Ok(None);
    }

    let asset = manifest
        .platforms
        .get(platform_key)
        .ok_or_else(|| InfraError::Update {
            reason: format!("manifest missing artifact for platform '{platform_key}'"),
        })?;

    let archive_format =
        UpdateArchiveFormat::parse_for_platform(&asset.archive_format, platform_key)?;
    validate_asset_url(&asset.url, &manifest.release_tag, allowed_url_prefix)?;
    validate_sha256(&asset.sha256, platform_key).map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })?;
    if asset.size == 0 || asset.size > MAX_ARCHIVE_BYTES {
        return Err(InfraError::Update {
            reason: format!(
                "artifact size {} outside 1..={MAX_ARCHIVE_BYTES}",
                asset.size
            ),
        });
    }

    Ok(Some(VerifiedUpdateRelease {
        version: manifest.version,
        release_tag: manifest.release_tag,
        published_at: manifest.published_at,
        notes: manifest.notes,
        platform_key: platform_key.to_owned(),
        download_url: asset.url.clone(),
        sha256: asset.sha256.to_ascii_lowercase(),
        size_bytes: asset.size,
        archive_format,
        signed_envelope: Vec::new(),
    }))
}

/// 严格校验归档下载地址必须位于允许前缀与目标 `release_tag` 之下，拒绝查询参数、片段与路径穿越。
fn validate_asset_url(
    url: &str,
    release_tag: &str,
    allowed_url_prefix: &str,
) -> Result<(), InfraError> {
    let normalized_prefix = format!(
        "{}/{}/",
        allowed_url_prefix.trim_end_matches('/'),
        release_tag
    );
    if !url.starts_with(&normalized_prefix) {
        return Err(InfraError::Update {
            reason: format!("artifact URL is not under trusted release prefix: {url}"),
        });
    }
    let tail = &url[normalized_prefix.len()..];
    if tail.is_empty()
        || tail.contains('/')
        || tail.contains('\\')
        || tail.contains("..")
        || tail.contains('?')
        || tail.contains('#')
    {
        return Err(InfraError::Update {
            reason: format!("artifact filename contains illegal path characters: {url}"),
        });
    }
    Ok(())
}
