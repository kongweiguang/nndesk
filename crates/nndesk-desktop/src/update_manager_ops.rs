//! 应用内签名自更新流式下载、可取消状态机与后台安装重启执行器（`update_manager` 拆分子模块）。
//!
//! @author kongweiguang

use std::{
    fs,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_platform::updater::{
    VerifiedUpdateRelease, apply_prepared_update_and_relaunch, build_updater_http_client,
    download_and_verify_archive, prepare_update_payload,
};
use nndesk_session_core::UpdatePhase;
use nndesk_ui::i18n::{t, tf};
use tracing::{info, warn};
use uuid::Uuid;

use super::{DownloadCancelHandle, UpdateManager, UpdateManagerState, helpers::phase_available};
use crate::runtime::WindowCommand;

const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(150);

impl UpdateManager {
    /// 启动已命中版本的后台流式下载、SHA-256 校验与安装载荷预备，实时刷新字节进度并支持毫秒级取消。
    pub fn download_update(self: &Arc<Self>) -> Result<(), String> {
        if let Some(reason) = self.install_kind.manual_update_reason() {
            return Err(reason.to_owned());
        }

        let (release, cancel_handle) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToInstall { .. } => {
                    return Ok(());
                }
                UpdatePhase::Checking => {
                    return Err(t("desktop.update.checking_wait").to_owned());
                }
                UpdatePhase::Installing { .. } => {
                    return Err(t("desktop.update.installing_wait").to_owned());
                }
                _ => {}
            }

            let Some(release) = state.available_release.clone() else {
                return Err(t("desktop.update.no_available_release").to_owned());
            };
            let cancel_handle = DownloadCancelHandle::new();
            state.download_cancel = Some(Arc::clone(&cancel_handle));
            state.prepared_payload = None;
            state.snapshot.phase = UpdatePhase::Downloading {
                version: release.version.clone(),
                received_bytes: 0,
                total_bytes: release.size_bytes,
            };
            (release, cancel_handle)
        };

        let manager = Arc::clone(self);
        let run_staging_root = self
            .updates_root
            .join("staging")
            .join(format!("run-{}", Uuid::new_v4()));
        self.runtime_handle.spawn(async move {
            if cancel_handle.is_cancelled() {
                return;
            }
            let client = match build_updater_http_client(true) {
                Ok(client) => client,
                Err(err) => {
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                    return;
                }
            };

            let progress_manager = Arc::clone(&manager);
            let progress_handle = Arc::clone(&cancel_handle);
            let progress_version = release.version.clone();
            let mut last_notify = Instant::now()
                .checked_sub(PROGRESS_NOTIFY_INTERVAL)
                .unwrap_or_else(Instant::now);
            let download_fut = download_and_verify_archive(
                &client,
                &release,
                &run_staging_root,
                Arc::clone(&cancel_handle.flag),
                move |received_bytes, total_bytes| {
                    let updated = {
                        let mut state = progress_manager
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        if is_active_download(&state, &progress_handle)
                            && matches!(state.snapshot.phase, UpdatePhase::Downloading { .. })
                        {
                            state.snapshot.phase = UpdatePhase::Downloading {
                                version: progress_version.clone(),
                                received_bytes,
                                total_bytes,
                            };
                            true
                        } else {
                            false
                        }
                    };
                    if updated
                        && (received_bytes >= total_bytes
                            || last_notify.elapsed() >= PROGRESS_NOTIFY_INTERVAL)
                    {
                        last_notify = Instant::now();
                        progress_manager.notify_console_refresh();
                    }
                },
            );

            // 监听电平触发取消令牌：即使在进入 select! 前已取消也立即命中，避免干等 60s 读取超时。
            let download_res = tokio::select! {
                biased;
                () = cancel_handle.cancelled() => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.restore_available_after_cancel(&cancel_handle, &release);
                    return;
                }
                res = download_fut => res,
            };

            let (_staging_dir, archive_path) = match download_res {
                Ok(paths) => paths,
                Err(err) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                    return;
                }
            };

            if cancel_handle.is_cancelled() {
                let _ = fs::remove_dir_all(&run_staging_root);
                manager.restore_available_after_cancel(&cancel_handle, &release);
                return;
            }

            let release_for_prepare = release.clone();
            let staging_dir_for_prepare = run_staging_root.clone();
            let prepare_res = tokio::task::spawn_blocking(move || {
                prepare_update_payload(
                    &archive_path,
                    &release_for_prepare,
                    &staging_dir_for_prepare,
                )
            })
            .await;

            match prepare_res {
                Ok(Ok(payload)) => {
                    if cancel_handle.is_cancelled() {
                        let _ = fs::remove_dir_all(&run_staging_root);
                        manager.restore_available_after_cancel(&cancel_handle, &release);
                        return;
                    }
                    let committed = {
                        let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                        if is_active_download(&state, &cancel_handle) {
                            info!(
                                version = %payload.version(),
                                release_tag = %payload.release_tag(),
                                "更新包下载校验与安装预检完成，等待用户确认重启安装"
                            );
                            state.download_cancel = None;
                            state.snapshot.phase = UpdatePhase::ReadyToInstall {
                                version: payload.version().to_owned(),
                                release_tag: payload.release_tag().to_owned(),
                                notes: release.notes.clone(),
                            };
                            state.prepared_payload = Some(payload);
                            true
                        } else {
                            false
                        }
                    };
                    if committed {
                        manager.notify_console_refresh();
                    } else {
                        let _ = fs::remove_dir_all(&run_staging_root);
                    }
                }
                Ok(Err(err)) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(&cancel_handle, &release, err.to_string());
                }
                Err(join_err) => {
                    let _ = fs::remove_dir_all(&run_staging_root);
                    manager.finish_download_error(
                        &cancel_handle,
                        &release,
                        tf(
                            "desktop.update.verify_task_aborted",
                            &[("error", &join_err.to_string())],
                        ),
                    );
                }
            }
        });
        Ok(())
    }

    /// 立即置位并唤醒取消信号，毫秒级中断挂起中的网络流并同步恢复至 `Available` 状态。
    pub fn cancel_download(&self) -> Result<(), String> {
        let notify_refresh = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cancel_handle) = state.download_cancel.take() {
                cancel_handle.trigger();
                if let Some(release) = state.available_release.clone()
                    && matches!(state.snapshot.phase, UpdatePhase::Downloading { .. })
                {
                    info!(version = %release.version, "用户已取消更新包下载，立即恢复为可下载状态");
                    state.prepared_payload = None;
                    state.snapshot.phase = phase_available(&release);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if notify_refresh {
            self.notify_console_refresh();
        }
        Ok(())
    }

    /// 在后台阻塞线程池中应用已校验更新载荷，完成后通知主窗口优雅退出；
    /// 避免 macOS/Linux 大文件替换阻塞 UI 线程，失败时恢复错误反馈且绝不提前退出进程。
    pub fn install_and_restart(self: &Arc<Self>) -> Result<(), String> {
        if let Some(reason) = self.install_kind.manual_update_reason() {
            return Err(reason.to_owned());
        }

        let current_exe = std::env::current_exe().map_err(|err| {
            tf(
                "desktop.update.current_exe_failed",
                &[("error", &err.to_string())],
            )
        })?;

        let payload = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.snapshot.phase {
                UpdatePhase::Installing { .. } => return Ok(()),
                UpdatePhase::ReadyToInstall { .. } => {}
                _ => {
                    return Err(t("desktop.update.no_ready_payload").to_owned());
                }
            }
            let Some(payload) = state.prepared_payload.clone() else {
                return Err(t("desktop.update.no_ready_payload").to_owned());
            };
            state.snapshot.phase = UpdatePhase::Installing {
                version: payload.version().to_owned(),
            };
            payload
        };

        let manager = Arc::clone(self);
        let install_kind = self.install_kind.clone();
        let updates_root = self.updates_root.clone();
        let version = payload.version().to_owned();
        let payload_staging_dir = payload.staging_dir().to_path_buf();
        self.runtime_handle.spawn(async move {
            let apply_res = tokio::task::spawn_blocking(move || {
                apply_prepared_update_and_relaunch(
                    &payload,
                    &current_exe,
                    &install_kind,
                    &updates_root,
                )
            })
            .await;

            // 仅在安装交接失败时回收暂存目录；若已成功交接仅退出通知失败，绝不删掉后台脚本正在使用的安装器。
            let (err_message, should_cleanup_staging) = match apply_res {
                Ok(Ok(())) => {
                    info!(
                        version = %version,
                        "更新替换与新版重启调度成功，正在请求应用主循环优雅退出"
                    );
                    match manager.window_cmd_tx.send(WindowCommand::QuitApplication) {
                        Ok(()) => return,
                        Err(err) => {
                            warn!("通知应用主循环优雅退出失败：{err}");
                            (
                                tf(
                                    "desktop.update.quit_notify_failed",
                                    &[("error", &err.to_string())],
                                ),
                                false,
                            )
                        }
                    }
                }
                Ok(Err(err)) => {
                    warn!("应用更新包并拉起新版失败：{err}");
                    (err.to_string(), true)
                }
                Err(join_err) => {
                    warn!("执行更新安装后台任务异常终止：{join_err}");
                    (
                        tf(
                            "desktop.update.install_task_aborted",
                            &[("error", &join_err.to_string())],
                        ),
                        true,
                    )
                }
            };

            if should_cleanup_staging {
                let _ = fs::remove_dir_all(&payload_staging_dir);
            }
            {
                let mut state = manager.state.lock().unwrap_or_else(|p| p.into_inner());
                state.prepared_payload = None;
                state.snapshot.phase = UpdatePhase::Error {
                    message: err_message,
                };
            }
            manager.notify_console_refresh();
        });
        Ok(())
    }

    /// 依据活跃世代令牌与取消标记区分旧任务残留、主动取消与真实错误，更新内部状态机。
    fn finish_download_error(
        &self,
        cancel_handle: &Arc<DownloadCancelHandle>,
        release: &VerifiedUpdateRelease,
        message: String,
    ) {
        if cancel_handle.is_cancelled() {
            self.restore_available_after_cancel(cancel_handle, release);
            return;
        }
        let updated = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !is_active_download(&state, cancel_handle) {
                return;
            }
            warn!(version = %release.version, "更新包下载或校验失败：{message}");
            state.download_cancel = None;
            state.prepared_payload = None;
            state.available_release = Some(release.clone());
            state.snapshot.phase = UpdatePhase::Error { message };
            true
        };
        if updated {
            self.notify_console_refresh();
        }
    }

    /// 用户取消下载后清除对应活跃句柄并恢复到可再次下载的 `Available` 状态（绝不覆写新一轮下载）。
    fn restore_available_after_cancel(
        &self,
        cancel_handle: &Arc<DownloadCancelHandle>,
        release: &VerifiedUpdateRelease,
    ) {
        let updated = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !is_active_download(&state, cancel_handle) {
                return;
            }
            info!(version = %release.version, "用户已取消更新包下载，恢复为可下载状态");
            state.download_cancel = None;
            state.prepared_payload = None;
            state.available_release = Some(release.clone());
            state.snapshot.phase = phase_available(release);
            true
        };
        if updated {
            self.notify_console_refresh();
        }
    }
}

/// 校验指定取消句柄是否仍为当前活跃下载任务，防止取消后立刻重下时旧任务收尾覆盖新状态。
fn is_active_download(state: &UpdateManagerState, handle: &Arc<DownloadCancelHandle>) -> bool {
    state
        .download_cancel
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, handle))
}
