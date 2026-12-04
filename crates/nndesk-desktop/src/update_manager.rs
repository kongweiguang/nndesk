//! NNDesk 桌面端应用内签名自更新管理器（`UpdateManager`）：
//! 负责编译期 Ed25519 公钥信任根校验、启动残留清理与延迟静默检查、
//! 后台清单拉取与验签、可取消的流式下载进度上报、隔离安全解压以及原子替换重启调度。
//!
//! 设计约束：
//! - 严格不在任何 `.await` 点跨协程持有 `std::sync::Mutex` 锁；
//! - 更新公钥通过编译期 `option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64")` 注入，未注入时显式降级为
//!   `unavailable` 只读态，绝不伪造可用状态；
//! - 安装替换失败时恢复 `ReadyToInstall` 状态并返回中文错误，绝不提前退出进程。
//!
//! @author kongweiguang

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::Local;
use crossbeam_channel::Sender;
use nndesk_application::{UpdatePhase, UpdateStatusSnapshot};
use nndesk_infrastructure::updater::{
    ALLOWED_DOWNLOAD_URL_PREFIX, DEFAULT_MANIFEST_URL, ExtractedUpdatePayload,
    OFFICIAL_RELEASES_PAGE_URL, VerifiedUpdateRelease, apply_extracted_update_and_relaunch,
    build_updater_http_client, cleanup_stale_update_files, current_platform_key,
    download_and_verify_archive, extract_and_validate_binaries, fetch_signed_manifest,
    open_url_in_browser, verifying_key_from_base64,
};
use tracing::{info, warn};

use crate::runtime::WindowCommand;

/// 编译期注入官方 Ed25519 更新签名公钥（Base64 编码 32 字节）所使用的环境变量名。
pub const UPDATE_PUBLIC_KEY_ENV: &str = "NNDESK_UPDATE_PUBLIC_KEY_BASE64";

const STARTUP_SILENT_CHECK_DELAY: Duration = Duration::from_secs(5);
const MISSING_KEY_UNAVAILABLE_REASON: &str =
    "当前开发构建未注入更新签名公钥，请前往 GitHub Releases 获取正式版本";
const UNSUPPORTED_PLATFORM_REASON: &str =
    "当前操作系统或处理器架构不在应用内更新支持矩阵内，请前往 GitHub Releases 手动下载";

/// 经过初始化校验的签名更新信任根与平台目标标识。
#[derive(Clone, Debug)]
struct UpdateTrustConfig {
    public_key_base64: String,
    platform_key: &'static str,
}

/// 更新管理器内部状态机数据，仅在短临界区内读写，严禁跨 `.await` 持锁。
struct UpdateManagerState {
    snapshot: UpdateStatusSnapshot,
    available_release: Option<VerifiedUpdateRelease>,
    extracted_payload: Option<ExtractedUpdatePayload>,
    download_cancel: Option<Arc<AtomicBool>>,
}

/// 桌面端应用内签名自更新管理器：向 `DesktopUiBridge` 提供纯同步查询与异步任务编排。
pub struct UpdateManager {
    updates_root: PathBuf,
    runtime_handle: tokio::runtime::Handle,
    window_cmd_tx: Sender<WindowCommand>,
    current_version: String,
    trust_config: Option<UpdateTrustConfig>,
    state: Mutex<UpdateManagerState>,
}

impl UpdateManager {
    /// 构造应用内更新管理器：解析编译期 Ed25519 公钥与当前平台键，校验不通过时自动进入只读不可用态。
    pub fn new(
        updates_root: PathBuf,
        runtime_handle: tokio::runtime::Handle,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let (snapshot, trust_config) = build_initial_state(
            &current_version,
            option_env!("NNDESK_UPDATE_PUBLIC_KEY_BASE64"),
            current_platform_key(),
        );
        Arc::new(Self {
            updates_root,
            runtime_handle,
            window_cmd_tx,
            current_version,
            trust_config,
            state: Mutex::new(UpdateManagerState {
                snapshot,
                available_release: None,
                extracted_payload: None,
                download_cancel: None,
            }),
        })
    }

    /// 执行启动维护：清理历史 `.old` 备份与过期暂存目录，并在正式模式且已配置公钥时延迟 5 秒静默检查新版本。
    pub fn run_startup_maintenance(self: &Arc<Self>, enable_silent_check: bool) {
        cleanup_stale_update_files(&self.updates_root, std::env::current_exe().ok().as_deref());

        if !enable_silent_check {
            return;
        }
        let Some(trust) = self.trust_config.clone() else {
            return;
        };

        let manager = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            tokio::time::sleep(STARTUP_SILENT_CHECK_DELAY).await;
            {
                let state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                if !matches!(state.snapshot.phase, UpdatePhase::Idle) {
                    return;
                }
            }

            match fetch_latest_release(&trust, &manager.current_version).await {
                Ok(Some(release)) => {
                    let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                    if matches!(state.snapshot.phase, UpdatePhase::Idle) {
                        info!(
                            version = %release.version,
                            release_tag = %release.release_tag,
                            "启动静默检查发现新版本"
                        );
                        state.snapshot.phase = phase_available(&release);
                        state.available_release = Some(release);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    warn!("启动静默检查更新失败（保持空闲态不打扰用户）：{err}");
                }
            }
        });
    }

    /// 返回当前更新状态只读快照，供设置页与主控制台徽标轮询渲染。
    pub fn status_snapshot(&self) -> UpdateStatusSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
    }

    /// 触发一次异步签名清单检查：防重入，命中新版本切入 `Available`，已是最新切入 `UpToDate`，失败切入 `Error`。
    pub fn check_for_updates(self: &Arc<Self>) -> Result<(), String> {
        let Some(trust) = self.trust_config.clone() else {
            return Err(self.unavailable_reason_or_default());
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Checking => return Ok(()),
                UpdatePhase::Downloading { .. } => {
                    return Err("正在下载更新包，请等待下载完成或先取消下载".to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err("正在安装更新并准备重启，请稍候".to_owned());
                }
                _ => {
                    state.snapshot.phase = UpdatePhase::Checking;
                    state.available_release = None;
                    state.extracted_payload = None;
                }
            }
        }

        let manager = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let outcome = fetch_latest_release(&trust, &manager.current_version).await;
            let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
            match outcome {
                Ok(Some(release)) => {
                    info!(
                        version = %release.version,
                        release_tag = %release.release_tag,
                        "检查更新命中新版本"
                    );
                    state.snapshot.phase = phase_available(&release);
                    state.available_release = Some(release);
                    state.extracted_payload = None;
                }
                Ok(None) => {
                    let checked_at = Local::now().format("%H:%M:%S").to_string();
                    state.available_release = None;
                    state.extracted_payload = None;
                    state.snapshot.phase = UpdatePhase::UpToDate { checked_at };
                }
                Err(message) => {
                    warn!("检查应用更新失败：{message}");
                    state.snapshot.phase = UpdatePhase::Error { message };
                }
            }
        });
        Ok(())
    }

    /// 启动已命中版本的后台流式下载、SHA-256 校验与隔离解压，实时刷新字节进度并支持取消。
    pub fn download_update(self: &Arc<Self>) -> Result<(), String> {
        let (release, cancel_flag) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToInstall { .. } => {
                    return Ok(());
                }
                UpdatePhase::Checking => {
                    return Err("正在检查更新，请稍后再下载".to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err("正在安装更新并准备重启，请稍候".to_owned());
                }
                _ => {}
            }

            let Some(release) = state.available_release.clone() else {
                return Err("当前暂无可下载的新版本，请先检查更新".to_owned());
            };
            let cancel_flag = Arc::new(AtomicBool::new(false));
            state.download_cancel = Some(Arc::clone(&cancel_flag));
            state.extracted_payload = None;
            state.snapshot.phase = UpdatePhase::Downloading {
                version: release.version.clone(),
                received_bytes: 0,
                total_bytes: release.size_bytes,
            };
            (release, cancel_flag)
        };

        let manager = Arc::clone(self);
        let staging_root = self.updates_root.join("staging");
        self.runtime_handle.spawn(async move {
            let client = match build_updater_http_client(true) {
                Ok(client) => client,
                Err(err) => {
                    manager.finish_download_error(&cancel_flag, &release, err.to_string());
                    return;
                }
            };

            let progress_manager = Arc::clone(&manager);
            let progress_version = release.version.clone();
            let download_res = download_and_verify_archive(
                &client,
                &release,
                &staging_root,
                Arc::clone(&cancel_flag),
                move |received_bytes, total_bytes| {
                    let mut state = progress_manager
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if matches!(state.snapshot.phase, UpdatePhase::Downloading { .. }) {
                        state.snapshot.phase = UpdatePhase::Downloading {
                            version: progress_version.clone(),
                            received_bytes,
                            total_bytes,
                        };
                    }
                },
            )
            .await;

            let (staging_dir, archive_path) = match download_res {
                Ok(paths) => paths,
                Err(err) => {
                    manager.finish_download_error(&cancel_flag, &release, err.to_string());
                    return;
                }
            };

            if cancel_flag.load(Ordering::Acquire) {
                let _ = fs::remove_dir_all(&staging_dir);
                manager.restore_available_after_cancel(&release);
                return;
            }

            let release_for_extract = release.clone();
            let staging_dir_for_extract = staging_dir.clone();
            let extract_res = tokio::task::spawn_blocking(move || {
                extract_and_validate_binaries(
                    &archive_path,
                    &release_for_extract,
                    &staging_dir_for_extract,
                )
            })
            .await;

            match extract_res {
                Ok(Ok(payload)) => {
                    if cancel_flag.load(Ordering::Acquire) {
                        let _ = fs::remove_dir_all(&payload.staging_dir);
                        manager.restore_available_after_cancel(&release);
                        return;
                    }
                    info!(
                        version = %payload.version,
                        release_tag = %payload.release_tag,
                        "更新包下载校验与安全解压完成，等待用户确认重启安装"
                    );
                    let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.download_cancel = None;
                    state.snapshot.phase = UpdatePhase::ReadyToInstall {
                        version: payload.version.clone(),
                        release_tag: payload.release_tag.clone(),
                        notes: release.notes.clone(),
                    };
                    state.extracted_payload = Some(payload);
                }
                Ok(Err(err)) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    manager.finish_download_error(&cancel_flag, &release, err.to_string());
                }
                Err(join_err) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    manager.finish_download_error(
                        &cancel_flag,
                        &release,
                        format!("解压更新包后台任务异常终止：{join_err}"),
                    );
                }
            }
        });
        Ok(())
    }

    /// 置位当前下载任务的取消标记，由流式下载任务安全中止并恢复至 `Available` 状态。
    pub fn cancel_download(&self) -> Result<(), String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cancel_flag) = &state.download_cancel {
            cancel_flag.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// 应用已通过校验与解压的更新载荷并通知主窗口优雅退出；替换失败时立即回滚状态，绝不退出进程。
    pub fn install_and_restart(&self) -> Result<(), String> {
        let current_exe = std::env::current_exe().map_err(|err| {
            format!("无法获取当前程序可执行文件路径，请前往发布页手动更新：{err}")
        })?;

        let (payload, ready_phase) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(state.snapshot.phase, UpdatePhase::Installing { .. }) {
                return Ok(());
            }
            let Some(payload) = state.extracted_payload.clone() else {
                return Err("当前暂无已就绪的更新包，请先完成下载与校验".to_owned());
            };
            let notes = match &state.snapshot.phase {
                UpdatePhase::ReadyToInstall { notes, .. } => notes.clone(),
                _ => state
                    .available_release
                    .as_ref()
                    .map(|release| release.notes.clone())
                    .unwrap_or_default(),
            };
            let ready_phase = UpdatePhase::ReadyToInstall {
                version: payload.version.clone(),
                release_tag: payload.release_tag.clone(),
                notes,
            };
            state.snapshot.phase = UpdatePhase::Installing {
                version: payload.version.clone(),
            };
            (payload, ready_phase)
        };

        if let Err(err) =
            apply_extracted_update_and_relaunch(&payload, &current_exe, &self.updates_root)
        {
            warn!("应用更新包并拉起新版失败，已恢复待安装态：{err}");
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.snapshot.phase = ready_phase;
            return Err(err.to_string());
        }

        info!(
            version = %payload.version,
            "更新替换与新版重启调度成功，正在请求应用主循环优雅退出"
        );
        if let Err(err) = self.window_cmd_tx.send(WindowCommand::QuitApplication) {
            warn!("通知应用主循环优雅退出失败：{err}");
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.snapshot.phase = ready_phase;
            return Err(format!(
                "已准备更新但通知应用退出失败，请手动重启 nnDesk：{err}"
            ));
        }
        Ok(())
    }

    /// 调用系统默认浏览器打开官方 GitHub Releases 页面作为手动更新兜底入口。
    pub fn open_releases_page(&self) -> Result<(), String> {
        open_url_in_browser(OFFICIAL_RELEASES_PAGE_URL).map_err(|err| err.to_string())
    }

    /// 读取不可用态提示文案，确保未配置公钥或非支持平台时向 UI 返回明确中文说明。
    fn unavailable_reason_or_default(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| MISSING_KEY_UNAVAILABLE_REASON.to_owned())
    }

    /// 依据取消标记区分用户主动取消与真实错误，更新内部状态机。
    fn finish_download_error(
        &self,
        cancel_flag: &AtomicBool,
        release: &VerifiedUpdateRelease,
        message: String,
    ) {
        if cancel_flag.load(Ordering::Acquire) {
            self.restore_available_after_cancel(release);
            return;
        }
        warn!(version = %release.version, "更新包下载或校验失败：{message}");
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.download_cancel = None;
        state.extracted_payload = None;
        state.available_release = Some(release.clone());
        state.snapshot.phase = UpdatePhase::Error { message };
    }

    /// 用户取消下载后清除取消句柄并恢复到可再次下载的 `Available` 状态。
    fn restore_available_after_cancel(&self, release: &VerifiedUpdateRelease) {
        info!(version = %release.version, "用户已取消更新包下载，恢复为可下载状态");
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.download_cancel = None;
        state.extracted_payload = None;
        state.available_release = Some(release.clone());
        state.snapshot.phase = phase_available(release);
    }
}

/// 解析初始信任配置并生成初始 `UpdateStatusSnapshot`，集中收口缺失公钥、无效公钥与非支持平台分支。
fn build_initial_state(
    current_version: &str,
    raw_public_key: Option<&str>,
    platform_key: Option<&'static str>,
) -> (UpdateStatusSnapshot, Option<UpdateTrustConfig>) {
    let Some(trimmed_key) = raw_public_key.map(str::trim).filter(|val| !val.is_empty()) else {
        return (
            UpdateStatusSnapshot::unavailable(current_version, MISSING_KEY_UNAVAILABLE_REASON),
            None,
        );
    };

    if let Err(err) = verifying_key_from_base64(trimmed_key) {
        return (
            UpdateStatusSnapshot::unavailable(
                current_version,
                format!("更新签名公钥配置无效（{err}），请前往 GitHub Releases 获取正式版本"),
            ),
            None,
        );
    }

    let Some(platform_key) = platform_key else {
        return (
            UpdateStatusSnapshot::unavailable(current_version, UNSUPPORTED_PLATFORM_REASON),
            None,
        );
    };

    (
        UpdateStatusSnapshot::configured_idle(current_version),
        Some(UpdateTrustConfig {
            public_key_base64: trimmed_key.to_owned(),
            platform_key,
        }),
    )
}

/// 将已验签候选版本转换为 UI 展示所需的 `UpdatePhase::Available` 状态。
fn phase_available(release: &VerifiedUpdateRelease) -> UpdatePhase {
    UpdatePhase::Available {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        notes: release.notes.clone(),
        published_at: release.published_at.clone(),
        size_bytes: release.size_bytes,
    }
}

/// 从官方更新源拉取签名清单、执行 Ed25519 严格验签并完成 SemVer 与平台产物策略校验。
async fn fetch_latest_release(
    trust: &UpdateTrustConfig,
    current_version: &str,
) -> Result<Option<VerifiedUpdateRelease>, String> {
    let verifying_key =
        verifying_key_from_base64(&trust.public_key_base64).map_err(|err| err.to_string())?;
    let client = build_updater_http_client(false).map_err(|err| err.to_string())?;
    fetch_signed_manifest(
        &client,
        DEFAULT_MANIFEST_URL,
        &verifying_key,
        current_version,
        trust.platform_key,
        ALLOWED_DOWNLOAD_URL_PREFIX,
    )
    .await
    .map_err(|err| err.to_string())
}
