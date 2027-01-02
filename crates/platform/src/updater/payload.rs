//! 更新清单拉取、限额流式下载与载荷预检：全部委托 `kong_updater` 原语实现
//! （`AsyncUpdateTransport`、`parse_and_verify_envelope`、`verify_artifact_file` 与 `safe_tar_gz_extract`）。
//!
//! @author kongweiguang

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use kong_updater::{
    ArchiveExpectation, ArchiveExtractOptions, AsyncUpdateTransport, BoundedTransferOutcome,
    MAX_ENVELOPE_BYTES, StagingPaths, TransportConfig, parse_and_verify_envelope,
    safe_tar_gz_extract, verify_artifact_file,
};
use uuid::Uuid;

use crate::{
    error::InfraError,
    updater::release_manifest::{
        UpdateArchiveFormat, VerifiedUpdateRelease, parse_and_validate_manifest,
    },
};

const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// 解压并通过路径与符号链接安全校验后的便携式二进制载荷。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedUpdatePayload {
    pub version: String,
    pub release_tag: String,
    pub staging_dir: PathBuf,
    pub desktop_binary: PathBuf,
    pub host_binary: Option<PathBuf>,
}

/// 已通过 SHA-256 与格式/结构安全校验、等待交接 `nndesk-update-helper` 的更新载荷。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreparedUpdatePayload {
    WindowsInstaller {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        installer_path: PathBuf,
        signed_envelope: Vec<u8>,
        artifact_url: String,
        artifact_size: u64,
        artifact_sha256: String,
    },
    MacosAppBundle {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        app_bundle_path: PathBuf,
    },
    LinuxAppImage {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        appimage_path: PathBuf,
    },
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

    /// 返回本次更新隔离暂存根目录路径。
    pub fn staging_dir(&self) -> &Path {
        match self {
            Self::WindowsInstaller { staging_dir, .. }
            | Self::MacosAppBundle { staging_dir, .. }
            | Self::LinuxAppImage { staging_dir, .. } => staging_dir,
            Self::PortableBinaries(inner) => &inner.staging_dir,
        }
    }
}

/// 构造基于 `rustls-native-certs` + `ring` 的异步更新传输客户端（零 `webpki-roots`）。
pub fn build_updater_transport(for_download: bool) -> Result<AsyncUpdateTransport, InfraError> {
    let config = TransportConfig::new(format!("nnDesk/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(if for_download {
            DOWNLOAD_CONNECT_TIMEOUT
        } else {
            MANIFEST_CONNECT_TIMEOUT
        })
        .request_timeout(if for_download {
            DOWNLOAD_REQUEST_TIMEOUT
        } else {
            MANIFEST_REQUEST_TIMEOUT
        })
        .max_manifest_bytes(MAX_ENVELOPE_BYTES);
    AsyncUpdateTransport::new(&config).map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })
}

/// 拉取远端签名清单并执行 Ed25519 验签与 NNDesk 平台清单校验。
pub async fn fetch_signed_manifest(
    transport: &AsyncUpdateTransport,
    manifest_url: &str,
    verifying_key: &VerifyingKey,
    current_version: &str,
    platform_key: &str,
    allowed_url_prefix: &str,
) -> Result<Option<VerifiedUpdateRelease>, InfraError> {
    let raw_bytes = transport
        .fetch_manifest(manifest_url)
        .await
        .map_err(|error| InfraError::Update {
            reason: error.to_string(),
        })?;
    let verified = parse_and_verify_envelope(&raw_bytes, verifying_key).map_err(|error| {
        InfraError::Update {
            reason: error.to_string(),
        }
    })?;
    let mut release = parse_and_validate_manifest(
        verified.raw_payload(),
        current_version,
        platform_key,
        allowed_url_prefix,
    )?;
    if let Some(ref mut rel) = release {
        rel.signed_envelope = raw_bytes;
    }
    Ok(release)
}

/// 流式下载更新包至隔离暂存目录并委托 `kong_updater::verify_artifact_file` 校验证书摘要与尺寸。
pub async fn download_and_verify_archive<F>(
    transport: &AsyncUpdateTransport,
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
            reason: "update download cancelled".to_owned(),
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
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&archive_path)
            .map_err(|error| InfraError::storage_io("create_update_archive", error))?;
        on_progress(0, release.size_bytes);
        let cancel_pause = Arc::clone(&cancel_flag);
        let cancel_progress = Arc::clone(&cancel_flag);
        let report = transport
            .download_to_writer(
                &release.download_url,
                None,
                release.size_bytes,
                &mut file,
                || cancel_pause.load(Ordering::Acquire),
                |received| {
                    if !cancel_progress.load(Ordering::Acquire) {
                        on_progress(received, release.size_bytes);
                    }
                },
            )
            .await
            .map_err(|error| InfraError::Update {
                reason: error.to_string(),
            })?;
        file.sync_all()
            .map_err(|error| InfraError::storage_io("sync_update_archive", error))?;
        drop(file);
        if matches!(report.outcome(), BoundedTransferOutcome::Paused { .. })
            || cancel_flag.load(Ordering::Acquire)
        {
            return Err(InfraError::Update {
                reason: "update download cancelled".to_owned(),
            });
        }
        verify_artifact_file(&archive_path, release.size_bytes, &release.sha256).map_err(|error| {
            InfraError::Update {
                reason: error.to_string(),
            }
        })
    }
    .await;

    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }

    Ok((staging_dir, archive_path))
}

/// 通过 `kong_updater::AsyncUpdateTransport::stage_artifact` 执行支持 HTTP 200/206/416
/// 断点续传与 `PartialMetadata` 持久化的隔离暂存下载，并返回最终 `artifact.ready` 路径。
pub async fn stage_update_archive<F>(
    transport: &AsyncUpdateTransport,
    release: &VerifiedUpdateRelease,
    staging_root: &Path,
    transaction_id: &str,
    cancel_flag: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<(StagingPaths, BoundedTransferOutcome), InfraError>
where
    F: FnMut(u64, u64),
{
    let paths = StagingPaths::for_transaction(staging_root, &release.version, transaction_id)
        .map_err(|error| InfraError::Update {
            reason: error.to_string(),
        })?;
    let cancel_pause = Arc::clone(&cancel_flag);
    let cancel_progress = Arc::clone(&cancel_flag);
    on_progress(0, release.size_bytes);
    let outcome = transport
        .stage_artifact(
            &paths,
            &release.download_url,
            release.size_bytes,
            &release.sha256,
            || cancel_pause.load(Ordering::Acquire),
            |received| {
                if !cancel_progress.load(Ordering::Acquire) {
                    on_progress(received, release.size_bytes);
                }
            },
        )
        .await
        .map_err(|error| InfraError::Update {
            reason: error.to_string(),
        })?;
    Ok((paths, outcome))
}

/// 按发布产物格式完成魔数校验或安全解压（复用 `kong_updater::safe_tar_gz_extract`，修 Bug #17）。
pub fn prepare_update_payload(
    artifact_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<PreparedUpdatePayload, InfraError> {
    match release.archive_format {
        UpdateArchiveFormat::WindowsSetupExe => {
            verify_file_magic(artifact_path, b"MZ", "PE")?;
            Ok(PreparedUpdatePayload::WindowsInstaller {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                installer_path: artifact_path.to_path_buf(),
                signed_envelope: release.signed_envelope.clone(),
                artifact_url: release.download_url.clone(),
                artifact_size: release.size_bytes,
                artifact_sha256: release.sha256.clone(),
            })
        }
        UpdateArchiveFormat::LinuxAppImage => {
            verify_file_magic(artifact_path, b"\x7fELF", "ELF")?;
            Ok(PreparedUpdatePayload::LinuxAppImage {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                appimage_path: artifact_path.to_path_buf(),
            })
        }
        UpdateArchiveFormat::MacosAppTarGz => {
            let app_bundle_path = extract_macos_bundle(artifact_path, release, staging_dir)?;
            Ok(PreparedUpdatePayload::MacosAppBundle {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                app_bundle_path,
            })
        }
        UpdateArchiveFormat::TarGz => {
            let extracted = extract_and_validate_binaries(artifact_path, release, staging_dir)?;
            Ok(PreparedUpdatePayload::PortableBinaries(extracted))
        }
    }
}

/// 通过 `kong_updater::safe_tar_gz_extract` 安全解压便携归档并定位 `nndesk-desktop` / `nndesk-host`。
pub fn extract_and_validate_binaries(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<ExtractedUpdatePayload, InfraError> {
    if release.platform_key.starts_with("windows-") {
        return Err(InfraError::Update {
            reason: "Windows portable update archives are no longer supported".to_owned(),
        });
    }
    let extract_dir = staging_dir.join("extracted");
    extract_safe_archive(archive_path, release, &extract_dir)?;

    let mut desktop_binary = None;
    let mut host_binary = None;
    locate_binaries(&extract_dir, &mut desktop_binary, &mut host_binary)?;
    let desktop_binary = desktop_binary.ok_or_else(|| InfraError::Update {
        reason: "archive missing nndesk-desktop executable".to_owned(),
    })?;
    Ok(ExtractedUpdatePayload {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        staging_dir: staging_dir.to_path_buf(),
        desktop_binary,
        host_binary,
    })
}

fn extract_macos_bundle(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<PathBuf, InfraError> {
    let extract_dir = staging_dir.join("extracted");
    extract_safe_archive(archive_path, release, &extract_dir)?;
    let bundle = extract_dir.join("nnDesk.app");
    if !bundle.join("Contents/Info.plist").is_file()
        || !bundle.join("Contents/MacOS/nnDesk").is_file()
    {
        return Err(InfraError::Update {
            reason: "macOS update archive missing nnDesk.app bundle contents".to_owned(),
        });
    }
    Ok(bundle)
}

fn extract_safe_archive(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    extract_dir: &Path,
) -> Result<(), InfraError> {
    let expectation =
        ArchiveExpectation::new(release.size_bytes, &release.sha256).map_err(|error| {
            InfraError::Update {
                reason: error.to_string(),
            }
        })?;
    let options = ArchiveExtractOptions::default().expectation(expectation);
    safe_tar_gz_extract(archive_path, extract_dir, &options).map_err(|error| {
        InfraError::Update {
            reason: error.to_string(),
        }
    })?;
    Ok(())
}

fn verify_file_magic(path: &Path, expected: &[u8], label: &str) -> Result<(), InfraError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| InfraError::storage_io("stat_staged_artifact", error))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(InfraError::Update {
            reason: format!("staged artifact is not a regular file: {}", path.display()),
        });
    }
    let mut file = fs::File::open(path)
        .map_err(|error| InfraError::storage_io("open_staged_artifact", error))?;
    let mut header = vec![0u8; expected.len()];
    file.read_exact(&mut header)
        .map_err(|_| InfraError::Update {
            reason: format!("staged artifact too short for {label} header"),
        })?;
    if header.as_slice() != expected {
        return Err(InfraError::Update {
            reason: format!("staged artifact header mismatch for {label}"),
        });
    }
    Ok(())
}

fn locate_binaries(
    dir: &Path,
    desktop_binary: &mut Option<PathBuf>,
    host_binary: &mut Option<PathBuf>,
) -> Result<(), InfraError> {
    for entry in
        fs::read_dir(dir).map_err(|error| InfraError::storage_io("read_extracted_dir", error))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_extracted_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!("archive contains forbidden symlink: {}", path.display()),
            });
        }
        if meta.is_dir() {
            locate_binaries(&path, desktop_binary, host_binary)?;
        } else if meta.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            if name.eq_ignore_ascii_case("nndesk-desktop") && desktop_binary.is_none() {
                *desktop_binary = Some(path);
            } else if name.eq_ignore_ascii_case("nndesk-host") && host_binary.is_none() {
                *host_binary = Some(path);
            }
        }
    }
    Ok(())
}
