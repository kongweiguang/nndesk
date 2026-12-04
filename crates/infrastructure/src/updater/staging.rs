//! 更新清单拉取、带进度与取消的归档流式下载、SHA-256 完整性校验与隔离目录安全解压。
//!
//! @author kongweiguang

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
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

use crate::{
    error::InfraError,
    updater::{
        envelope::{MAX_ENVELOPE_BYTES, parse_and_verify_envelope},
        manifest::{UpdateArchiveFormat, VerifiedUpdateRelease, parse_and_validate_manifest},
    },
};

const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// 解压并通过路径与符号链接安全校验后的待安装二进制载荷。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedUpdatePayload {
    pub version: String,
    pub release_tag: String,
    pub staging_dir: PathBuf,
    pub desktop_binary: PathBuf,
    pub host_binary: Option<PathBuf>,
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

    let archive_name = format!(
        "nnDesk-{}-{}.{}",
        release.release_tag,
        release.platform_key,
        release.archive_format.file_extension()
    );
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

/// 将已通过 SHA-256 校验的发布归档解压到全新子目录，严禁符号链接并精确定位目标二进制。
pub fn extract_and_validate_binaries(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<ExtractedUpdatePayload, InfraError> {
    let extract_dir = staging_dir.join("extracted");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir)
            .map_err(|error| InfraError::storage_io("clean_extract_dir", error))?;
    }
    fs::create_dir_all(&extract_dir)
        .map_err(|error| InfraError::storage_io("create_extract_dir", error))?;

    run_archive_extract(archive_path, release.archive_format, &extract_dir)?;

    let (desktop_name, host_name) = if release.platform_key.starts_with("windows-") {
        ("nnDesk.exe", "nndesk-host.exe")
    } else {
        ("nndesk-desktop", "nndesk-host")
    };

    let mut desktop_binary = None;
    let mut host_binary = None;
    scan_extracted_tree(
        &extract_dir,
        desktop_name,
        host_name,
        &mut desktop_binary,
        &mut host_binary,
    )?;

    let desktop_binary = desktop_binary.ok_or_else(|| InfraError::Update {
        reason: format!("更新包内未找到主程序可执行文件：{desktop_name}"),
    })?;

    Ok(ExtractedUpdatePayload {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        staging_dir: staging_dir.to_path_buf(),
        desktop_binary,
        host_binary,
    })
}

/// 调用平台原生归档工具解压已校验的更新包（Windows 使用 PowerShell `Expand-Archive`，Unix 使用 `tar -xzf`）。
fn run_archive_extract(
    archive_path: &Path,
    format: UpdateArchiveFormat,
    extract_dir: &Path,
) -> Result<(), InfraError> {
    let output = match format {
        UpdateArchiveFormat::Zip => {
            #[cfg(windows)]
            {
                let archive = escape_ps_single_quoted(&archive_path.to_string_lossy());
                let dest = escape_ps_single_quoted(&extract_dir.to_string_lossy());
                let script = format!(
                    "Expand-Archive -LiteralPath '{archive}' -DestinationPath '{dest}' -Force"
                );
                Command::new("powershell.exe")
                    .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                    .output()
            }
            #[cfg(not(windows))]
            {
                Command::new("unzip")
                    .arg("-oq")
                    .arg(archive_path)
                    .arg("-d")
                    .arg(extract_dir)
                    .output()
            }
        }
        UpdateArchiveFormat::TarGz => Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir)
            .output(),
    }
    .map_err(|error| InfraError::Update {
        reason: format!("启动归档解压工具失败：{error}"),
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(InfraError::Update {
            reason: format!(
                "解压更新包失败（退出码 {:?}）：{stderr}",
                output.status.code()
            ),
        });
    }
    Ok(())
}

/// 递归扫描解压目录：发现任何符号链接立即拒绝，并定位普通常规主程序与可选 host 二进制。
fn scan_extracted_tree(
    dir: &Path,
    desktop_name: &str,
    host_name: &str,
    desktop_binary: &mut Option<PathBuf>,
    host_binary: &mut Option<PathBuf>,
) -> Result<(), InfraError> {
    let entries = fs::read_dir(dir)
        .map_err(|error| InfraError::storage_io("read_extracted_update_dir", error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| InfraError::storage_io("iter_extracted_update_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!("更新包包含不允许的符号链接：{}", path.display()),
            });
        }
        if meta.is_dir() {
            scan_extracted_tree(&path, desktop_name, host_name, desktop_binary, host_binary)?;
        } else if meta.is_file() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case(desktop_name) && desktop_binary.is_none() {
                *desktop_binary = Some(path);
            } else if name.eq_ignore_ascii_case(host_name) && host_binary.is_none() {
                *host_binary = Some(path);
            }
        }
    }
    Ok(())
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

/// 对 PowerShell 单引号字面量中的单引号进行双写转义。
#[cfg(windows)]
fn escape_ps_single_quoted(raw: &str) -> String {
    raw.replace('\'', "''")
}
