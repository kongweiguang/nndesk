//! 更新清单拉取、带进度与取消的归档流式下载、SHA-256 完整性校验与隔离目录安全解压。
//!
//! @author kongweiguang

mod extract;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use reqwest::Client;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use self::extract::{extract_and_validate_binaries, prepare_update_payload};
use crate::{
    error::InfraError,
    updater::{
        envelope::{MAX_ENVELOPE_BYTES, parse_and_verify_envelope},
        manifest::{VerifiedUpdateRelease, parse_and_validate_manifest},
    },
};

const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// 解压并通过路径与符号链接安全校验后的便携式二进制载荷（兼容历史便携归档）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedUpdatePayload {
    pub version: String,
    pub release_tag: String,
    pub staging_dir: PathBuf,
    pub desktop_binary: PathBuf,
    pub host_binary: Option<PathBuf>,
}

/// 已通过 SHA-256 与格式/结构安全校验、等待应用安装的更新载荷。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreparedUpdatePayload {
    /// Windows 管理员 Inno Setup 安装程序（校验 PE 头部，无需解压）。
    WindowsInstaller {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        installer_path: PathBuf,
    },
    /// macOS 已隔离解压并校验完毕的 `nnDesk.app` Bundle。
    MacosAppBundle {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        app_bundle_path: PathBuf,
    },
    /// Linux 已校验 ELF 头部的单文件 `AppImage`。
    LinuxAppImage {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        appimage_path: PathBuf,
    },
    /// 兼容历史便携压缩包解压出的双二进制载荷。
    PortableBinaries(ExtractedUpdatePayload),
}

impl PreparedUpdatePayload {
    /// 返回本次待安装更新的 SemVer 版本号。
    pub fn version(&self) -> &str {
        match self {
            Self::WindowsInstaller { version, .. }
            | Self::MacosAppBundle { version, .. }
            | Self::LinuxAppImage { version, .. } => version,
            Self::PortableBinaries(inner) => &inner.version,
        }
    }

    /// 返回本次待安装更新的 Git Release 标签。
    pub fn release_tag(&self) -> &str {
        match self {
            Self::WindowsInstaller { release_tag, .. }
            | Self::MacosAppBundle { release_tag, .. }
            | Self::LinuxAppImage { release_tag, .. } => release_tag,
            Self::PortableBinaries(inner) => &inner.release_tag,
        }
    }

    /// 返回本次更新隔离暂存根目录路径，便于取消或失败时统一清理。
    pub fn staging_dir(&self) -> &Path {
        match self {
            Self::WindowsInstaller { staging_dir, .. }
            | Self::MacosAppBundle { staging_dir, .. }
            | Self::LinuxAppImage { staging_dir, .. } => staging_dir,
            Self::PortableBinaries(inner) => &inner.staging_dir,
        }
    }
}

/// 构造更新器专用 HTTPS 客户端（统一注入 rustls-ring 与明确超时策略）。
pub fn build_updater_http_client(for_download: bool) -> Result<Client, InfraError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = Client::builder()
        .user_agent(format!("nnDesk/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(if for_download {
            DOWNLOAD_CONNECT_TIMEOUT
        } else {
            MANIFEST_CONNECT_TIMEOUT
        });
    if for_download {
        builder = builder.read_timeout(DOWNLOAD_READ_TIMEOUT);
    } else {
        builder = builder.timeout(MANIFEST_REQUEST_TIMEOUT);
    }
    builder.build().map_err(|error| InfraError::Update {
        reason: format!("初始化更新 HTTP 客户端失败：{error}"),
    })
}

/// 从远端拉取签名清单、完成 Ed25519 严格验签，并校验 SemVer 与目标平台发布元数据。
pub async fn fetch_signed_manifest(
    client: &Client,
    manifest_url: &str,
    verifying_key: &VerifyingKey,
    current_version: &str,
    platform_key: &str,
    allowed_url_prefix: &str,
) -> Result<Option<VerifiedUpdateRelease>, InfraError> {
    let mut response =
        client
            .get(manifest_url)
            .send()
            .await
            .map_err(|error| InfraError::Update {
                reason: format!("拉取更新清单失败：{error}"),
            })?;
    if !response.status().is_success() {
        return Err(InfraError::Update {
            reason: format!("更新源返回异常 HTTP 状态：{}", response.status()),
        });
    }

    let mut raw_bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| InfraError::Update {
        reason: format!("读取更新清单响应流失败：{error}"),
    })? {
        if raw_bytes.len().saturating_add(chunk.len()) > MAX_ENVELOPE_BYTES {
            return Err(InfraError::Update {
                reason: format!("更新清单响应超出安全大小上限（{MAX_ENVELOPE_BYTES} 字节）"),
            });
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    let verified = parse_and_verify_envelope(&raw_bytes, verifying_key)?;
    parse_and_validate_manifest(
        &verified.raw_payload,
        current_version,
        platform_key,
        allowed_url_prefix,
    )
}

/// 将目标发布归档流式下载到隔离暂存目录，实时上报字节进度，并在落盘阶段强制校验精确字节数与 SHA-256。
pub async fn download_and_verify_archive<F>(
    client: &Client,
    release: &VerifiedUpdateRelease,
    staging_root: &Path,
    cancel_flag: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<(PathBuf, PathBuf), InfraError>
where
    F: FnMut(u64, u64),
{
    if cancel_flag.load(Ordering::Acquire) {
        return Err(InfraError::Update {
            reason: "已取消更新包下载".to_owned(),
        });
    }

    let staging_dir = staging_root.join(format!("{}-{}", release.version, Uuid::new_v4()));
    fs::create_dir_all(&staging_dir)
        .map_err(|error| InfraError::storage_io("create_update_staging_dir", error))?;

    let archive_name = release
        .archive_format
        .staged_filename(&release.release_tag, &release.platform_key);
    let archive_path = staging_dir.join(archive_name);

    let result = async {
        let mut response = client
            .get(&release.download_url)
            .send()
            .await
            .map_err(|error| InfraError::Update {
                reason: format!("下载更新包失败：{error}"),
            })?;
        if !response.status().is_success() {
            return Err(InfraError::Update {
                reason: format!("更新包下载返回异常 HTTP 状态：{}", response.status()),
            });
        }

        let mut file = fs::File::create(&archive_path)
            .map_err(|error| InfraError::storage_io("create_update_archive", error))?;
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;

        on_progress(0, release.size_bytes);
        while let Some(chunk) = response.chunk().await.map_err(|error| InfraError::Update {
            reason: format!("读取更新包下载流失败：{error}"),
        })? {
            if cancel_flag.load(Ordering::Acquire) {
                return Err(InfraError::Update {
                    reason: "已取消更新包下载".to_owned(),
                });
            }
            received = received.saturating_add(chunk.len() as u64);
            if received > release.size_bytes {
                return Err(InfraError::Update {
                    reason: format!(
                        "下载字节数（{received}）超过签名清单声明大小（{}），已中止",
                        release.size_bytes
                    ),
                });
            }
            file.write_all(&chunk)
                .map_err(|error| InfraError::storage_io("write_update_archive", error))?;
            hasher.update(&chunk);
            on_progress(received, release.size_bytes);
        }

        file.sync_all()
            .map_err(|error| InfraError::storage_io("sync_update_archive", error))?;

        if received != release.size_bytes {
            return Err(InfraError::Update {
                reason: format!(
                    "更新包不完整：实际 {received} 字节，预期 {} 字节",
                    release.size_bytes
                ),
            });
        }

        let actual_sha256 = encode_hex_lower(&hasher.finalize());
        if actual_sha256 != release.sha256 {
            return Err(InfraError::Update {
                reason: format!(
                    "更新包 SHA-256 校验失败（实际 {actual_sha256}，预期 {}）",
                    release.sha256
                ),
            });
        }
        Ok(())
    }
    .await;

    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }

    Ok((staging_dir, archive_path))
}

/// 将 32 字节 SHA-256 摘要格式化为 64 位小写十六进制字符串。
fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
