//! 桌面端跨平台单实例保护与已有窗口唤醒薄封装（委托 `kong_desktop_platform::SingleInstanceGuard`）。
//!
//! 根治说明（Bug #1）：
//! - Windows Owner-only DACL、Unix `0o600`、长度前缀 JSON 帧与有界并发防阻塞 listener 全部由
//!   `kong-desktop-platform` 承担；
//! - 本模块仅负责将 `LaunchMode` 映射为 `ActivationRequest`，并将 `std::sync::mpsc::SyncSender`
//!   桥接至 NNDesk 桌面端的 `crossbeam_channel::Sender<WindowCommand>`。
//!
//! @author kongweiguang

use std::{io, path::Path, sync::mpsc, thread, time::Duration};

use crossbeam_channel::Sender;
pub use kong_desktop_platform::{
    ActivationMode, ActivationPayload, ActivationRequest, DEFAULT_ACQUIRE_TIMEOUT,
    SingleInstanceShutdownHandle, instance_scope_key,
};
use kong_desktop_platform::{
    SingleInstanceGuard as KongGuard, SingleInstanceOutcome as KongOutcome,
};

use crate::{LaunchMode, runtime::WindowCommand};

/// 单实例探测与接管结果。
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    ActivatedExisting { primary_pid: u32 },
    AlreadyRunningSilent { primary_pid: u32 },
    AlreadyRunningUnreachable,
}

/// 主实例生命周期 RAII 守卫：内部持有 `kong_desktop_platform::SingleInstanceGuard`。
#[derive(Debug)]
pub struct SingleInstanceGuard(KongGuard);

impl SingleInstanceGuard {
    /// 以默认超时与交互式模式尝试获取单实例锁。
    pub fn acquire_or_activate(data_root: &Path) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(
            data_root,
            DEFAULT_ACQUIRE_TIMEOUT,
            LaunchMode::Interactive,
        )
    }

    /// 以默认超时与显式启动模式尝试获取单实例锁。
    pub fn acquire_or_activate_with_mode(
        data_root: &Path,
        launch_mode: LaunchMode,
    ) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(
            data_root,
            DEFAULT_ACQUIRE_TIMEOUT,
            launch_mode,
        )
    }

    /// 以显式超时与交互式模式尝试获取单实例锁。
    pub fn acquire_or_activate_with_timeout(
        data_root: &Path,
        timeout: Duration,
    ) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout_and_mode(data_root, timeout, LaunchMode::Interactive)
    }

    /// 以显式超时与启动模式尝试获取单实例锁。
    pub fn acquire_or_activate_with_timeout_and_mode(
        data_root: &Path,
        timeout: Duration,
        launch_mode: LaunchMode,
    ) -> io::Result<SingleInstanceOutcome> {
        let mode = match launch_mode {
            LaunchMode::Interactive => ActivationMode::Interactive,
            LaunchMode::MinimizedToTray => ActivationMode::SilentProbe,
        };
        let request = ActivationRequest::builder().mode(mode).build();
        let outcome = KongGuard::acquire_or_activate_with_timeout(data_root, timeout, &request)
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(match outcome {
            KongOutcome::Primary(guard) => SingleInstanceOutcome::Primary(Self(guard)),
            KongOutcome::ActivatedExisting { primary_pid } => {
                SingleInstanceOutcome::ActivatedExisting { primary_pid }
            }
            KongOutcome::AlreadyRunningSilent { primary_pid } => {
                SingleInstanceOutcome::AlreadyRunningSilent { primary_pid }
            }
            KongOutcome::AlreadyRunningUnreachable => {
                SingleInstanceOutcome::AlreadyRunningUnreachable
            }
        })
    }

    /// 直接绑定 `kong_desktop_platform` 有界激活通道（接收端销毁时监听线程同步切换 `ShuttingDown`）。
    pub fn attach_activation_sender(&self, sender: mpsc::SyncSender<ActivationRequest>) {
        self.0.attach_activation_sender(sender);
    }

    /// 绑定 GPUI 窗口命令通道，通过轻量有界桥接线程转发激活请求；若目标接收端关闭则立即切换 `ShuttingDown`。
    pub fn attach_window_command_sender(&self, sender: Sender<WindowCommand>) {
        let (tx, rx) = mpsc::sync_channel::<ActivationRequest>(16);
        let shutdown = self.0.shutdown_handle();
        let _ = thread::Builder::new()
            .name("nndesk-single-instance-bridge".to_owned())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    if request.mode() == ActivationMode::Interactive
                        && sender.send(WindowCommand::FocusConsoleWindow).is_err()
                    {
                        shutdown.begin_shutdown();
                        break;
                    }
                }
            });
        self.0.attach_activation_sender(tx);
    }

    /// 标记主实例进入优雅退出阶段。
    pub fn begin_shutdown(&self) {
        self.0.begin_shutdown();
    }

    /// 获取可传入窗口事件循环的轻量退出前信号句柄。
    pub fn shutdown_handle(&self) -> SingleInstanceShutdownHandle {
        self.0.shutdown_handle()
    }

    /// 返回当前主实例本机唤醒监听端口。
    pub fn listen_port(&self) -> u16 {
        self.0.listen_port()
    }
}
